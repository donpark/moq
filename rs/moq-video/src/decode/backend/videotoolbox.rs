//! Hardware H.264 / H.265 decode backend via Apple VideoToolbox
//! (`VTDecompressionSession`).
//!
//! The inverse of the encode VideoToolbox backend. We receive Annex-B access
//! units (parameter sets inline ahead of each keyframe: SPS/PPS for H.264,
//! VPS/SPS/PPS for H.265), so we:
//! - pull the parameter sets out of the stream and build a
//!   `CMVideoFormatDescription`, (re)creating the decompression session whenever
//!   they change. A track whose description carries them builds the session at
//!   open, so a stream VideoToolbox has no decoder for is refused before
//!   subscribing rather than at its first keyframe;
//! - repackage the slice NALs as AVCC/HVCC (4-byte length-prefixed) in a
//!   `CMSampleBuffer`, the form VideoToolbox decodes;
//! - request NV12 output and hand the `CVPixelBuffer` back as-is, so a decoded
//!   frame stays GPU-resident. It is downloaded to I420 only when a consumer
//!   asks, via the same path the capture surfaces use.
//!
//! Hand-written on the raw `objc2-video-toolbox` bindings; there's no
//! higher-level crate we trust. Decoding is synchronous, with neither the async
//! nor the temporal-processing flag, so VideoToolbox emits each access unit's
//! picture before `VTDecompressionSessionDecodeFrame` returns, in decode order.
//! [`Reorder`] holds pictures back as deep as the SPS allows so they leave in
//! presentation order, as every other backend's do.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{self, NonNull};

use bytes::Bytes;
use moq_mux::codec::annexb::NalIterator;
use moq_net::{TimeOverflow, Timestamp};
use objc2_core_foundation::{CFDictionary, CFNumber, CFNumberType, CFRetained, CFString};
use objc2_core_media::{
	CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime,
	CMVideoFormatDescriptionCreateFromH264ParameterSets, CMVideoFormatDescriptionCreateFromHEVCParameterSets,
	kCMBlockBufferAssureMemoryNowFlag, kCMTimeInvalid,
};
use objc2_core_video::{
	CVImageBuffer, CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth, kCVPixelBufferPixelFormatTypeKey,
	kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::{
	VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord, VTDecompressionSession,
	kVTCouldNotFindVideoDecoderErr, kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
	kVTInvalidSessionErr, kVTVideoDecoderMalfunctionErr, kVTVideoDecoderUnsupportedDataFormatErr,
};

use super::reorder::{self, Reorder};
use super::{Backend, Codec, Config, Stream};
use crate::frame::{Surface, apple::PixelBuffer};
use crate::{Error, Frame};

pub(crate) const NAME: &str = "videotoolbox";

/// A parameter-set NAL we pull out of the stream to (re)build the format
/// description; `Slice` is everything else (the coded picture data we decode).
enum NalKind {
	Vps,
	Sps,
	Pps,
	Slice,
}

/// One access unit taken apart: the parameter sets it carries and its slices
/// in the 4-byte length-prefixed form VideoToolbox decodes.
#[derive(Default)]
struct Split {
	vps: Option<Bytes>,
	sps: Option<Bytes>,
	pps: Option<Bytes>,
	avcc: Vec<u8>,
}

impl Split {
	/// `NalIterator` yields the parameter-set NALs as zero-copy `Bytes`
	/// (sub-slices of `access_unit`), so they need no copy.
	fn new(codec: Codec, access_unit: Bytes) -> Result<Self, Error> {
		let mut split = Self {
			avcc: Vec::with_capacity(access_unit.len()),
			..Self::default()
		};
		let mut handle = |nal: Bytes| match nal_kind(&nal, codec) {
			NalKind::Vps => split.vps = Some(nal),
			NalKind::Sps => split.sps = Some(nal),
			NalKind::Pps => split.pps = Some(nal),
			NalKind::Slice => {
				split.avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
				split.avcc.extend_from_slice(&nal);
			}
		};

		// `NalIterator` yields every NAL except the last (it has no trailing start
		// code); `flush` returns that final one.
		let mut buf = access_unit;
		let mut nals = NalIterator::new(&mut buf);
		for nal in nals.by_ref() {
			handle(nal.map_err(moq_mux::Error::from)?);
		}
		if let Some(nal) = nals.flush().map_err(moq_mux::Error::from)? {
			handle(nal);
		}
		Ok(split)
	}
}

/// Where the C output callback drops the picture of the sample being decoded,
/// drained after each `decode_frame`. Boxed so its address is a stable refcon
/// for the session.
///
/// Written only from inside `decode_frame` or a wait, which return after the
/// callback does, so nothing else touches it meanwhile.
#[derive(Default)]
struct Sink {
	/// Each picture with the presentation time its callback carried.
	frames: Vec<(CMTime, PixelBuffer)>,
	/// The status of a callback that failed.
	failed: Option<i32>,
}

/// A live decompression session and what it was built from.
struct Session {
	session: CFRetained<VTDecompressionSession>,
	/// The format description the session and its samples use.
	format: CFRetained<CMFormatDescription>,
	/// The exact ordered parameter sets it was built from, so a mid-stream
	/// change triggers a rebuild.
	built_from: Vec<Bytes>,
}

impl Drop for Session {
	/// Wait out every callback, then invalidate, so none can outlive the sink
	/// its refcon points at: a release alone leaves VideoToolbox free to call
	/// back later.
	fn drop(&mut self) {
		unsafe {
			self.session.wait_for_asynchronous_frames();
			self.session.invalidate();
		}
	}
}

pub(crate) struct VideoToolbox {
	/// Which codec's parameter sets and format description to build (H.264 needs
	/// SPS+PPS; H.265 also needs VPS).
	codec: Codec,
	/// Built lazily once the parameter sets first arrive, rebuilt if they change.
	session: Option<Session>,
	/// Latest parameter sets seen, persisted across access units (a delta frame
	/// carries none).
	vps: Option<Bytes>,
	sps: Option<Bytes>,
	pps: Option<Bytes>,
	/// The reorder depth the catalog declares, which bounds the SPS's: Apple's
	/// own encoder writes an SPS without one, which infers the whole buffer.
	declared_reorder: Option<u8>,
	sink: Box<Sink>,
	/// Decoded pictures that a later access unit may still present ahead of.
	reorder: Reorder<Frame>,
	/// Pictures in presentation order, waiting for `receive`.
	ready: VecDeque<Frame>,
	/// Set when a session VideoToolbox gave up was replaced
	/// ([`reopen`](VideoToolbox::reopen)): the new one holds no reference
	/// pictures, so delta frames wait for the next keyframe.
	awaiting_keyframe: bool,
}

/// Whether VideoToolbox gave the session up, so every later access unit would
/// fail with the same status until a new one opens. iOS drops an app's
/// sessions while it is in the background (`kVTInvalidSessionErr`, seen on the
/// first access unit after the app came back), and a decoder can malfunction.
/// libwebrtc opens a new session on both.
fn session_lost(status: i32) -> bool {
	status == kVTInvalidSessionErr || status == kVTVideoDecoderMalfunctionErr
}

impl Drop for VideoToolbox {
	/// Tear the session down before the sink it calls back into is freed,
	/// rather than leaning on field order.
	fn drop(&mut self) {
		self.session.take();
	}
}

impl VideoToolbox {
	/// Open a decoder for `stream` (H.264 or H.265). The session is built from
	/// the description's parameter sets when the track has them, otherwise once
	/// the first keyframe's arrive.
	/// `config` is accepted for signature parity; VideoToolbox decodes at the
	/// stream's native size (callers scale the frames themselves).
	pub(crate) fn open(stream: &Stream, _config: &Config) -> Result<Box<dyn Backend>, Error> {
		Ok(Box::new(Self::new(stream)?))
	}

	fn new(stream: &Stream) -> Result<Self, Error> {
		let codec = stream.codec;
		if !matches!(codec, Codec::H264 | Codec::H265) {
			return Err(Error::codec(anyhow::anyhow!(
				"VideoToolbox {} decode is not wired",
				codec.label()
			)));
		}
		let mut backend = Self {
			codec,
			session: None,
			vps: None,
			sps: None,
			pps: None,
			declared_reorder: stream.reorder,
			sink: Box::default(),
			reorder: Reorder::default(),
			ready: VecDeque::new(),
			awaiting_keyframe: false,
		};
		if let Some(parameter_sets) = &stream.parameter_sets {
			let split = Split::new(codec, parameter_sets.clone())?;
			backend.ensure_session(split.vps, split.sps, split.pps)?;
		}
		Ok(backend)
	}

	/// The ordered parameter sets the format description needs, or `None` if any
	/// required one hasn't been seen yet. H.264: `[SPS, PPS]`; H.265: `[VPS, SPS,
	/// PPS]`.
	fn param_sets(&self) -> Option<Vec<Bytes>> {
		let sps = self.sps.clone()?;
		let pps = self.pps.clone()?;
		match self.codec {
			Codec::H264 => Some(vec![sps, pps]),
			Codec::H265 => Some(vec![self.vps.clone()?, sps, pps]),
			Codec::Av1 | Codec::Vp8 | Codec::Vp9 => None,
		}
	}

	/// (Re)build the decompression session when the parameter sets first appear
	/// or change, leaving none while the set is still incomplete, and take the
	/// new sequence's reorder depth from its SPS.
	fn ensure_session(&mut self, vps: Option<Bytes>, sps: Option<Bytes>, pps: Option<Bytes>) -> Result<(), Error> {
		if let Some(vps) = vps {
			self.vps = Some(vps);
		}
		if let Some(sps) = sps {
			self.sps = Some(sps);
		}
		if let Some(pps) = pps {
			self.pps = Some(pps);
		}
		let Some(params) = self.param_sets() else {
			return Ok(());
		};

		// Reuse the existing session if it was built from these exact sets.
		if self
			.session
			.as_ref()
			.is_some_and(|session| session.built_from == params)
		{
			return Ok(());
		}
		// Decoding is synchronous, so the old session holds no picture.
		self.session = None;

		// The SPS is the second-last parameter set for either codec.
		let mut depth = reorder::depth(self.codec, &params[params.len() - 2]);
		if let Some(declared) = self.declared_reorder {
			depth = depth.min(declared.into());
		}
		let format = create_format_description(self.codec, &params)?;
		let attrs = nv12_output_attributes()?;

		let refcon = (&mut *self.sink as *mut Sink).cast::<c_void>();
		let record = VTDecompressionOutputCallbackRecord {
			decompressionOutputCallback: Some(output_callback),
			decompressionOutputRefCon: refcon,
		};

		let mut session_ptr: *mut VTDecompressionSession = ptr::null_mut();
		let status = unsafe {
			VTDecompressionSession::create(
				None,
				&format,
				None,
				Some(&attrs),
				&record,
				NonNull::new(&mut session_ptr).unwrap(),
			)
		};
		let session = NonNull::new(session_ptr)
			.filter(|_| status == 0)
			.map(|p| unsafe { CFRetained::from_raw(p) })
			.ok_or_else(|| {
				// VideoToolbox has no decoder, hardware or software, for this format.
				if status == kVTCouldNotFindVideoDecoderErr || status == kVTVideoDecoderUnsupportedDataFormatErr {
					Error::UnsupportedCodec(format!(
						"VideoToolbox has no decoder for this {} stream ({status})",
						self.codec.label()
					))
				} else {
					Error::codec(anyhow::anyhow!("VTDecompressionSessionCreate failed: {status}"))
				}
			})?;

		// Logged per session, not per backend: the session is what VideoToolbox picks a
		// hardware or software decoder for, and it is built at the first access unit
		// when the stream carried no parameter sets up front.
		tracing::info!(
			decoder = NAME,
			codec = ?self.codec,
			hardware = ?crate::vt::using_hardware(&session, unsafe {
				kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder
			}),
			"opened video decoder"
		);
		self.session = Some(Session {
			session,
			format,
			built_from: params,
		});
		self.reorder.set_depth(depth);
		Ok(())
	}

	/// Hand one length-prefixed access unit, presented at `time`, to the session,
	/// returning VideoToolbox's status. With neither flag set, the callback for
	/// this sample runs before this returns, so whatever lands in the sink is
	/// this access unit's picture.
	fn submit(&self, avcc: &[u8], time: CMTime) -> Result<i32, Error> {
		let live = self
			.session
			.as_ref()
			.ok_or_else(|| Error::codec(anyhow::anyhow!("no VideoToolbox decompression session")))?;
		let buffer = make_sample_buffer(avcc, &live.format, time)?;
		Ok(unsafe {
			live.session
				.decode_frame(&buffer, VTDecodeFrameFlags(0), ptr::null_mut(), ptr::null_mut())
		})
	}

	/// Open a new session from the parameter sets already seen, in place of one
	/// VideoToolbox gave up ([`session_lost`]). Without it, a phone that came
	/// back from the background refused every picture until the player gave the
	/// rendition up.
	fn reopen(&mut self, status: i32) -> Result<(), Error> {
		tracing::warn!(status, "VideoToolbox dropped the decoder session; opening a new one");
		// Pictures held for reordering were decoded and stay valid; the next
		// keyframe starts a new order, as after a flush.
		self.reorder.drain(&mut self.ready);
		self.session = None;
		self.sink.frames.clear();
		self.sink.failed = None;
		self.ensure_session(None, None, None)
	}

	/// Take what the callback left in the sink: the one picture the last call
	/// emitted, if any, failing on a callback error or on a picture of another
	/// access unit than the one submitted at `time`.
	fn take_picture(&mut self, time: CMTime) -> Result<Option<PixelBuffer>, Error> {
		let failed = self.sink.failed.take();
		let count = self.sink.frames.len();
		let picture = self.sink.frames.pop();
		self.sink.frames.clear();
		if let Some(status) = failed {
			return Err(Error::codec(anyhow::anyhow!(
				"VideoToolbox decode callback failed: decode status {status}"
			)));
		}
		if count > 1 {
			return Err(Error::codec(anyhow::anyhow!(
				"VideoToolbox emitted {count} pictures for one access unit"
			)));
		}
		// CMTime is packed, so its fields are copied out before comparing.
		let want = (time.value, time.timescale);
		match picture {
			Some((pts, _)) if (pts.value, pts.timescale) != want => {
				let got = (pts.value, pts.timescale);
				Err(Error::codec(anyhow::anyhow!(
					"VideoToolbox emitted the picture at {got:?} while decoding the one at {want:?}"
				)))
			}
			picture => Ok(picture.map(|(_, picture)| picture)),
		}
	}
}

impl Backend for VideoToolbox {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		if self.awaiting_keyframe && !keyframe {
			return Ok(());
		}
		// Video is timed: pictures are reordered by time, which an unscaled one lacks.
		let time = presentation_time(timestamp)?;

		// Split the Annex-B access unit, pull out any parameter sets, and gather
		// the slices into length-prefixed (4-byte) form.
		let Split { vps, sps, pps, avcc } = Split::new(self.codec, access_unit)?;

		self.ensure_session(vps, sps, pps)?;
		// No parameter sets yet (e.g. a delta frame before the first keyframe).
		if self.session.is_none() {
			return Ok(());
		}
		// A parameter-set-only access unit has nothing to decode.
		if avcc.is_empty() {
			return Ok(());
		}

		let mut status = self.submit(&avcc, time)?;
		if session_lost(status) {
			self.reopen(status)?;
			if !keyframe {
				self.awaiting_keyframe = true;
				return Ok(());
			}
			status = self.submit(&avcc, time)?;
		}
		// Taken before the status check so a failed call leaves nothing behind.
		let picture = self.take_picture(time);
		if status != 0 {
			return Err(Error::codec(anyhow::anyhow!(
				"VTDecompressionSessionDecodeFrame failed: {status}"
			)));
		}
		if keyframe {
			self.awaiting_keyframe = false;
		}
		// None for a picture VideoToolbox dropped.
		if let Some(picture) = picture? {
			let frame = Frame::new(timestamp, Surface::PixelBuffer(picture));
			self.reorder.push(timestamp, frame, &mut self.ready);
		}
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Frame>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		// The next access unit rebuilds the session from the parameter sets kept.
		self.session = None;
		self.reorder.drain(&mut self.ready);
		Ok(())
	}

	fn name(&self) -> &str {
		NAME
	}
}

/// The access unit's timestamp as a `CMTime`, refused when unscaled: such a
/// timestamp has no time to order its picture by. VideoToolbox orders nothing
/// by it, so microseconds suffice whatever the track's own scale.
fn presentation_time(timestamp: Timestamp) -> Result<CMTime, TimeOverflow> {
	timestamp.scale().ok_or(TimeOverflow)?;
	let micros = i64::try_from(timestamp.as_micros()?).map_err(|_| TimeOverflow)?;
	Ok(unsafe { CMTime::new(micros, 1_000_000) })
}

/// C callback VideoToolbox invokes from decode for each decoded frame.
/// Retains the NV12 pixel buffer so the picture stays on the GPU.
unsafe extern "C-unwind" fn output_callback(
	refcon: *mut c_void,
	_source_frame_refcon: *mut c_void,
	status: i32,
	_flags: VTDecodeInfoFlags,
	image_buffer: *mut CVImageBuffer,
	pts: CMTime,
	_duration: CMTime,
) {
	// SAFETY: the refcon is the boxed sink, which outlives the session (`Drop`
	// tears the session down first), and the callback runs inside a
	// `decode_frame` that holds no other borrow of it.
	let sink = unsafe { &mut *(refcon as *mut Sink) };
	if status != 0 {
		sink.failed = Some(status);
		return;
	}
	let Some(image) = NonNull::new(image_buffer) else {
		return; // dropped frame
	};

	// The decoded image buffer is a CVPixelBuffer; retain it (the callback only
	// borrows) and keep it as-is rather than downloading here. The retain is also
	// what stops VideoToolbox handing this buffer back out of its pool while a
	// consumer still holds the frame. The flip side: a consumer that hoards frames
	// holds pool buffers, so the pool (not CPU memory) is the pressure point now.
	let pixel_buffer = unsafe { CFRetained::retain(image.cast::<CVPixelBuffer>()) };
	let width = CVPixelBufferGetWidth(&pixel_buffer) as u32;
	let height = CVPixelBufferGetHeight(&pixel_buffer) as u32;

	sink.frames.push((pts, PixelBuffer::new(pixel_buffer, width, height)));
}

/// Build a `CMVideoFormatDescription` from the ordered parameter-set NAL units
/// (`[SPS, PPS]` for H.264; `[VPS, SPS, PPS]` for H.265).
fn create_format_description(codec: Codec, params: &[Bytes]) -> Result<CFRetained<CMFormatDescription>, Error> {
	let pointers: Vec<NonNull<u8>> = params
		.iter()
		.map(|p| {
			NonNull::new(p.as_ptr() as *mut u8).ok_or_else(|| Error::codec(anyhow::anyhow!("empty parameter set")))
		})
		.collect::<Result<_, _>>()?;
	let sizes: Vec<usize> = params.iter().map(|p| p.len()).collect();
	let count = params.len();
	// `pointers` / `sizes` must outlive the call below; keep them named so they're
	// not dropped while the C function reads through these raw pointers.
	let pointers_ptr = NonNull::new(pointers.as_ptr() as *mut NonNull<u8>).unwrap();
	let sizes_ptr = NonNull::new(sizes.as_ptr() as *mut usize).unwrap();

	let mut format_ptr: *const CMFormatDescription = ptr::null();
	// 4-byte NAL length prefixes (AVCC/HVCC), matching make_sample_buffer.
	let status = match codec {
		Codec::H264 => unsafe {
			CMVideoFormatDescriptionCreateFromH264ParameterSets(
				None,
				count,
				pointers_ptr,
				sizes_ptr,
				4,
				NonNull::new(&mut format_ptr).unwrap(),
			)
		},
		Codec::H265 => unsafe {
			CMVideoFormatDescriptionCreateFromHEVCParameterSets(
				None,
				count,
				pointers_ptr,
				sizes_ptr,
				4,
				None, // no extensions
				NonNull::new(&mut format_ptr).unwrap(),
			)
		},
		Codec::Av1 | Codec::Vp8 | Codec::Vp9 => {
			return Err(Error::codec(anyhow::anyhow!(
				"VideoToolbox {} decode is not wired",
				codec.label()
			)));
		}
	};
	NonNull::new(format_ptr as *mut CMFormatDescription)
		.filter(|_| status == 0)
		.map(|p| unsafe { CFRetained::from_raw(p) })
		.ok_or_else(|| {
			Error::codec(anyhow::anyhow!(
				"CMVideoFormatDescriptionCreateFrom*ParameterSets failed: {status}"
			))
		})
}

/// Wrap an AVCC (length-prefixed) access unit in a `CMSampleBuffer` for decode.
/// The block buffer owns a fresh copy of the bytes, so the sample outlives `avcc`.
fn make_sample_buffer(
	avcc: &[u8],
	format: &CMFormatDescription,
	presentation_time: CMTime,
) -> Result<CFRetained<CMSampleBuffer>, Error> {
	let mut block_ptr: *mut CMBlockBuffer = ptr::null_mut();
	let status = unsafe {
		CMBlockBuffer::create_with_memory_block(
			None,
			ptr::null_mut(),
			avcc.len(),
			None,
			ptr::null(),
			0,
			avcc.len(),
			kCMBlockBufferAssureMemoryNowFlag,
			NonNull::new(&mut block_ptr).unwrap(),
		)
	};
	let block = NonNull::new(block_ptr)
		.filter(|_| status == 0)
		.map(|p| unsafe { CFRetained::from_raw(p) })
		.ok_or_else(|| Error::codec(anyhow::anyhow!("CMBlockBufferCreateWithMemoryBlock failed: {status}")))?;

	let status = unsafe {
		CMBlockBuffer::replace_data_bytes(
			NonNull::new(avcc.as_ptr() as *mut c_void).unwrap(),
			&block,
			0,
			avcc.len(),
		)
	};
	if status != 0 {
		return Err(Error::codec(anyhow::anyhow!(
			"CMBlockBufferReplaceDataBytes failed: {status}"
		)));
	}

	let sizes: [usize; 1] = [avcc.len()];
	let timing = CMSampleTimingInfo {
		duration: unsafe { kCMTimeInvalid },
		presentationTimeStamp: presentation_time,
		decodeTimeStamp: unsafe { kCMTimeInvalid },
	};
	let mut sample_ptr: *mut CMSampleBuffer = ptr::null_mut();
	let status = unsafe {
		CMSampleBuffer::create_ready(
			None,
			Some(&block),
			Some(format),
			1,
			1,
			&timing,
			1,
			sizes.as_ptr(),
			NonNull::new(&mut sample_ptr).unwrap(),
		)
	};
	NonNull::new(sample_ptr)
		.filter(|_| status == 0)
		.map(|p| unsafe { CFRetained::from_raw(p) })
		.ok_or_else(|| Error::codec(anyhow::anyhow!("CMSampleBufferCreateReady failed: {status}")))
}

/// Build the destination attributes requesting NV12 output, so the download path
/// (which expects NV12) always gets it regardless of the decoder's native format.
fn nv12_output_attributes() -> Result<CFRetained<CFDictionary>, Error> {
	let format = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32;
	let number = unsafe { CFNumber::new(None, CFNumberType::SInt32Type, &format as *const i32 as *const c_void) }
		.ok_or_else(|| Error::codec(anyhow::anyhow!("failed to build CFNumber")))?;

	let key = (unsafe { kCVPixelBufferPixelFormatTypeKey } as *const CFString).cast::<c_void>();
	let value = (number.as_ref() as *const CFNumber).cast::<c_void>();
	let mut keys: [*const c_void; 1] = [key];
	let mut values: [*const c_void; 1] = [value];
	unsafe {
		CFDictionary::new(
			None,
			keys.as_mut_ptr(),
			values.as_mut_ptr(),
			1,
			&objc2_core_foundation::kCFTypeDictionaryKeyCallBacks,
			&objc2_core_foundation::kCFTypeDictionaryValueCallBacks,
		)
	}
	.ok_or_else(|| Error::codec(anyhow::anyhow!("failed to build NV12 attributes dictionary")))
}

/// Classify a NAL by its header so the parameter sets can be split out. H.264
/// carries the type in the low 5 bits of one header byte (SPS 7, PPS 8); H.265
/// uses bits 1..=6 of a two-byte header (VPS 32, SPS 33, PPS 34).
fn nal_kind(nal: &[u8], codec: Codec) -> NalKind {
	let Some(&b) = nal.first() else {
		return NalKind::Slice;
	};
	match codec {
		Codec::H264 => match b & 0x1f {
			7 => NalKind::Sps,
			8 => NalKind::Pps,
			_ => NalKind::Slice,
		},
		Codec::H265 => match (b >> 1) & 0x3f {
			32 => NalKind::Vps,
			33 => NalKind::Sps,
			34 => NalKind::Pps,
			_ => NalKind::Slice,
		},
		Codec::Av1 | Codec::Vp8 | Codec::Vp9 => NalKind::Slice,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A track whose description carries its parameter sets gets its session at
	/// open, which is where VideoToolbox answers whether it has a decoder for the
	/// stream, and its first keyframe reuses that session.
	#[test]
	fn a_description_builds_the_session_at_open() {
		// x264's High profile SPS and PPS for a 64x64 picture.
		const SPS: &[u8] = &[
			0x67, 0x64, 0x00, 0x0a, 0xac, 0xd9, 0x44, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03,
			0x00, 0x08, 0x3c, 0x48, 0x96, 0x58,
		];
		const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
		let parameter_sets = moq_mux::codec::annexb::build_prefix(&[Bytes::from_static(SPS), Bytes::from_static(PPS)]);
		let stream = Stream {
			parameter_sets: Some(parameter_sets.clone()),
			..Codec::H264.into()
		};

		let mut backend = VideoToolbox::new(&stream).unwrap();
		let opened: *const VTDecompressionSession = &*backend.session.as_ref().expect("no session at open").session;

		let split = Split::new(Codec::H264, parameter_sets).unwrap();
		backend.ensure_session(split.vps, split.sps, split.pps).unwrap();
		let session: *const VTDecompressionSession = &*backend.session.as_ref().expect("no session").session;
		assert!(
			ptr::eq(opened, session),
			"the keyframe's parameter sets rebuilt the session"
		);
	}

	/// Opening says whether VideoToolbox chose hardware, so a software fallback shows in logs.
	#[test]
	#[tracing_test::traced_test]
	fn open_logs_whether_hardware_was_chosen() {
		const SPS: &[u8] = &[
			0x67, 0x64, 0x00, 0x0a, 0xac, 0xd9, 0x44, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03,
			0x00, 0x08, 0x3c, 0x48, 0x96, 0x58,
		];
		const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
		let stream = Stream {
			parameter_sets: Some(moq_mux::codec::annexb::build_prefix(&[
				Bytes::from_static(SPS),
				Bytes::from_static(PPS),
			])),
			..Codec::H264.into()
		};
		VideoToolbox::new(&stream).unwrap();
		assert!(logs_contain("opened video decoder"));
		assert!(
			logs_contain("hardware=Some("),
			"the session did not report hardware use"
		);
	}

	/// A session VideoToolbox gave up, as iOS does to an app in the background,
	/// opens again, and pictures resume at the next keyframe rather than failing
	/// until the player gives the rendition up.
	#[test]
	#[tracing_test::traced_test]
	fn a_dropped_session_opens_again_at_the_next_keyframe() {
		use crate::frame::I420;
		for (encoding, codec) in [
			(crate::encode::Codec::H264, Codec::H264),
			(crate::encode::Codec::H265, Codec::H265),
		] {
			let config = crate::encode::Config {
				codec: encoding,
				..crate::encode::Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
			};
			let mut encoder = crate::encode::backend::open(&config).unwrap();
			let size = config.size();
			let units: Vec<_> = (0..5u64)
				.map(|index| {
					let frame = Frame::new(
						Timestamp::from_micros(index * 33_333).unwrap(),
						Surface::I420(I420::new(size, vec![0x80; I420::len(size).unwrap()]).unwrap()),
					);
					let mut packets = encoder.encode_all(&frame, index == 3).unwrap();
					assert_eq!(packets.len(), 1, "{codec:?}");
					packets.remove(0)
				})
				.collect();
			let keyframes: Vec<bool> = units.iter().map(|unit| unit.keyframe).collect();
			assert_eq!(keyframes, [true, false, false, true, false], "{codec:?}");

			// As a player opens it from the encoder's catalog: a realtime preset declares
			// no reordering, so each picture comes out of the call that decoded it.
			let stream = Stream {
				reorder: Some(0),
				..codec.into()
			};
			let mut decoder = VideoToolbox::new(&stream).unwrap();
			let pictures = |decoder: &mut VideoToolbox, unit: &crate::encode::Encoded| {
				decoder
					.decode(unit.payload.clone(), unit.timestamp, unit.keyframe)
					.unwrap();
				let mut count = 0;
				while decoder.receive().unwrap().is_some() {
					count += 1;
				}
				count
			};
			assert_eq!(pictures(&mut decoder, &units[0]), 1, "{codec:?}");
			assert_eq!(pictures(&mut decoder, &units[1]), 1, "{codec:?}");
			unsafe { decoder.session.as_ref().unwrap().session.invalidate() };
			assert_eq!(
				pictures(&mut decoder, &units[2]),
				0,
				"{codec:?}: a delta decoded without its references"
			);
			assert!(logs_contain("dropped the decoder session"));
			assert_eq!(
				pictures(&mut decoder, &units[3]),
				1,
				"{codec:?}: the keyframe did not resume pictures"
			);
			assert_eq!(pictures(&mut decoder, &units[4]), 1, "{codec:?}");
		}
	}


	/// Pictures of a stream with B-frames come out in presentation order, each
	/// with its own access unit's timestamp, including those still held for
	/// reordering when the stream ends.
	#[test]
	fn b_frames_come_out_in_presentation_order() {
		let mut backend = VideoToolbox::new(&Codec::H264.into()).unwrap();
		crate::decode::conformance::check_presentation_order(NAME, &mut backend);
	}

	/// A stream whose SPS rules reordering out, by picture order count type 2
	/// (x264's Baseline) or by a VUI depth of 0 (the VA-API encoder's Main),
	/// returns each picture from the call that decoded it.
	#[test]
	fn a_stream_without_reordering_comes_out_as_it_decodes() {
		let fixtures: [(&str, &[u8]); 2] = [
			(
				"seq_64x64_pattern_5f.h264",
				include_bytes!("../test_data/seq_64x64_pattern_5f.h264"),
			),
			(
				"main_poc0_64x64_pattern_5f.h264",
				include_bytes!("../test_data/main_poc0_64x64_pattern_5f.h264"),
			),
		];
		for (name, stream) in fixtures {
			let mut backend = VideoToolbox::new(&Codec::H264.into()).unwrap();
			for (index, unit) in crate::decode::conformance::split(stream).into_iter().enumerate() {
				let decoded = backend
					.decode_all(unit.payload, unit.timestamp, unit.keyframe)
					.unwrap_or_else(|e| panic!("{name} failed to decode: {e}"));
				assert_eq!(
					decoded.iter().map(|frame| frame.timestamp).collect::<Vec<_>>(),
					[unit.timestamp],
					"{name}: access unit {index} did not come out as it decoded"
				);
			}
		}
	}

	/// An unscaled timestamp has no time to order a picture by, so it is
	/// refused before VideoToolbox sees the access unit.
	#[test]
	fn an_unscaled_timestamp_is_refused() {
		let mut backend = VideoToolbox::new(&Codec::H264.into()).unwrap();
		let unit =
			crate::decode::conformance::split(include_bytes!("../test_data/seq_64x64_pattern_5f.h264")).remove(0);
		assert!(backend.decode(unit.payload, Timestamp::unscaled(0), true).is_err());
		assert!(backend.session.is_none());
	}
}
