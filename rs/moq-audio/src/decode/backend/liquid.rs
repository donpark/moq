//! LiquidCodec through the application-registered implementation (see [`crate::external`]).

use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;

use super::{Backend, Submitted};
use crate::decode::Decoded;
use crate::external::{self, ExternalDecoder};
use crate::{Activity, Error, Layout};

pub(super) const NAME: &str = "liquid";

/// One packet's media.
const FRAME: std::time::Duration = std::time::Duration::from_millis(80);

pub(super) struct Liquid {
	inner: AssertUnwindSafe<Box<dyn ExternalDecoder>>,
	/// Outputs submitted but not yet received.
	ready: VecDeque<Decoded>,
}

impl Liquid {
	/// The registered implementation, for a rendition it can play.
	pub(super) fn configured(
		catalog: &hang::catalog::AudioConfig,
	) -> Result<std::sync::Arc<dyn external::ExternalCodec>, Error> {
		if catalog.sample_rate != external::liquid::SAMPLE_RATE || catalog.channel_count != 1 {
			return Err(Error::Unsupported(format!(
				"liquid is 24 kHz mono, not {} Hz x {}",
				catalog.sample_rate, catalog.channel_count
			)));
		}
		external::liquid().ok_or_else(|| Error::Unsupported("no liquid codec implementation is registered".into()))
	}

	pub(super) fn open(catalog: &hang::catalog::AudioConfig) -> Result<Box<dyn Backend>, Error> {
		let codec = Self::configured(catalog)?;
		let inner = codec
			.decoder()
			.map_err(|err| Error::Unsupported(format!("liquid decoder: {err}")))?;
		Ok(Box::new(Self {
			inner: AssertUnwindSafe(inner),
			ready: VecDeque::new(),
		}))
	}

	fn push(&mut self, samples: Result<Vec<f32>, String>) -> Result<(), Error> {
		let samples = samples.map_err(|err| Error::Decode(format!("liquid: {err}")))?;
		if samples.len() != external::liquid::FRAME_SIZE {
			return Err(Error::Decode(format!(
				"liquid decoder returned {} samples, not {}",
				samples.len(),
				external::liquid::FRAME_SIZE
			)));
		}
		self.ready.push_back(Decoded {
			samples,
			activity: Activity::Active,
		});
		Ok(())
	}
}

impl Backend for Liquid {
	fn decode(&mut self, packet: &[u8]) -> Result<Submitted, Error> {
		// An empty packet marks one lost packet, as for Opus: the implementation
		// conceals one frame. A consumer that recovers calls `recover` with the next
		// packet instead.
		let samples = if packet.is_empty() {
			self.inner.recover(None, 0)
		} else {
			self.inner.decode(packet)
		};
		self.push(samples).map(Ok)
	}

	fn receive(&mut self) -> Result<Option<Decoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		Ok(())
	}

	fn reset(&mut self) -> Result<(), Error> {
		self.ready.clear();
		self.inner.reset();
		Ok(())
	}

	/// A packet carries copies of the frames before it, so the lost packets right before
	/// one are rebuilt once it arrives: one 80 ms frame of look-ahead, however many copies.
	fn recovery(&self) -> Option<crate::decode::Recovery> {
		Some(crate::decode::Recovery::new(
			FRAME,
			std::time::Duration::from_secs(1),
			true,
		))
	}

	fn recover(&mut self, next: Option<&[u8]>, frames_to_next: usize) -> Result<bool, Error> {
		let next = next.filter(|packet| !packet.is_empty());
		let samples = self.inner.recover(next, frames_to_next);
		self.push(samples)?;
		// The implementation rebuilds a frame from the copy `next` carries: a packet of
		// `k` frames' bytes holds copies of the `k - 1` frames before it.
		Ok(frames_to_next >= 1
			&& next.is_some_and(|packet| packet.len() / external::liquid::FRAME_BYTES > frames_to_next))
	}

	fn sample_rate(&self) -> u32 {
		external::liquid::SAMPLE_RATE
	}

	fn layout(&self) -> Layout {
		Layout::Mono
	}

	fn delay(&self) -> usize {
		external::liquid::DECODER_DELAY
	}

	fn name(&self) -> &str {
		NAME
	}
}
