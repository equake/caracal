//! Splits the byte stream carried by media messages into frames.
//!
//! Message and frame boundaries are unrelated. Each frame starts with
//! `00 00 01 <type>`:
//!
//! | type      | meaning     | header | payload length |
//! |-----------|-------------|--------|----------------|
//! | `FC` `FE` | key frame   | 16     | u32 LE @ 12    |
//!
//! A key frame also tells the frame rate (@ 5) and when it was recorded (@ 8, see [`Stamp`]).
//! | `FD`      | delta frame | 8      | u32 LE @ 4     |
//! | `FA`      | audio       | 8      | u16 LE @ 6     |
//! | `F9`      | info        | 8      | u16 LE @ 6     |

use bytes::{Buf, Bytes, BytesMut};

/// A larger payload means we lost sync.
const MAX_FRAME: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
    Mjpeg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audio {
    Alaw,
    Mulaw,
}

/// When a key frame was recorded, by the device's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stamp {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl Stamp {
    /// From the bits, starting at the lowest: second (6), minute (6), hour (5), day (5),
    /// month (4), year since 2000 (6). Live video often carries none.
    pub fn unpack(v: u32) -> Option<Self> {
        let bits = |from: u32, count: u32| ((v >> from) & ((1 << count) - 1)) as u8;
        let stamp = Self {
            year: 2000 + u16::from(bits(26, 6)),
            month: bits(22, 4),
            day: bits(17, 5),
            hour: bits(12, 5),
            minute: bits(6, 6),
            second: bits(0, 6),
        };
        let valid = (1..=12).contains(&stamp.month)
            && (1..=31).contains(&stamp.day)
            && stamp.hour < 24
            && stamp.minute < 60
            && stamp.second < 60;
        valid.then_some(stamp)
    }

    pub fn pack(self) -> u32 {
        let field = |v: u8, from: u32| u32::from(v) << from;
        (u32::from(self.year.saturating_sub(2000)) & 0x3F) << 26
            | field(self.month, 22)
            | field(self.day, 17)
            | field(self.hour, 12)
            | field(self.minute, 6)
            | field(self.second, 0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Video {
        codec: Codec,
        key: bool,
        data: Bytes,
        /// Of key frames, when told.
        fps: Option<u8>,
        at: Option<Stamp>,
    },
    Audio {
        codec: Audio,
        sample_rate: u32,
        data: Bytes,
    },
}

#[derive(Debug, Default)]
pub struct Demuxer {
    buf: BytesMut,
    codec: Option<Codec>,
}

impl Demuxer {
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// Next complete frame, or `None` until more data arrives.
    pub fn next_frame(&mut self) -> Option<Frame> {
        loop {
            if self.buf.len() < 8 {
                return None;
            }
            let b = &self.buf[..];
            let u32_at =
                |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize;
            let kind = if b.starts_with(&[0, 0, 1]) { b[3] } else { 0 };
            let (header, len) = match kind {
                0xFC | 0xFE if b.len() < 16 => return None,
                0xFC | 0xFE => (16, u32_at(12)),
                0xFD => (8, u32_at(4)),
                0xFA | 0xF9 => (8, u16::from_le_bytes([b[6], b[7]]) as usize),
                _ => {
                    self.resync();
                    continue;
                }
            };
            if len > MAX_FRAME {
                self.resync();
                continue;
            }
            if b.len() < header + len {
                return None;
            }
            let (codec_byte, rate) = (b[4], b[5]);
            let at = if header == 16 { Stamp::unpack(u32_at(8) as u32) } else { None };
            self.buf.advance(header);
            let data = self.buf.split_to(len).freeze();

            match kind {
                0xFC | 0xFE => {
                    let codec = sniff(&data, codec_byte);
                    self.codec = Some(codec);
                    let fps = Some(rate).filter(|r| (1..=120).contains(r));
                    return Some(Frame::Video { codec, key: true, data, fps, at });
                }
                0xFD => {
                    // Undecodable without a preceding key frame.
                    if let Some(codec) = self.codec {
                        return Some(Frame::Video { codec, key: false, data, fps: None, at: None });
                    }
                }
                0xFA => {
                    return Some(Frame::Audio {
                        codec: if codec_byte == 10 { Audio::Mulaw } else { Audio::Alaw },
                        sample_rate: sample_rate(rate),
                        data,
                    });
                }
                _ => {}
            }
        }
    }

    /// Drops at least one byte, up to the next possible frame start.
    fn resync(&mut self) {
        let at = self.buf[1..]
            .windows(4)
            .position(|w| w[..3] == [0, 0, 1] && w[3] >= 0xF9)
            .map(|i| i + 1)
            // Keep a tail: a marker may straddle two messages.
            .unwrap_or(self.buf.len() - 3);
        self.buf.advance(at);
    }
}

/// The payload is more reliable than the header's codec field.
fn sniff(data: &[u8], hint: u8) -> Codec {
    if data.starts_with(&[0xFF, 0xD8]) {
        return Codec::Mjpeg;
    }
    let nal = data.windows(4).take(64).find(|w| w[..3] == [0, 0, 1]).map(|w| w[3]);
    match nal {
        // VPS, SPS, PPS or AUD of H.265.
        Some(n) if n & 0x81 == 0 && (32..=35).contains(&(n >> 1)) => Codec::H265,
        Some(n) if matches!(n & 0x1F, 5..=9) && n & 0x80 == 0 => Codec::H264,
        _ if hint & 0x0F == 3 => Codec::H265,
        _ => Codec::H264,
    }
}

fn sample_rate(index: u8) -> u32 {
    const RATES: [u32; 9] = [4000, 8000, 11025, 16000, 20000, 22050, 32000, 44100, 48000];
    RATES.get((index as usize).wrapping_sub(1)).copied().unwrap_or(8000)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEVC: &[u8] = &[0, 0, 0, 1, 0x40, 1, 2, 3];

    fn key(payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0, 0, 1, 0xFC, 3, 15, 100, 56, 0, 0, 0, 0];
        v.extend((payload.len() as u32).to_le_bytes());
        v.extend(payload);
        v
    }

    fn delta(payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0, 0, 1, 0xFD];
        v.extend((payload.len() as u32).to_le_bytes());
        v.extend(payload);
        v
    }

    fn audio(payload: &[u8]) -> Vec<u8> {
        let mut v = vec![0, 0, 1, 0xFA, 14, 2];
        v.extend((payload.len() as u16).to_le_bytes());
        v.extend(payload);
        v
    }

    fn drain(d: &mut Demuxer) -> Vec<Frame> {
        std::iter::from_fn(|| d.next_frame()).collect()
    }

    #[test]
    fn any_fragmentation_gives_the_same_frames() {
        let wire = [key(HEVC), audio(&[7; 320]), delta(&[9; 50]), delta(&[])].concat();
        let mut whole = Demuxer::default();
        whole.push(&wire);
        let expected = drain(&mut whole);
        assert_eq!(expected.len(), 4);
        assert!(matches!(expected[0], Frame::Video { codec: Codec::H265, key: true, .. }));
        assert!(matches!(expected[1], Frame::Audio { codec: Audio::Alaw, sample_rate: 8000, .. }));

        for size in 1..wire.len() {
            let mut d = Demuxer::default();
            let mut got = vec![];
            for part in wire.chunks(size) {
                d.push(part);
                got.extend(drain(&mut d));
            }
            assert_eq!(got, expected, "chunk size {size}");
        }
    }

    #[test]
    fn key_frames_tell_when() {
        let at = Stamp { year: 2026, month: 12, day: 18, hour: 11, minute: 22, second: 54 };
        assert_eq!(Stamp::unpack(at.pack()), Some(at));
        assert_eq!(Stamp::unpack(0), None);
        let mut frame = key(HEVC);
        frame[8..12].copy_from_slice(&at.pack().to_le_bytes());
        let mut d = Demuxer::default();
        d.push(&frame);
        let Some(Frame::Video { fps, at: told, .. }) = d.next_frame() else { panic!() };
        assert_eq!((fps, told), (Some(15), Some(at)));
    }

    #[test]
    fn resyncs_after_garbage_and_bogus_length() {
        let mut bogus = delta(&[]);
        bogus[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut d = Demuxer::default();
        d.push(&[&[1, 2, 3, 0, 0][..], &bogus, &key(HEVC)].concat());
        assert_eq!(drain(&mut d).len(), 1);
    }

    #[test]
    fn skips_deltas_before_first_key() {
        let mut d = Demuxer::default();
        d.push(&[delta(&[1; 9]), key(&[0, 0, 0, 1, 0x67, 1])].concat());
        let frames = drain(&mut d);
        assert_eq!(frames.len(), 1);
        assert!(matches!(frames[0], Frame::Video { codec: Codec::H264, .. }));
    }

    #[test]
    fn arbitrary_bytes_never_panic_or_stall() {
        let mut x = 0x1234_5678u32;
        let mut d = Demuxer::default();
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            // Biased towards marker bytes.
            d.push(&[[0, 0, 1, 0xFC, 0xFD, 0xFA, x as u8, 0][(x >> 8) as usize % 8]]);
            while d.next_frame().is_some() {}
        }
    }
}
