//! What goes inside of KCP: the requests to the camera, and the pictures and sound from it.

use md5::{Digest as _, Md5};

use crate::crypto;

const WRAPPER: usize = 20;
const WRAPPED: u16 = 0x7010;
const HELLO: u16 = 0x7012;

pub const START: u32 = 0x11FF;
pub const STOP: u32 = 0x12FF;
pub const ALIVE: u32 = 0x888E;
/// A web request to the camera, and its answer.
pub const WEB: u32 = 0x8000;
pub const WEB_ANSWER: u32 = 0x8001;
/// Of what is on the card.
pub const PLAY: u32 = 0x131A;
pub const PLAY_ANSWER: u32 = 0x131B;

const MAGIC: u32 = 0x5656_5099;
/// Of a request or an answer, before its body.
const HEAD: usize = 52;

const KEYFRAME: u8 = 0xFC;
const PICTURE: u8 = 0xFD;
const SOUND: u8 = 0xFA;
const NOTE: u8 = 0xF9;
/// How much of a picture is scrambled, at most.
const SCRAMBLED: usize = 0x80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    Video {
        codec: Codec,
        keyframe: bool,
        /// Of the camera, in milliseconds.
        time: u32,
        /// With start codes.
        data: Vec<u8>,
    },
    /// G.711 mu-law, 8 kHz.
    Audio { data: Vec<u8> },
}

fn wrap(kind: u16, mode: u8, data: &[u8]) -> Vec<u8> {
    let mut out = vec![0xFF, 1, 0, 0];
    for _ in 0..2 {
        out.extend((u32::from_le_bytes(crypto::random()) & 0x0FFF_FFFF).to_le_bytes());
    }
    out.extend([0, mode]);
    out.extend(kind.to_le_bytes());
    out.extend((data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    out
}

/// Also tells the camera by which way we want the pictures.
pub fn hello(direct: bool) -> Vec<u8> {
    wrap(HELLO, if direct { 2 } else { 1 }, &[])
}

/// Of the camera, as the cloud tells them.
pub struct Key {
    pub host: String,
    pub licence: String,
}

pub fn request(key: &Key, command: u32, count: u32, body: &[u8]) -> Vec<u8> {
    let length = body.len() as u32;
    let password =
        if key.host.len() > 32 { &key.host } else { key.host.get(..16).unwrap_or(&key.host) };
    let login = format!(
        "admin|{password}|{MAGIC}|{count}|{command}|{length}|meari.p2p.ppcs|{}",
        key.licence
    );
    let mut out = vec![];
    for word in [MAGIC, 1, count, command] {
        out.extend(word.to_be_bytes());
    }
    out.extend(Md5::digest(login).iter().flat_map(|b| format!("{b:02x}").into_bytes()));
    out.extend(length.to_be_bytes());
    out.extend_from_slice(body);
    wrap(WRAPPED, 0, &out)
}

/// Of the camera to a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub command: u32,
    /// That of the request.
    pub count: u32,
    pub body: Vec<u8>,
}

pub fn answer(message: &[u8]) -> Option<Answer> {
    let data = unwrap(message);
    let word = |at: usize| Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?));
    if word(0)? != MAGIC {
        return None;
    }
    let end = HEAD.checked_add(word(48)? as usize)?;
    Some(Answer { command: word(12)?, count: word(8)?, body: data.get(HEAD..end)?.to_vec() })
}

/// Which pictures to send.
pub fn stream(number: u8) -> [u8; 8] {
    [0, 0, 0, 0, number, 0, 0, 0]
}

/// Whether pictures can be shown from here on.
pub fn starts_keyframe(segment: &[u8]) -> bool {
    let inside =
        if segment.starts_with(&[0xFF, 1]) { segment.get(WRAPPER..) } else { Some(segment) };
    inside.is_some_and(|data| data.starts_with(&[0, 0, 1, KEYFRAME]))
}

fn unwrap(message: &[u8]) -> &[u8] {
    if !message.starts_with(&[0xFF, 1]) || message.len() < WRAPPER {
        return message;
    }
    let kind = u16::from_le_bytes([message[14], message[15]]);
    let length = word(message, 16).unwrap_or(0) as usize;
    match message.get(WRAPPER..WRAPPER.saturating_add(length)) {
        Some(data) if kind != HELLO => data,
        _ => &[],
    }
}

fn word(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn next_mark(data: &[u8], from: usize) -> Option<usize> {
    let marks = |w: &[u8]| w[..3] == [0, 0, 1] && [NOTE, SOUND, KEYFRAME, PICTURE].contains(&w[3]);
    Some(from + data.get(from..)?.windows(4).position(marks)?)
}

fn is_annex_b(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1])
}

/// What tells pictures of one size from those of another: the sequence parameters.
pub fn header(codec: Codec, data: &[u8]) -> Option<Vec<u8>> {
    let mark = |w: &[u8]| w[..3] == [0, 0, 1];
    let mut rest = data;
    loop {
        rest = &rest[rest.windows(3).position(mark)? + 3..];
        let kind = *rest.first()?;
        let found = match codec {
            Codec::H264 => kind & 0x1F == 7,
            Codec::H265 => kind >> 1 & 0x3F == 33,
        };
        if found {
            let end = rest.windows(3).position(mark).unwrap_or(rest.len()).min(256);
            // The next mark may have a zero more.
            let found = &rest[..end];
            let zeros = found.iter().rev().take_while(|b| **b == 0).count();
            return Some(found[..found.len() - zeros].to_vec());
        }
    }
}

/// Reads the frames of a camera. Each may be scrambled or not.
#[derive(Default)]
pub struct Reader {
    codec: Option<Codec>,
    scrambled: bool,
}

impl Reader {
    /// The frames in a message, which has them whole.
    pub fn read(&mut self, message: &[u8]) -> Vec<Packet> {
        let data = unwrap(message);
        let mut out = vec![];
        let mut at = 0;
        while let Some(start) = next_mark(data, at) {
            let rest = &data[start..];
            let end = next_mark(rest, 4).unwrap_or(rest.len());
            let (packet, taken) = match rest[3] {
                KEYFRAME | PICTURE => self.picture(rest, end),
                SOUND => self.sound(rest, end),
                _ => (None, end),
            };
            out.extend(packet);
            at = start + taken.max(4);
        }
        out
    }

    /// What is there, and how much of `rest` it took. `end` is where the next seems to start.
    fn picture(&mut self, rest: &[u8], end: usize) -> (Option<Packet>, usize) {
        let keyframe = rest[3] == KEYFRAME;
        let short = if keyframe { 0x30 } else { 0x28 };
        let long = short + 12;
        let Some(tail) = rest.get(short..) else { return (None, end) };
        let clear = crypto::unscramble_media(&tail[..tail.len().min(SCRAMBLED)]);
        for scrambled in [self.scrambled, !self.scrambled] {
            let head = if scrambled { &clear[..] } else { &tail[..tail.len().min(SCRAMBLED)] };
            let (from, taken) = if is_annex_b(head) {
                (short, end)
            } else if head.get(12..).is_some_and(is_annex_b) {
                let length = word(head, 8).unwrap_or(0) as usize;
                (long, if length == 0 { end } else { long.saturating_add(length) })
            } else {
                continue;
            };
            // Cut short.
            if taken > rest.len() {
                return (None, end);
            }
            let mut data = rest[from..taken].to_vec();
            if scrambled {
                let head = &head[from - short..];
                let length = head.len().min(data.len());
                data[..length].copy_from_slice(&head[..length]);
            }
            let time = if from == short { word(rest, short - 12) } else { word(head, 0) };
            self.scrambled = scrambled;
            self.codec = codec(&data).or(self.codec);
            let Some(codec) = self.codec else { return (None, taken) };
            let packet = Packet::Video { codec, keyframe, time: time.unwrap_or(0), data };
            return (Some(packet), taken);
        }
        (None, end)
    }

    fn sound(&self, rest: &[u8], end: usize) -> (Option<Packet>, usize) {
        const SHORT: usize = 0x28;
        const LONG: usize = SHORT + 12;
        let Some(tail) = rest.get(SHORT..) else { return (None, end) };
        let fits = |length: Option<u32>| {
            length.map(|l| l as usize).filter(|l| (1..2000).contains(l) && LONG + l <= rest.len())
        };
        if let Some(length) = fits(word(tail, 8)) {
            let data = rest[LONG..LONG + length].to_vec();
            return (Some(Packet::Audio { data }), LONG + length);
        }
        let clear = |to: usize| {
            let whole = (to - SHORT) / 8 * 8;
            [&crypto::unscramble_media(&tail[..whole]), &rest[SHORT + whole..to]].concat()
        };
        if let Some(length) =
            fits(tail.get(..16).and_then(|t| word(&crypto::unscramble_media(t), 8)))
        {
            let data = clear(LONG + length)[12..].to_vec();
            return (Some(Packet::Audio { data }), LONG + length);
        }
        if end <= SHORT {
            return (None, end);
        }
        let data = if self.scrambled { clear(end) } else { rest[SHORT..end].to_vec() };
        (Some(Packet::Audio { data }), end)
    }
}

/// From the first unit, if it is one that tells.
fn codec(data: &[u8]) -> Option<Codec> {
    let start = data.windows(3).take(2).position(|w| w == [0, 0, 1])?;
    let unit = data.get(start + 3..start + 5)?;
    match unit[0] {
        0x40 | 0x42 | 0x44 if unit[1] == 1 => Some(Codec::H265),
        first if first & 0x9F == 7 => Some(Codec::H264),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNIT: &[u8] = b"\0\0\0\x01\x67pretend this is a picture, longer than what is scrambled \
        of it, which is no more than one hundred and twenty eight bytes from the start of all, \
        so that something is left as it was";

    /// Scrambles as the camera does.
    fn scramble(frame: &mut [u8], from: usize, most: usize) {
        let whole = (frame.len() - from).min(most) / 8 * 8;
        let hidden = crypto::scramble_media(&frame[from..from + whole]);
        frame[from..from + whole].copy_from_slice(&hidden);
    }

    fn frame(kind: u8, long: bool, scrambled: bool, data: &[u8]) -> Vec<u8> {
        let short = if kind == KEYFRAME { 0x30 } else { 0x28 };
        let mut out = vec![0, 0, 1, kind];
        out.resize(if long { short } else { short - 12 }, 0xEE);
        out.extend(1234u32.to_le_bytes());
        out.extend([0xEE; 4]);
        out.extend((data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        if scrambled {
            scramble(&mut out, short, if kind == SOUND { usize::MAX } else { SCRAMBLED });
        }
        out
    }

    #[test]
    fn reads_every_layout() {
        for (long, scrambled) in [(false, false), (false, true), (true, false), (true, true)] {
            let sound = vec![0x7F; 320];
            let all = [
                frame(KEYFRAME, long, scrambled, UNIT),
                frame(SOUND, long, scrambled, &sound),
                frame(PICTURE, long, scrambled, UNIT),
            ]
            .concat();
            let read = Reader::default().read(&wrap(WRAPPED, 0, &all));
            let video = |keyframe| Packet::Video {
                codec: Codec::H264,
                keyframe,
                time: 1234,
                data: UNIT.to_vec(),
            };
            let expected = [video(true), Packet::Audio { data: sound }, video(false)];
            assert_eq!(read, expected, "long {long}, scrambled {scrambled}");
        }
    }

    #[test]
    fn survives_damage() {
        let whole = wrap(WRAPPED, 0, &frame(KEYFRAME, true, true, UNIT));
        for cut in 0..whole.len() {
            assert!(Reader::default().read(&whole[..cut]).is_empty(), "{cut}");
        }
        let inside = &whole[WRAPPER..];
        for cut in 0..inside.len() {
            Reader::default().read(&inside[..cut]);
        }
        assert!(Reader::default().read(&hello(true)).is_empty());
    }

    #[test]
    fn finds_what_tells_the_size() {
        let h264 = b"\0\0\0\x01\x09\x10\0\0\0\x01\x67ab\0\0\0\x01\x68c\0\0\x01\x65picture";
        assert_eq!(header(Codec::H264, h264).unwrap(), b"\x67ab");
        assert_eq!(header(Codec::H265, b"\0\0\x01\x40v\0\0\x01\x42\x01s").unwrap(), b"\x42\x01s");
        assert_eq!(header(Codec::H264, b"\0\0\x01\x65picture"), None);
        assert_eq!(header(Codec::H264, b"\0\0\x01"), None);
    }

    #[test]
    fn asks_as_the_app_does() {
        let key =
            Key { host: "0123456789abcdefXYZ".into(), licence: "00000000000123456789".into() };
        let asked = request(&key, START, 3, &stream(102));
        assert_eq!(asked.len(), WRAPPER + 60);
        let inside = unwrap(&asked);
        assert_eq!(inside[..16], *b"\x56\x56\x50\x99\0\0\0\x01\0\0\0\x03\0\0\x11\xFF");
        assert_eq!(&inside[16..48], b"6d581ade859a64b9f3b8f0b65a9f9aaf");
        assert_eq!(inside[48..], [0, 0, 0, 8, 0, 0, 0, 0, 102, 0, 0, 0]);
    }

    #[test]
    fn reads_answers() {
        let key = Key { host: "0123456789abcdef".into(), licence: "1".into() };
        // Requests and answers look the same.
        let whole = request(&key, WEB_ANSWER, 7, b"{}");
        let expected = Answer { command: WEB_ANSWER, count: 7, body: b"{}".to_vec() };
        assert_eq!(answer(&whole), Some(expected));
        for cut in 0..whole.len() {
            assert_eq!(answer(&whole[..cut]), None, "{cut}");
        }
        assert_eq!(answer(&wrap(WRAPPED, 0, &frame(KEYFRAME, true, true, UNIT))), None);
    }

    #[test]
    fn tells_codecs_apart() {
        assert_eq!(codec(b"\0\0\0\x01\x40\x01"), Some(Codec::H265));
        assert_eq!(codec(b"\0\0\x01\x67\x64"), Some(Codec::H264));
        assert_eq!(codec(b"\0\0\x01\x41\x9A"), None);
    }
}
