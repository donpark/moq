//! Opus encoding and decoding through libopus 1.6.1, via [`opusic_sys`] (vendored C,
//! `bundled`).
//!
//! A small safe wrapper over what moq-audio calls, with the API of the workspace's
//! `kodecs-opus` crate (a c2rust transpile of libopus 1.3.1): a mono or stereo [`Encoder`],
//! a [`Decoder`] for any channel [`Mapping`] (mono and stereo included), and the
//! [`packet`] helpers. The C calls stay in here.

use opusic_sys::{
	OPUS_ALLOC_FAIL, OPUS_APPLICATION_AUDIO, OPUS_APPLICATION_VOIP, OPUS_AUTO, OPUS_BAD_ARG, OPUS_BUFFER_TOO_SMALL,
	OPUS_GET_BITRATE_REQUEST, OPUS_GET_IN_DTX_REQUEST, OPUS_GET_LOOKAHEAD_REQUEST, OPUS_INVALID_PACKET,
	OPUS_INVALID_STATE, OPUS_RESET_STATE, OPUS_SET_BITRATE_REQUEST, OPUS_SET_DRED_DURATION_REQUEST,
	OPUS_SET_DTX_REQUEST, OPUS_SET_GAIN_REQUEST, OPUS_SET_INBAND_FEC_REQUEST, OPUS_SET_PACKET_LOSS_PERC_REQUEST,
	OPUS_SET_SIGNAL_REQUEST, OPUS_SIGNAL_MUSIC, OPUS_SIGNAL_VOICE, OPUS_UNIMPLEMENTED, OpusDRED, OpusDREDDecoder,
	OpusDecoder, OpusEncoder, OpusMSDecoder, opus_decode_float, opus_decoder_create, opus_decoder_ctl,
	opus_decoder_destroy, opus_decoder_dred_decode_float, opus_dred_alloc, opus_dred_decoder_create,
	opus_dred_decoder_destroy, opus_dred_free, opus_dred_parse, opus_encode_float, opus_encoder_create,
	opus_encoder_ctl, opus_encoder_destroy, opus_multistream_decode_float, opus_multistream_decoder_create,
	opus_multistream_decoder_ctl, opus_multistream_decoder_destroy,
};
#[cfg(test)]
use opusic_sys::{OPUS_GET_APPLICATION_REQUEST, OPUS_GET_DTX_REQUEST, OPUS_GET_SIGNAL_REQUEST};

/// Why an Opus call failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Error {
	/// An argument was out of range, such as a sample rate Opus does not code.
	#[error("invalid argument")]
	BadArg,
	/// The output buffer was too small for the result.
	#[error("buffer too small")]
	BufferTooSmall,
	/// The codec failed internally.
	#[error("internal error")]
	Internal,
	/// The packet is corrupt or uses an unsupported configuration.
	#[error("corrupted stream")]
	InvalidPacket,
	/// The request is not implemented.
	#[error("request not implemented")]
	Unimplemented,
	/// The encoder or decoder state is invalid.
	#[error("invalid state")]
	InvalidState,
	/// An allocation failed.
	#[error("memory allocation failed")]
	AllocFail,
}

impl Error {
	/// The error a negative libopus return code names.
	fn from_code(code: i32) -> Self {
		match code {
			OPUS_BAD_ARG => Self::BadArg,
			OPUS_BUFFER_TOO_SMALL => Self::BufferTooSmall,
			OPUS_INVALID_PACKET => Self::InvalidPacket,
			OPUS_UNIMPLEMENTED => Self::Unimplemented,
			OPUS_INVALID_STATE => Self::InvalidState,
			OPUS_ALLOC_FAIL => Self::AllocFail,
			// OPUS_INTERNAL_ERROR, and any code libopus does not document.
			_ => Self::Internal,
		}
	}

	/// `Ok` with a libopus return value that is not an error code.
	fn check(code: i32) -> Result<i32, Self> {
		if code < 0 { Err(Self::from_code(code)) } else { Ok(code) }
	}
}

/// What an [`Encoder`] tunes for, fixed when it is created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Application {
	/// Speech intelligibility.
	Voip,
	/// Faithfulness to the input, for music and mixed content.
	Audio,
}

impl Application {
	fn code(self) -> i32 {
		match self {
			Self::Voip => OPUS_APPLICATION_VOIP,
			Self::Audio => OPUS_APPLICATION_AUDIO,
		}
	}
}

/// A hint about the input, which biases the encoder's mode decisions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Signal {
	/// No hint: the encoder classifies the input itself.
	#[default]
	Auto,
	/// The input is mostly speech.
	Voice,
	/// The input is mostly music.
	Music,
}

impl Signal {
	fn code(self) -> i32 {
		match self {
			Self::Auto => OPUS_AUTO,
			Self::Voice => OPUS_SIGNAL_VOICE,
			Self::Music => OPUS_SIGNAL_MUSIC,
		}
	}
}

/// A mono or stereo Opus encoder.
pub(crate) struct Encoder {
	inner: *mut OpusEncoder,
	channels: usize,
}

// SAFETY: the encoder state is heap-allocated and owned by this handle alone,
// and libopus keeps no thread-local state, so it may move across threads.
unsafe impl Send for Encoder {}

impl Encoder {
	/// Encode `channels` (1 or 2) interleaved at `sample_rate`, which is 8, 12,
	/// 16, 24, or 48 kHz.
	pub fn new(sample_rate: u32, channels: u8, application: Application) -> Result<Self, Error> {
		let sample_rate = i32::try_from(sample_rate).map_err(|_| Error::BadArg)?;
		let mut err = 0;
		// SAFETY: `err` is a valid out-pointer; libopus validates every other argument.
		let inner = unsafe { opus_encoder_create(sample_rate, channels.into(), application.code(), &mut err) };
		Error::check(err)?;
		if inner.is_null() {
			return Err(Error::AllocFail);
		}
		Ok(Self {
			inner,
			channels: channels.into(),
		})
	}

	/// Encode one frame of interleaved `pcm` into `packet`, returning the packet's length.
	///
	/// The frame is `pcm.len()` divided by the channel count, and must be 2.5, 5,
	/// 10, 20, 40, 60, 80, 100, or 120 ms long. A packet never exceeds 1275 bytes per frame.
	pub fn encode_float(&mut self, pcm: &[f32], packet: &mut [u8]) -> Result<usize, Error> {
		let frame_size = pcm.len() / self.channels;
		// libopus's duration checks multiply the frame size in `i32`, so a frame
		// past the longest it codes (120 ms at 48 kHz) must not reach them.
		if !pcm.len().is_multiple_of(self.channels) || frame_size > 5760 {
			return Err(Error::BadArg);
		}
		let frame_size = frame_size as i32;
		let max = i32::try_from(packet.len()).unwrap_or(i32::MAX);
		// SAFETY: `inner` is live, and libopus reads `frame_size * channels` samples
		// (all of `pcm`) and writes at most `max` bytes of `packet`.
		let len = unsafe { opus_encode_float(self.inner, pcm.as_ptr(), frame_size, packet.as_mut_ptr(), max) };
		Ok(Error::check(len)? as usize)
	}

	/// The target bitrate in bits per second.
	pub fn bitrate(&self) -> Result<u32, Error> {
		Ok(self.get(OPUS_GET_BITRATE_REQUEST)? as u32)
	}

	/// Target `bitrate` bits per second. libopus clamps it to what the
	/// configuration can code, 500 to 300,000 per channel.
	pub fn set_bitrate(&mut self, bitrate: u32) -> Result<(), Error> {
		self.set(
			OPUS_SET_BITRATE_REQUEST,
			i32::try_from(bitrate).map_err(|_| Error::BadArg)?,
		)
	}

	/// The application the encoder was created with.
	#[cfg(test)]
	fn application(&self) -> Result<Application, Error> {
		match self.get(OPUS_GET_APPLICATION_REQUEST)? {
			OPUS_APPLICATION_VOIP => Ok(Application::Voip),
			OPUS_APPLICATION_AUDIO => Ok(Application::Audio),
			// `new` takes only the applications above.
			_ => Err(Error::InvalidState),
		}
	}

	/// The signal hint.
	#[cfg(test)]
	fn signal(&self) -> Result<Signal, Error> {
		match self.get(OPUS_GET_SIGNAL_REQUEST)? {
			OPUS_SIGNAL_VOICE => Ok(Signal::Voice),
			OPUS_SIGNAL_MUSIC => Ok(Signal::Music),
			OPUS_AUTO => Ok(Signal::Auto),
			_ => Err(Error::InvalidState),
		}
	}

	/// Hint what the input is.
	pub fn set_signal(&mut self, signal: Signal) -> Result<(), Error> {
		self.set(OPUS_SET_SIGNAL_REQUEST, signal.code())
	}

	/// Whether discontinuous transmission is on.
	#[cfg(test)]
	fn dtx(&self) -> Result<bool, Error> {
		Ok(self.get(OPUS_GET_DTX_REQUEST)? != 0)
	}

	/// Turn discontinuous transmission on or off: when on, silence codes as
	/// occasional keep-alive packets instead of full frames.
	pub fn set_dtx(&mut self, dtx: bool) -> Result<(), Error> {
		self.set(OPUS_SET_DTX_REQUEST, dtx.into())
	}

	/// Send deep redundancy (DRED) for `units` of 10 ms of the audio before each packet,
	/// 0 (none) to 100. libopus spends none while it expects no loss.
	pub fn set_dred_duration(&mut self, units: i32) -> Result<(), Error> {
		self.set(OPUS_SET_DRED_DURATION_REQUEST, units)
	}

	/// Turn in-band forward error correction (LBRR) on or off: when on, each packet carries
	/// a low-rate copy of the one before it, which libopus writes only while it expects loss.
	pub fn set_inband_fec(&mut self, fec: bool) -> Result<(), Error> {
		self.set(OPUS_SET_INBAND_FEC_REQUEST, fec.into())
	}

	/// Expect `percent` packet loss, which sizes the redundancy libopus spends bits on.
	pub fn set_packet_loss_perc(&mut self, percent: i32) -> Result<(), Error> {
		self.set(OPUS_SET_PACKET_LOSS_PERC_REQUEST, percent)
	}

	/// Whether the last packet encoded was discontinuous transmission.
	pub fn in_dtx(&self) -> Result<bool, Error> {
		Ok(self.get(OPUS_GET_IN_DTX_REQUEST)? != 0)
	}

	/// Samples per channel the encoder delays its input by, at its sample rate.
	pub fn lookahead(&self) -> Result<usize, Error> {
		Ok(self.get(OPUS_GET_LOOKAHEAD_REQUEST)? as usize)
	}

	/// Forget all history, as if newly created, keeping every setting.
	pub fn reset(&mut self) -> Result<(), Error> {
		// SAFETY: `inner` is live and OPUS_RESET_STATE takes no arguments.
		Error::check(unsafe { opus_encoder_ctl(self.inner, OPUS_RESET_STATE) })?;
		Ok(())
	}

	fn set(&mut self, request: i32, value: i32) -> Result<(), Error> {
		// SAFETY: `inner` is live and each setter request takes one i32.
		Error::check(unsafe { opus_encoder_ctl(self.inner, request, value) })?;
		Ok(())
	}

	/// A getter request, whose value is never negative except as `OPUS_AUTO`.
	fn get(&self, request: i32) -> Result<i32, Error> {
		let mut value = 0i32;
		// SAFETY: `inner` is live and each getter request takes one i32 out-pointer.
		// A getter only reads the state, and `Encoder` is not `Sync`, so nothing
		// else touches it during the call.
		Error::check(unsafe { opus_encoder_ctl(self.inner, request, &mut value as *mut i32) })?;
		Ok(value)
	}
}

impl Drop for Encoder {
	fn drop(&mut self) {
		// SAFETY: `inner` is live and nothing else aliases it.
		unsafe { opus_encoder_destroy(self.inner) };
	}
}

/// How a multistream packet's Opus streams map to output channels (RFC 7845 §5.1.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mapping {
	/// Opus streams in each packet.
	pub streams: u8,
	/// How many of those streams are stereo; they come first.
	pub coupled: u8,
	/// For each output channel, the decoded channel it takes: the left and right
	/// of each coupled stream, then each mono stream. 255 is silence.
	pub table: Vec<u8>,
}

impl Mapping {
	/// A mono or stereo stream (channel mapping family 0): one stream, coupled when stereo.
	pub fn family0(channels: u8) -> Result<Self, Error> {
		match channels {
			1 => Ok(Self {
				streams: 1,
				coupled: 0,
				table: vec![0],
			}),
			2 => Ok(Self {
				streams: 1,
				coupled: 1,
				table: vec![0, 1],
			}),
			_ => Err(Error::BadArg),
		}
	}
}

/// The decoder behind a [`Decoder`]: the plain one for family 0, which in-band FEC and
/// deep redundancy decode on, the multistream one for every other mapping.
enum Inner {
	One(*mut OpusDecoder),
	Many(*mut OpusMSDecoder),
}

/// A deep redundancy (DRED) parse, kept for the packet it came from, so a burst parses the
/// packet after it once rather than once per lost packet.
struct Dred {
	decoder: *mut OpusDREDDecoder,
	state: *mut OpusDRED,
	/// The packet the parse came from.
	from: Vec<u8>,
	/// How far back the parse reaches, in samples before `from` starts.
	reach: usize,
}

impl Dred {
	fn new() -> Result<Self, Error> {
		let mut err = 0;
		// SAFETY: `err` is a valid out-pointer; the decoder is checked below.
		let decoder = unsafe { opus_dred_decoder_create(&mut err) };
		Error::check(err)?;
		if decoder.is_null() {
			return Err(Error::AllocFail);
		}
		// SAFETY: `err` is a valid out-pointer; the state is checked below.
		let state = unsafe { opus_dred_alloc(&mut err) };
		if err < 0 || state.is_null() {
			// SAFETY: `decoder` is live and owned here alone.
			unsafe { opus_dred_decoder_destroy(decoder) };
			return Err(if err < 0 {
				Error::from_code(err)
			} else {
				Error::AllocFail
			});
		}
		Ok(Self {
			decoder,
			state,
			from: Vec::new(),
			reach: 0,
		})
	}
}

impl Drop for Dred {
	fn drop(&mut self) {
		// SAFETY: both are live and owned by this parse alone.
		unsafe {
			opus_dred_free(self.state);
			opus_dred_decoder_destroy(self.decoder);
		}
	}
}

/// An Opus decoder for any channel mapping, mono and stereo included.
///
/// A family 0 mapping (one stream, coupled when stereo) decodes through the plain decoder,
/// which also rebuilds a lost packet from the next one's in-band FEC or deep redundancy
/// (see [`redundancy`](Self::redundancy)); the multistream decoder has neither.
pub(crate) struct Decoder {
	inner: Inner,
	/// The DRED parse, from the first one asked for on.
	dred: Option<Dred>,
	sample_rate: i32,
	channels: usize,
}

// SAFETY: the decoder state is heap-allocated and owned by this handle alone,
// and libopus keeps no thread-local state, so it may move across threads.
unsafe impl Send for Decoder {}

impl Decoder {
	/// Decode `mapping` to its channels at `sample_rate`, which is 8, 12, 16, 24, or 48 kHz.
	pub fn new(sample_rate: u32, mapping: &Mapping) -> Result<Self, Error> {
		let sample_rate = i32::try_from(sample_rate).map_err(|_| Error::BadArg)?;
		let channels = i32::try_from(mapping.table.len()).map_err(|_| Error::BadArg)?;
		let mut err = 0;
		let inner = if Mapping::family0(mapping.table.len() as u8).as_ref() == Ok(mapping) {
			// SAFETY: `err` is a valid out-pointer; libopus validates every other argument.
			let inner = unsafe { opus_decoder_create(sample_rate, channels, &mut err) };
			Error::check(err)?;
			if inner.is_null() {
				return Err(Error::AllocFail);
			}
			Inner::One(inner)
		} else {
			// SAFETY: libopus reads `channels` entries of the table, all of it, and
			// `err` is a valid out-pointer.
			let inner = unsafe {
				opus_multistream_decoder_create(
					sample_rate,
					channels,
					mapping.streams.into(),
					mapping.coupled.into(),
					mapping.table.as_ptr(),
					&mut err,
				)
			};
			Error::check(err)?;
			if inner.is_null() {
				return Err(Error::AllocFail);
			}
			Inner::Many(inner)
		};
		Ok(Self {
			inner,
			dred: None,
			sample_rate,
			channels: mapping.table.len(),
		})
	}

	/// Whether this decoder rebuilds a lost packet from a later one's in-band FEC or deep
	/// redundancy: a family 0 mapping does, any other only conceals.
	pub fn redundancy(&self) -> bool {
		matches!(self.inner, Inner::One(_))
	}

	/// Scale the output by `gain` in Q7.8 dB (1/256 dB), as an OpusHead's output gain is.
	/// Resets keep it.
	pub fn set_gain(&mut self, gain: i16) -> Result<(), Error> {
		let gain = i32::from(gain);
		// SAFETY: `inner` is live and OPUS_SET_GAIN takes one i32.
		Error::check(unsafe {
			match self.inner {
				Inner::One(dec) => opus_decoder_ctl(dec, OPUS_SET_GAIN_REQUEST, gain),
				Inner::Many(dec) => opus_multistream_decoder_ctl(dec, OPUS_SET_GAIN_REQUEST, gain),
			}
		})?;
		Ok(())
	}

	/// Decode `packet` into interleaved `pcm`, returning the samples per channel written.
	///
	/// An empty `packet` was lost: the decoder conceals as many samples per channel
	/// as `pcm` holds, a multiple of 2.5 ms, but at most 120 ms per call, so a longer
	/// gap takes several calls, each advancing by the count returned. Otherwise
	/// `pcm` must hold the whole packet, up to 120 ms.
	pub fn decode_float(&mut self, packet: &[u8], pcm: &mut [f32]) -> Result<usize, Error> {
		self.decode(packet, pcm, false)
	}

	/// Rebuild the packet lost right before `packet` from the in-band FEC copy it carries
	/// (see [`packet::has_lbrr`]) into interleaved `pcm`, which holds exactly the lost
	/// packet's duration, returning the samples per channel written. Without a copy, or on
	/// a decoder without [`redundancy`](Self::redundancy), the loss is concealed.
	pub fn decode_fec(&mut self, packet: &[u8], pcm: &mut [f32]) -> Result<usize, Error> {
		self.decode(packet, pcm, true)
	}

	fn decode(&mut self, packet: &[u8], pcm: &mut [f32], fec: bool) -> Result<usize, Error> {
		let len = i32::try_from(packet.len()).map_err(|_| Error::BadArg)?;
		// The multistream decoder conceals at most 120 ms per call; the plain one would
		// conceal any length, so it is held to the same.
		let max = self.sample_rate as usize / 25 * 3;
		let frame_size = i32::try_from((pcm.len() / self.channels).min(max)).map_err(|_| Error::BadArg)?;
		// SAFETY: `inner` is live, libopus reads at most `len` bytes of `packet`
		// (none when it is empty) and writes at most `frame_size * channels`
		// samples, within `pcm`.
		let samples = unsafe {
			match self.inner {
				Inner::One(dec) => {
					opus_decode_float(dec, packet.as_ptr(), len, pcm.as_mut_ptr(), frame_size, fec.into())
				}
				Inner::Many(dec) => {
					opus_multistream_decode_float(dec, packet.as_ptr(), len, pcm.as_mut_ptr(), frame_size, fec.into())
				}
			}
		};
		Ok(Error::check(samples)? as usize)
	}

	/// Rebuild the audio `offset` samples per channel before `packet` starts from the deep
	/// redundancy (DRED) it carries, into interleaved `pcm`, which holds the lost packet's
	/// duration. Returns the samples per channel written, or `None` when `packet` carries
	/// none that far back or this decoder has no [`redundancy`](Self::redundancy).
	pub fn decode_dred(&mut self, packet: &[u8], offset: usize, pcm: &mut [f32]) -> Result<Option<usize>, Error> {
		let Inner::One(dec) = self.inner else {
			return Ok(None);
		};
		let len = i32::try_from(packet.len()).map_err(|_| Error::BadArg)?;
		let frame_size = i32::try_from(pcm.len() / self.channels).map_err(|_| Error::BadArg)?;
		let dred = match &mut self.dred {
			Some(dred) => dred,
			dred @ None => dred.insert(Dred::new()?),
		};
		if dred.from != packet {
			let mut end = 0;
			// SAFETY: the DRED states are live and exclusively owned, and libopus reads at
			// most `len` bytes of `packet`. The most it parses is a second, whatever depth is
			// needed: libopus decodes latents in batches sized off it, so asking for exactly
			// the depth decodes only about half of it.
			let reach = unsafe {
				opus_dred_parse(
					dred.decoder,
					dred.state,
					packet.as_ptr(),
					len,
					self.sample_rate,
					self.sample_rate,
					&mut end,
					0,
				)
			};
			// A failed parse must not pass for the packet's.
			dred.from.clear();
			dred.reach = Error::check(reach)? as usize;
			dred.from.extend_from_slice(packet);
		}
		let Ok(offset) = i32::try_from(offset) else {
			return Ok(None);
		};
		if offset as usize > dred.reach {
			return Ok(None);
		}
		// SAFETY: the decoder and the parse are live, and libopus writes at most
		// `frame_size * channels` samples, within `pcm`.
		let samples = unsafe { opus_decoder_dred_decode_float(dec, dred.state, offset, pcm.as_mut_ptr(), frame_size) };
		Ok(Some(Error::check(samples)? as usize))
	}

	/// Forget all history, as if newly created, keeping the gain.
	pub fn reset(&mut self) -> Result<(), Error> {
		// SAFETY: `inner` is live and OPUS_RESET_STATE takes no arguments.
		Error::check(unsafe {
			match self.inner {
				Inner::One(dec) => opus_decoder_ctl(dec, OPUS_RESET_STATE),
				Inner::Many(dec) => opus_multistream_decoder_ctl(dec, OPUS_RESET_STATE),
			}
		})?;
		Ok(())
	}
}

impl Drop for Decoder {
	fn drop(&mut self) {
		// SAFETY: `inner` is live and nothing else aliases it.
		unsafe {
			match self.inner {
				Inner::One(dec) => opus_decoder_destroy(dec),
				Inner::Many(dec) => opus_multistream_decoder_destroy(dec),
			}
		}
	}
}

/// Reading Opus packets (RFC 6716 §3) without decoding them.
pub(crate) mod packet {
	use super::Error;
	use opusic_sys::{opus_packet_get_samples_per_frame, opus_packet_parse};

	/// Samples per channel in each of `packet`'s frames at `sample_rate`, read from its
	/// TOC byte, or `None` for an empty packet or a rate Opus does not code (8, 12, 16,
	/// 24, or 48 kHz).
	pub fn samples_per_frame(packet: &[u8], sample_rate: u32) -> Option<usize> {
		if ![8_000, 12_000, 16_000, 24_000, 48_000].contains(&sample_rate) {
			return None;
		}
		let toc = packet.first()?;
		// SAFETY: libopus reads only the TOC byte.
		let samples = unsafe { opus_packet_get_samples_per_frame(toc, sample_rate as i32) };
		usize::try_from(samples).ok()
	}

	/// Whether `packet` carries an in-band FEC (LBRR) copy of the packet before it.
	pub fn has_lbrr(packet: &[u8]) -> bool {
		let Ok(len) = i32::try_from(packet.len()) else {
			return false;
		};
		// SAFETY: libopus reads at most `len` bytes of `packet`.
		unsafe { opusic_sys::opus_packet_has_lbrr(packet.as_ptr(), len) > 0 }
	}

	/// The coded size in bytes of each of `packet`'s frames, its padding parsed off.
	pub fn frame_sizes(packet: &[u8]) -> Result<Vec<usize>, Error> {
		let len = i32::try_from(packet.len()).map_err(|_| Error::InvalidPacket)?;
		// A packet holds at most 48 frames (RFC 6716 §3.2.5), which libopus checks.
		let mut sizes = [0i16; 48];
		// SAFETY: libopus reads at most `len` bytes of `packet` and writes at most 48
		// sizes. Null TOC, frame, and offset pointers ask it to skip those, which it
		// checks for.
		let count = unsafe {
			opus_packet_parse(
				packet.as_ptr(),
				len,
				std::ptr::null_mut(),
				std::ptr::null_mut(),
				sizes.as_mut_ptr(),
				std::ptr::null_mut(),
			)
		};
		let count = Error::check(count)? as usize;
		Ok(sizes[..count].iter().map(|&size| size as usize).collect())
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		#[test]
		fn reads_the_toc() {
			// Config 31 (CELT FB 20 ms), one frame of three bytes.
			let packet = [31 << 3, 1, 2, 3];
			assert_eq!(samples_per_frame(&packet, 48_000), Some(960));
			assert_eq!(samples_per_frame(&[], 48_000), None);
			assert_eq!(samples_per_frame(&packet, 44_100), None);
			assert_eq!(frame_sizes(&packet), Ok(vec![3]));
		}

		#[test]
		fn rejects_a_malformed_packet() {
			assert_eq!(frame_sizes(&[]), Err(Error::InvalidPacket));
			// Code 3 with a frame count of 63, above the 48 a packet holds.
			assert_eq!(frame_sizes(&[0x03, 63]), Err(Error::InvalidPacket));
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn settings_round_trip() {
		let mut encoder = Encoder::new(48_000, 2, Application::Voip).unwrap();
		assert_eq!(encoder.application().unwrap(), Application::Voip);
		assert_eq!(encoder.signal().unwrap(), Signal::Auto);

		encoder.set_signal(Signal::Music).unwrap();
		assert_eq!(encoder.signal().unwrap(), Signal::Music);
		encoder.set_dtx(true).unwrap();
		assert!(encoder.dtx().unwrap());
		encoder.set_bitrate(32_000).unwrap();
		assert_eq!(encoder.bitrate().unwrap(), 32_000);
	}

	#[test]
	fn encodes_a_frame() {
		let mut encoder = Encoder::new(48_000, 2, Application::Audio).unwrap();
		let mut packet = [0u8; 4000];
		let len = encoder.encode_float(&[0.0; 960 * 2], &mut packet).unwrap();
		assert!(len > 0);
		assert_eq!(packet::samples_per_frame(&packet[..len], 48_000), Some(960));
	}

	#[test]
	fn encoder_rejects_bad_arguments() {
		assert_eq!(Encoder::new(44_100, 2, Application::Audio).err(), Some(Error::BadArg));
		assert_eq!(Encoder::new(48_000, 3, Application::Audio).err(), Some(Error::BadArg));

		let mut encoder = Encoder::new(48_000, 2, Application::Audio).unwrap();
		let mut packet = [0u8; 4000];
		// Not a whole number of stereo frames.
		assert_eq!(encoder.encode_float(&[0.0; 3], &mut packet), Err(Error::BadArg));
		// Not an Opus frame duration.
		assert_eq!(encoder.encode_float(&[0.0; 100 * 2], &mut packet), Err(Error::BadArg));
		// 120 ms is the longest frame libopus codes.
		assert!(encoder.encode_float(&[0.0; 5760 * 2], &mut packet).is_ok());
		// Long enough to overflow libopus's i32 duration math.
		assert_eq!(
			encoder.encode_float(&vec![0.0; 5_368_710 * 2], &mut packet),
			Err(Error::BadArg)
		);
	}

	#[test]
	fn stereo_round_trips() {
		let mut encoder = Encoder::new(48_000, 2, Application::Audio).unwrap();
		let mut decoder = Decoder::new(48_000, &Mapping::family0(2).unwrap()).unwrap();
		decoder.set_gain(-256).unwrap();

		let mut packet = [0u8; 4000];
		let len = encoder.encode_float(&[0.0; 960 * 2], &mut packet).unwrap();
		let mut pcm = [0.0f32; 5760 * 2];
		assert_eq!(decoder.decode_float(&packet[..len], &mut pcm).unwrap(), 960);

		// A loss conceals as much as `pcm` holds, up to 120 ms.
		assert_eq!(decoder.decode_float(&[], &mut pcm[..480 * 2]).unwrap(), 480);
		let mut long = [0.0f32; 9600 * 2];
		assert_eq!(decoder.decode_float(&[], &mut long).unwrap(), 5760);
		decoder.reset().unwrap();
	}

	#[test]
	fn decoder_rejects_bad_arguments() {
		assert_eq!(Mapping::family0(3).err(), Some(Error::BadArg));
		// More coupled streams than streams.
		let mapping = Mapping {
			streams: 1,
			coupled: 2,
			table: vec![0, 1],
		};
		assert_eq!(Decoder::new(48_000, &mapping).err(), Some(Error::BadArg));

		let mut decoder = Decoder::new(48_000, &Mapping::family0(2).unwrap()).unwrap();
		assert_eq!(
			decoder.decode_float(&[0xff; 3], &mut [0.0; 5760 * 2]),
			Err(Error::InvalidPacket)
		);
	}
}
