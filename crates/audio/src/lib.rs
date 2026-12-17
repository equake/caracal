//! Plays what a camera hears on the default output.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, SampleFormat, SizedSample, StreamConfig};
use nvr_device::{AudioCodec, AudioPacket};

/// Collected before playing, so that packets may arrive unevenly.
const BUFFER_MS: u32 = 150;
/// Sound later than this is dropped, as the picture does not wait for it.
const MAX_DELAY_MS: u32 = 500;
/// A device that fails sooner than this will not work by opening it again.
const STABLE: Duration = Duration::from_secs(5);

/// An open output. Dropping it stops the sound.
pub struct Speaker {
    _stream: cpal::Stream,
    queue: Arc<Mutex<Queue>>,
    broken: Arc<AtomicBool>,
    opened: Instant,
}

impl Speaker {
    /// `broke` runs on another thread if the device goes away.
    pub fn open(broke: impl Fn() + Send + 'static) -> Result<Self, String> {
        let device = cpal::default_host().default_output_device().ok_or("no sound device")?;
        let config = device.default_output_config().map_err(|e| e.to_string())?;
        let queue = Arc::new(Mutex::new(Queue::default()));
        let broken = Arc::new(AtomicBool::new(false));
        let failed = {
            let broken = broken.clone();
            move |e: cpal::Error| match e.kind() {
                ErrorKind::DeviceChanged | ErrorKind::Xrun | ErrorKind::RealtimeDenied => {
                    log::debug!("sound: {e}");
                }
                _ => {
                    log::warn!("sound: {e}");
                    broken.store(true, Ordering::Release);
                    broke();
                }
            }
        };
        let build = match config.sample_format() {
            SampleFormat::F32 => start::<f32>,
            SampleFormat::I16 => start::<i16>,
            SampleFormat::I32 => start::<i32>,
            SampleFormat::U8 => start::<u8>,
            other => return Err(format!("unsupported sound format {other}")),
        };
        let stream =
            build(&device, config.into(), queue.clone(), failed).map_err(|e| e.to_string())?;
        Ok(Self { _stream: stream, queue, broken, opened: Instant::now() })
    }

    /// Where to send the packets of a camera, which replaces the previous one.
    pub fn feed(&self) -> impl Fn(&AudioPacket) + Send + Sync + 'static {
        let queue = self.queue.clone();
        *lock(&queue) = Queue::default();
        move |packet| lock(&queue).push(packet)
    }

    /// Whether it must be opened again.
    pub fn broken(&self) -> bool {
        self.broken.load(Ordering::Acquire)
    }

    pub fn was_stable(&self) -> bool {
        self.opened.elapsed() > STABLE
    }
}

fn start<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: StreamConfig,
    queue: Arc<Mutex<Queue>>,
    failed: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, cpal::Error> {
    let (channels, rate) = (usize::from(config.channels).max(1), config.sample_rate);
    let fill = move |out: &mut [T], _: &cpal::OutputCallbackInfo| {
        let mut queue = lock(&queue);
        for frame in out.chunks_mut(channels) {
            frame.fill(T::from_sample(queue.next(rate)));
        }
    };
    let stream = device.build_output_stream(config, fill, failed, None)?;
    stream.play()?;
    Ok(stream)
}

/// Samples waiting to be played, still at the rate of the camera.
#[derive(Default)]
struct Queue {
    samples: VecDeque<i16>,
    rate: u32,
    /// How far between the first two samples, from 0 to 1.
    position: f32,
    /// False while collecting samples.
    playing: bool,
}

impl Queue {
    fn push(&mut self, packet: &AudioPacket) {
        if self.rate != packet.sample_rate {
            *self = Self { rate: packet.sample_rate, ..Self::default() };
        }
        let decode = match packet.codec {
            AudioCodec::PcmAlaw => alaw,
            AudioCodec::PcmMulaw => mulaw,
        };
        self.samples.extend(packet.data.iter().map(|b| decode(*b)));
        if self.samples.len() > self.count(MAX_DELAY_MS) {
            self.samples.drain(..self.samples.len() - self.count(BUFFER_MS));
        }
    }

    fn count(&self, ms: u32) -> usize {
        (self.rate / 1000 * ms) as usize
    }

    /// Next sample for an output of the given rate.
    fn next(&mut self, rate: u32) -> f32 {
        if !self.playing && self.samples.len() > self.count(BUFFER_MS) {
            self.playing = true;
        }
        let (true, Some(&a), Some(&b)) = (self.playing, self.samples.front(), self.samples.get(1))
        else {
            self.playing = false;
            return 0.0;
        };
        let sample = f32::from(a) + (f32::from(b) - f32::from(a)) * self.position;
        self.position += self.rate as f32 / rate.max(1) as f32;
        while self.position >= 1.0 {
            self.position -= 1.0;
            self.samples.pop_front();
        }
        sample / 32768.0
    }
}

/// ITU-T G.711 A-law to 16 bits.
fn alaw(byte: u8) -> i16 {
    let v = byte ^ 0x55;
    let (exponent, mantissa) = (v >> 4 & 7, i16::from(v & 0x0F) << 4);
    let magnitude = match exponent {
        0 => mantissa + 8,
        e => (mantissa + 0x108) << (e - 1),
    };
    if v & 0x80 != 0 { magnitude } else { -magnitude }
}

/// ITU-T G.711 mu-law to 16 bits.
fn mulaw(byte: u8) -> i16 {
    let v = !byte;
    let magnitude = (((i16::from(v & 0x0F) << 3) + 0x84) << (v >> 4 & 7)) - 0x84;
    if v & 0x80 != 0 { -magnitude } else { magnitude }
}

/// The queue is always valid, so a poisoned lock is still usable.
fn lock(m: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(byte: u8, len: usize) -> AudioPacket {
        AudioPacket { codec: AudioCodec::PcmAlaw, sample_rate: 8000, data: vec![byte; len].into() }
    }

    #[test]
    fn g711() {
        // Silence, the loudest values and one in between, from the standard's tables.
        assert_eq!([0xD5, 0x55, 0xAA, 0x2A, 0x80].map(alaw), [8, -8, 32256, -32256, 5504]);
        assert_eq!([0xFF, 0x7F, 0x80, 0x00, 0xF0].map(mulaw), [0, 0, 32124, -32124, 120]);
    }

    #[test]
    fn collects_before_playing_and_after_running_dry() {
        let mut q = Queue::default();
        assert_eq!(q.next(48000), 0.0);
        for _ in 0..2 {
            q.push(&packet(0xAA, 320));
            assert_eq!(q.next(48000), 0.0, "not enough yet");
            q.push(&packet(0xAA, 1280));
            let played = (0..20_000).take_while(|_| q.next(48000) > 0.9).count();
            // 1600 samples, at six times the rate.
            assert!((9580..=9600).contains(&played), "{played}");
            q.samples.clear();
        }
    }

    #[test]
    fn late_sound_is_dropped() {
        let mut q = Queue::default();
        for _ in 0..100 {
            q.push(&packet(0xAA, 320));
            assert!(q.samples.len() <= 4000);
        }
        assert!(q.samples.len() >= 1200);
    }
}
