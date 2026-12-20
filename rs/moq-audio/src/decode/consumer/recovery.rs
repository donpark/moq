//! Rebuilding lost packets from the redundancy later ones carry.

use moq_net::Timestamp;

use super::tests::create_packet;
use super::*;
use crate::Layout;
use crate::encode::{Config as EncodeConfig, Encoder, Input};

/// Opus recovers only when asked: with DRED on the encoder, a recovering consumer rebuilds
/// a lost packet, and a default one conceals it, counting nothing.
#[tokio::test(start_paused = true)]
async fn opus_recovers_only_when_asked() {
	let mut config = EncodeConfig::new(48_000, Layout::Mono);
	config.kind = Some(crate::encode::Kind::Voice);
	config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(32_000));
	config.dred = Some(Duration::from_millis(100));
	let mut encoder = Encoder::new(&config).unwrap();
	let mut catalog = encoder.catalog();
	catalog.warmup = None;
	let frames = encoder.frame_size();
	let packets: Vec<Bytes> = (0..60)
		.map(|packet| {
			let pcm: Vec<f32> = (packet * frames..(packet + 1) * frames)
				.map(|i| (std::f32::consts::TAU * 220.0 * i as f32 / 48_000.0).sin() * 0.3)
				.collect();
			crate::single(encoder.encode_all(&pcm).unwrap()).payload
		})
		.collect();

	for recover in [None, Some(true)] {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let producer = moq_mux::container::Producer::new(
			track.clone(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		for (index, payload) in packets.iter().enumerate().filter(|(index, _)| *index != 40) {
			create_packet(
				&track,
				Timestamp::from_micros(index as u64 * 20_000).unwrap(),
				payload.clone(),
			);
		}
		let _finished = producer.finish().unwrap();
		let mut consumer = Consumer::new(
			&broadcast.consume(),
			&catalog,
			"audio",
			Options {
				delay: Delay {
					max: Some(Duration::from_secs(10)),
					..Delay::default()
				},
				recover,
				..Options::new()
			},
		)
		.await
		.unwrap();
		let mut gaps = 0;
		while let Some(read) = consumer.read().await.unwrap() {
			if matches!(read, Read::Gap { .. }) {
				gaps += 1;
			}
		}
		assert_eq!(gaps, 0, "recover={recover:?}");
		match recover {
			None => assert_eq!(consumer.losses(), Losses::default()),
			_ => assert_eq!((consumer.losses().recovered, consumer.losses().concealed), (1, 0)),
		}
	}
}

/// How a test track shows its lost packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lost {
	/// Only the stamps skip.
	Stamps,
	/// The publisher declares the skipped starts.
	Declared,
	/// Nothing declares them, so the container reports a gap.
	Undeclared,
}

/// Writes one LiquidCodec-like packet per 80 ms group for each frame value, each carrying
/// copies of up to `copies` frames before it, leaving out the packets `lost` names (and
/// declaring their groups skipped when `declared`), then reads the whole track back: each
/// frame's stamp in microseconds and its first sample, the gaps, and the losses the
/// consumer counted.
#[allow(
	clippy::await_holding_lock,
	reason = "the codec registry is process-global, so the test holds it for the whole read"
)]
async fn redundant_track(
	values: &[f32],
	lost: &[usize],
	loss: Lost,
	recover: Option<bool>,
	copies: usize,
) -> (Vec<(u128, f32, usize)>, usize, Losses, Duration) {
	use crate::external::{self, test_codec};
	let _guard = test_codec::LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
	external::register_liquid(Some(std::sync::Arc::new(test_codec::Redundant(copies))));

	let input = Input::new(24_000, Layout::Mono);
	let mut encoder = Encoder::new(&EncodeConfig::from_input(crate::encode::Codec::Liquid, &input)).unwrap();
	let mut catalog = encoder.catalog();
	catalog.warmup = None;
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let frame = external::liquid::FRAME_SIZE;
	let packets: Vec<(u64, Bytes)> = values
		.iter()
		.enumerate()
		// Every packet is encoded, so the next one carries the lost one's copy.
		.map(|(index, value)| {
			let packet = crate::single(encoder.encode_all(&vec![*value; frame]).unwrap()).payload;
			(index as u64 * 80_000, packet)
		})
		.enumerate()
		.filter(|(index, _)| !lost.contains(index))
		.map(|(_, packet)| packet)
		.collect();
	let mut producer = moq_mux::container::Producer::new(
		track.clone(),
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
	);
	let mut previous = None;
	for (micros, payload) in &packets {
		match loss {
			// Each its own group, created so nothing declares the starts a lost group
			// leaves: the container reports the loss itself.
			Lost::Undeclared => create_packet(&track, Timestamp::from_micros(*micros).unwrap(), payload.clone()),
			// The same, with the lost groups' starts declared skipped.
			Lost::Declared => {
				if let Some(previous) = previous.filter(|previous| micros - previous > 80_000) {
					track.requests().skip_groups(previous + 1..*micros);
				}
				create_packet(&track, Timestamp::from_micros(*micros).unwrap(), payload.clone());
			}
			Lost::Stamps => {
				producer
					.write(
						moq_mux::container::Frame::new(Timestamp::from_micros(*micros).unwrap(), payload.clone())
							.with_keyframe(true),
					)
					.unwrap();
				producer.cut(None).unwrap();
			}
		}
		previous = Some(*micros);
	}
	let _finished = producer.finish().unwrap();

	let mut consumer = Consumer::new(
		&broadcast.consume(),
		&catalog,
		"audio",
		Options {
			delay: Delay {
				max: Some(Duration::from_secs(10)),
				..Delay::default()
			},
			estimate: false,
			recover,
			..Options::new()
		},
	)
	.await
	.unwrap();
	let delay = consumer.delay();
	let mut frames = Vec::new();
	let mut gaps = 0;
	while let Some(read) = consumer.read().await.unwrap() {
		match read {
			Read::Frame(f) => {
				let samples: Vec<f32> = f
					.data
					.as_chunks::<4>()
					.0
					.iter()
					.map(|chunk| f32::from_le_bytes(*chunk))
					.collect();
				frames.push((f.timestamp.as_micros().unwrap(), samples[0], samples.len()));
			}
			Read::Gap { .. } => gaps += 1,
			Read::End { .. } => {}
		}
	}
	let losses = consumer.losses();
	external::register_liquid(None);
	(frames, gaps, losses, delay)
}

/// Equal within the rounding of the stand-in's mean.
fn close(a: &[f32], b: &[f32]) -> bool {
	a.len() == b.len() && a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-5)
}

/// The value each 80 ms frame codes: distinct, so a rebuilt frame shows where it came from.
fn ramp(count: usize) -> Vec<f32> {
	(0..count).map(|index| 0.01 * (index + 1) as f32).collect()
}

/// A single lost packet is rebuilt exactly from the copy the next packet carries, at its
/// own place in the timeline, with no gap: whether the container declares the loss or the
/// stamps alone show it, and however many copies packets carry.
#[tokio::test(start_paused = true)]
async fn a_lost_packet_is_rebuilt_from_the_next() {
	for (loss, copies) in [
		(Lost::Stamps, 1),
		(Lost::Declared, 1),
		(Lost::Undeclared, 1),
		(Lost::Undeclared, 3),
	] {
		let values = ramp(6);
		let (frames, gaps, losses, delay) = redundant_track(&values, &[2], loss, None, copies).await;
		assert_eq!(gaps, 0, "loss={loss:?}: {frames:?}");
		assert_eq!(losses.recovered, 1, "loss={loss:?}");
		assert_eq!(losses.concealed, 0);
		// The first frame loses the decoder's priming; every frame after it is whole.
		let decoded: Vec<f32> = frames.iter().map(|frame| frame.1).collect();
		assert!(close(&decoded, &values), "loss={loss:?}: {decoded:?}");
		for pair in frames.windows(2) {
			let ends = pair[0].0 + pair[0].2 as u128 * 1_000_000 / 24_000;
			assert_eq!(pair[1].0, ends, "loss={loss:?}: the timeline broke at {}", pair[1].0);
		}
		// The look-ahead is one frame of playout delay, and nothing more.
		assert_eq!(delay, Duration::from_millis(80));
	}
}

/// With one copy per packet, only the packet right before the next one has a copy, so in a
/// burst of two the first is concealed and the second rebuilt.
#[tokio::test(start_paused = true)]
async fn a_burst_conceals_all_but_the_last() {
	let values = ramp(7);
	let (frames, gaps, losses, _) = redundant_track(&values, &[2, 3], Lost::Undeclared, None, 1).await;
	assert_eq!(gaps, 0, "{frames:?}");
	assert_eq!((losses.recovered, losses.concealed), (1, 1));
	let decoded: Vec<f32> = frames.iter().map(|frame| frame.1).collect();
	let mut expected = values.clone();
	expected[2] = crate::external::test_codec::CONCEALED;
	assert!(close(&decoded, &expected), "{decoded:?}");
	let stamps: Vec<u128> = frames.iter().skip(1).map(|frame| frame.0).collect();
	let want: Vec<u128> = (1..7).map(|index| index * 80_000 - 20_000).collect();
	assert_eq!(stamps, want, "frames moved off the timeline");
}

/// With three copies per packet, a burst of up to three is rebuilt whole, each frame from
/// its own copy at its own place; in a longer one only the frames past the copies are
/// concealed.
#[tokio::test(start_paused = true)]
async fn deeper_copies_rebuild_a_burst() {
	let values = ramp(9);
	let (frames, gaps, losses, _) = redundant_track(&values, &[2, 3, 4], Lost::Undeclared, None, 3).await;
	assert_eq!(gaps, 0, "{frames:?}");
	assert_eq!((losses.recovered, losses.concealed), (3, 0));
	let decoded: Vec<f32> = frames.iter().map(|frame| frame.1).collect();
	assert!(close(&decoded, &values), "{decoded:?}");
	let stamps: Vec<u128> = frames.iter().skip(1).map(|frame| frame.0).collect();
	let want: Vec<u128> = (1..9).map(|index| index * 80_000 - 20_000).collect();
	assert_eq!(stamps, want, "frames moved off the timeline");

	let (frames, gaps, losses, _) = redundant_track(&values, &[2, 3, 4, 5], Lost::Undeclared, None, 3).await;
	assert_eq!(gaps, 0, "{frames:?}");
	assert_eq!((losses.recovered, losses.concealed), (3, 1));
	let decoded: Vec<f32> = frames.iter().map(|frame| frame.1).collect();
	let mut expected = values.clone();
	expected[2] = crate::external::test_codec::CONCEALED;
	assert!(close(&decoded, &expected), "{decoded:?}");
}

/// A hole longer than the codec bridges is still a gap, and so is any hole when the
/// caller turns recovery off.
#[tokio::test(start_paused = true)]
async fn long_holes_and_opting_out_keep_the_gap() {
	let values = ramp(20);
	let lost: Vec<usize> = (2..16).collect();
	let (_, gaps, losses, _) = redundant_track(&values, &lost, Lost::Undeclared, None, 3).await;
	assert_eq!(gaps, 1);
	assert_eq!((losses.recovered, losses.concealed, losses.gaps), (0, 0, 1));

	let (frames, gaps, losses, delay) = redundant_track(&ramp(6), &[2], Lost::Undeclared, Some(false), 3).await;
	assert_eq!(gaps, 1, "{frames:?}");
	assert_eq!(losses, Losses::default());
	assert_eq!(delay, Duration::ZERO);
}
