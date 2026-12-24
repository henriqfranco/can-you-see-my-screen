//! Sound: from what was captured to Opus, and from Opus to the speakers. All in 48 kHz stereo.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use bytes::{BufMut, Bytes, BytesMut};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use opus::{Application, Bitrate, Channels, Decoder, Encoder};
use tokio::sync::mpsc;

use crate::room::Id;

pub const RATE: u32 = 48_000;
/// 20 ms per packet, two channels.
const PACKET: usize = RATE as usize / 50 * 2;
/// Reserve before playing: absorbs network jitter.
const START: usize = PACKET * 3;
const LIMIT: usize = PACKET * 10;

/// Takes captured sound and sends numbered packets.
pub struct AudioInput {
    encoder: Encoder,
    pending: Vec<f32>,
    sequence: u16,
    on: Arc<AtomicBool>,
    out: mpsc::Sender<Bytes>,
}

impl AudioInput {
    /// `on` can change while sharing; nothing is sent while it is false.
    pub fn new(on: Arc<AtomicBool>, out: mpsc::Sender<Bytes>) -> Result<Self> {
        let mut encoder = Encoder::new(RATE, Channels::Stereo, Application::Audio)?;
        encoder.set_bitrate(Bitrate::Bits(128_000))?;
        Ok(Self { encoder, pending: Vec::new(), sequence: 0, on, out })
    }

    pub fn push(&mut self, samples: &[f32]) {
        if !self.on.load(Relaxed) {
            return self.pending.clear();
        }
        self.pending.extend_from_slice(samples);
        let (packets, rest) = self.pending.as_chunks::<PACKET>();
        for packet in packets {
            // Fits in a datagram even with the smallest MTU.
            let mut encoded = [0; 1000];
            let Ok(len) = self.encoder.encode_float(packet, &mut encoded) else { continue };
            let mut data = BytesMut::with_capacity(2 + len);
            data.put_u16(self.sequence);
            data.put_slice(&encoded[..len]);
            self.sequence = self.sequence.wrapping_add(1);
            self.out.try_send(data.freeze()).ok();
        }
        self.pending = rest.to_vec();
    }
}

/// Sound queue with a reserve: plays only after gathering a little, and discards whatever lags too far behind.
#[derive(Default)]
pub struct Buffer {
    samples: VecDeque<f32>,
    playing: bool,
}

impl Buffer {
    pub fn push(&mut self, samples: &[f32]) {
        self.samples.extend(samples);
        if self.samples.len() > LIMIT {
            self.samples.drain(..self.samples.len() - START);
        }
    }

    pub fn fill(&mut self, out: &mut [f32], volume: f32) {
        self.playing |= self.samples.len() >= START;
        for sample in out {
            let next = if self.playing { self.samples.pop_front() } else { None };
            self.playing &= next.is_some();
            *sample = next.unwrap_or(0.0) * volume;
        }
    }
}

/// Decodes one stream, in order, covering for lost packets.
struct Track {
    from: Id,
    decoder: Decoder,
    last: Option<u16>,
}

impl Track {
    fn new(from: Id) -> Result<Self> {
        Ok(Self { from, decoder: Decoder::new(RATE, Channels::Stereo)?, last: None })
    }

    fn decode(&mut self, data: &[u8], mut play: impl FnMut(&[f32])) {
        let Some((sequence, packet)) = data.split_first_chunk() else { return };
        let sequence = u16::from_be_bytes(*sequence);
        let step = self.last.map_or(1, |last| sequence.wrapping_sub(last) as i16);
        if (-50..=0).contains(&step) {
            return; // late or repeated
        }
        let mut samples = [0.0; PACKET];
        if (2..=4).contains(&step) {
            for _ in 1..step {
                if self.decoder.decode_float(&[], &mut samples, false).is_ok() {
                    play(&samples);
                }
            }
        }
        if let Ok(frames) = self.decoder.decode_float(packet, &mut samples, false) {
            play(&samples[..frames * 2]);
            self.last = Some(sequence);
        }
    }
}

/// Volume from 0 to 1, adjustable while playing.
#[derive(Clone)]
pub struct Volume(Arc<AtomicU32>);

impl Volume {
    pub fn new(value: f32) -> Self {
        Self(Arc::new(AtomicU32::new(value.to_bits())))
    }
    pub fn set(&self, value: f32) {
        self.0.store(value.to_bits(), Relaxed);
    }
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Relaxed))
    }
}

pub fn start_player(mut packets: mpsc::Receiver<(Id, Bytes)>, volume: Volume) {
    thread::spawn(move || {
        let buffer = Arc::new(Mutex::new(Buffer::default()));
        let mut track: Option<Track> = None;
        let mut output: Option<(cpal::Stream, Arc<AtomicBool>)> = None;
        let mut last_try: Option<Instant> = None;
        while let Some((from, data)) = packets.blocking_recv() {
            // Opens on the first sound and reopens if the device disappears (headphones unplugged, for example).
            let broken = output.as_ref().is_none_or(|(_, failed)| failed.load(Relaxed));
            if broken && last_try.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
                last_try = Some(Instant::now());
                output = open_output(buffer.clone(), volume.clone())
                    .inspect_err(|error| eprintln!("no sound output: {error:#}"))
                    .ok();
            }
            if track.as_ref().is_none_or(|t| t.from != from) {
                *buffer.lock().unwrap() = Buffer::default();
                track = Track::new(from).ok();
            }
            if let Some(track) = &mut track {
                track.decode(&data, |samples| buffer.lock().unwrap().push(samples));
            }
        }
    });
}

fn open_output(buffer: Arc<Mutex<Buffer>>, volume: Volume) -> Result<(cpal::Stream, Arc<AtomicBool>)> {
    let device = cpal::default_host().default_output_device().context("no device")?;
    let config = cpal::StreamConfig { channels: 2, sample_rate: RATE, buffer_size: cpal::BufferSize::Default };
    let failed = Arc::new(AtomicBool::new(false));
    let on_error = failed.clone();
    let stream = device.build_output_stream(
        config,
        move |out: &mut [f32], _: &_| buffer.lock().unwrap().fill(out, volume.get()),
        move |error: cpal::Error| {
            eprintln!("sound output: {error}");
            if matches!(error.kind(), cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::StreamInvalidated) {
                on_error.store(true, Relaxed);
            }
        },
        None,
    )?;
    stream.play()?;
    Ok((stream, failed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    #[test]
    fn sound_survives_lost_and_late_packets() {
        let (tx, mut rx) = mpsc::channel(64);
        let on = Arc::new(AtomicBool::new(true));
        let mut input = AudioInput::new(on.clone(), tx).unwrap();
        let tone: Vec<f32> =
            (0..RATE).flat_map(|n| [(n as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 0.5; 2]).collect();
        for chunk in tone.chunks(1022) {
            input.push(chunk);
        }
        let mut packets: Vec<Bytes> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(packets.len(), 50);
        on.store(false, Relaxed);
        input.push(&tone);
        assert!(rx.try_recv().is_err(), "sound went out while turned off");
        let late = packets.remove(20);
        packets.insert(25, late);

        let mut track = Track::new(1).unwrap();
        let mut heard = Vec::new();
        for packet in &packets {
            track.decode(packet, |samples| heard.extend_from_slice(samples));
        }
        assert_eq!(heard.len(), PACKET * 50); // the lost one was covered, the late one discarded
        assert!((level(&heard[PACKET * 5..]) - 0.35).abs() < 0.03, "{}", level(&heard[PACKET * 5..]));
        track.decode(&[1], |_| panic!("garbage must not play"));
    }

    #[test]
    fn waits_for_a_reserve_and_never_lags_far_behind() {
        let mut buffer = Buffer::default();
        let mut out = [0.0; 4];
        buffer.push(&vec![1.0; START - 2]);
        buffer.fill(&mut out, 1.0);
        assert_eq!(out, [0.0; 4]);
        buffer.push(&[1.0; 2]);
        buffer.fill(&mut out, 0.5);
        assert_eq!(out, [0.5; 4]);
        for _ in 0..100 {
            buffer.push(&[1.0; PACKET]);
        }
        assert!(buffer.samples.len() <= LIMIT);
    }
}
