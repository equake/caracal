//! STUN messages: for ICE, which finds a direct way to the camera, and for TURN, which goes
//! by a server of the maker if there is none. RFC 5389 and 5766.

use std::net::{Ipv4Addr, SocketAddrV4};

use crate::crypto::{hmac, random};

const COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];

pub const BINDING: u16 = 0x0001;
pub const BOUND: u16 = 0x0101;
pub const ALLOCATE: u16 = 0x0003;
pub const REFRESH: u16 = 0x0004;
pub const CHANNEL: u16 = 0x0009;
pub const DATA: u16 = 0x0017;
/// Set in the answers that are fine, and, together with the next, in those that are not.
pub const FINE: u16 = 0x0100;
pub const REFUSED: u16 = 0x0110;

pub const USERNAME: u16 = 0x0006;
const INTEGRITY: u16 = 0x0008;
pub const ERROR: u16 = 0x0009;
pub const NUMBER: u16 = 0x000C;
pub const LIFETIME: u16 = 0x000D;
pub const PEER: u16 = 0x0012;
pub const PAYLOAD: u16 = 0x0013;
pub const REALM: u16 = 0x0014;
pub const NONCE: u16 = 0x0015;
pub const RELAYED: u16 = 0x0016;
pub const TRANSPORT: u16 = 0x0019;
pub const MAPPED: u16 = 0x0020;
const PRIORITY: u16 = 0x0024;
const USE: u16 = 0x0025;
const CONTROLLING: u16 = 0x802A;

pub type Id = [u8; 12];

pub struct Message {
    data: Vec<u8>,
}

impl Message {
    pub fn new(kind: u16, id: Id) -> Self {
        let mut data = kind.to_be_bytes().to_vec();
        data.extend([0, 0]);
        data.extend(COOKIE);
        data.extend(id);
        Self { data }
    }

    pub fn with(mut self, kind: u16, value: &[u8]) -> Self {
        self.data.extend(kind.to_be_bytes());
        self.data.extend((value.len() as u16).to_be_bytes());
        self.data.extend_from_slice(value);
        self.data.resize(self.data.len().next_multiple_of(4), 0);
        self.measure(0);
        self
    }

    fn measure(&mut self, more: usize) {
        let length = (self.data.len() - 20 + more) as u16;
        self.data[2..4].copy_from_slice(&length.to_be_bytes());
    }

    pub fn signed(mut self, key: &[u8]) -> Self {
        // The length counts the signature.
        self.measure(24);
        let signature = hmac(&self.data, key);
        self.with(INTEGRITY, &signature)
    }

    pub fn bytes(self) -> Vec<u8> {
        self.data
    }
}

/// A question to a way to the camera: does it go through?
pub fn check(ours: &str, theirs: &str, password: &str) -> Vec<u8> {
    Message::new(BINDING, random())
        .with(USERNAME, format!("{theirs}:{ours}").as_bytes())
        .with(PRIORITY, &1_862_270_975u32.to_be_bytes())
        .with(CONTROLLING, &random::<8>())
        .with(USE, &[])
        .signed(password.as_bytes())
        .bytes()
}

pub fn address(at: SocketAddrV4) -> [u8; 8] {
    let mut out = [0, 1, 0, 0, 0, 0, 0, 0];
    out[2..4].copy_from_slice(&at.port().to_be_bytes());
    out[4..].copy_from_slice(&at.ip().octets());
    mask(&mut out);
    out
}

fn mask(address: &mut [u8; 8]) {
    for i in 0..2 {
        address[2 + i] ^= COOKIE[i];
    }
    for i in 0..4 {
        address[4 + i] ^= COOKIE[i];
    }
}

pub struct Parsed<'a> {
    pub kind: u16,
    pub id: Id,
    attributes: &'a [u8],
}

impl<'a> Parsed<'a> {
    pub fn get(&self, wanted: u16) -> Option<&'a [u8]> {
        let mut rest = self.attributes;
        while rest.len() >= 4 {
            let kind = u16::from_be_bytes([rest[0], rest[1]]);
            let length = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
            let value = rest.get(4..4 + length)?;
            if kind == wanted {
                return Some(value);
            }
            rest = rest.get(4 + length.next_multiple_of(4)..)?;
        }
        None
    }

    pub fn address(&self, wanted: u16) -> Option<SocketAddrV4> {
        let mut raw: [u8; 8] = self.get(wanted)?.get(..8)?.try_into().ok()?;
        if raw[1] != 1 {
            return None;
        }
        mask(&mut raw);
        let ip = Ipv4Addr::new(raw[4], raw[5], raw[6], raw[7]);
        Some(SocketAddrV4::new(ip, u16::from_be_bytes([raw[2], raw[3]])))
    }

    pub fn error(&self) -> Option<u16> {
        let raw = self.get(ERROR)?;
        Some(u16::from(raw.get(2)? & 7) * 100 + u16::from(*raw.get(3)?))
    }
}

pub fn parse(data: &[u8]) -> Option<Parsed<'_>> {
    if data.len() < 20 || data[0] & 0xC0 != 0 || data[4..8] != COOKIE {
        return None;
    }
    let length = usize::from(u16::from_be_bytes([data[2], data[3]]));
    Some(Parsed {
        kind: u16::from_be_bytes([data[0], data[1]]),
        id: data[8..20].try_into().ok()?,
        attributes: data.get(20..20 + length)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The request of RFC 5769, 2.1, up to its signature.
    #[test]
    fn signs_as_in_the_specification() {
        let id = *b"\xb7\xe7\xa7\x01\xbc\x34\xd6\x86\xfa\x87\xdf\xae";
        let mut message = Message::new(BINDING, id)
            .with(0x8022, b"STUN test client")
            .with(PRIORITY, &0x6e00_01ffu32.to_be_bytes())
            .with(0x8029, b"\x93\x2f\xf9\xb1\x51\x26\x3b\x36")
            .with(USERNAME, b"evtj:h6vY");
        // There, the padding is made of spaces.
        let end = message.data.len();
        message.data[end - 3..].fill(b' ');
        let signed = message.signed(b"VOkJxbRl1RmTxUk/WvJxBt").bytes();
        let signature =
            b"\x9a\xea\xa7\x0c\xbf\xd8\xcb\x56\x78\x1e\xf2\xb5\xb2\xd3\xf2\x49\xc1\xb5\x71\xa2";
        assert_eq!(&signed[signed.len() - 20..], signature);
    }

    #[test]
    fn reads_what_it_writes() {
        let at: SocketAddrV4 = "192.0.2.1:32853".parse().unwrap();
        // As in RFC 5769, 2.2.
        assert_eq!(address(at), *b"\x00\x01\xa1\x47\xe1\x12\xa6\x43");
        let data = Message::new(DATA, [7; 12])
            .with(PAYLOAD, b"abcde")
            .with(PEER, &address(at))
            .with(ERROR, &[0, 0, 4, 38])
            .bytes();
        let parsed = parse(&data).unwrap();
        assert_eq!((parsed.kind, parsed.id), (DATA, [7; 12]));
        assert_eq!(parsed.get(PAYLOAD), Some(&b"abcde"[..]));
        assert_eq!((parsed.address(PEER), parsed.error()), (Some(at), Some(438)));
        for cut in 0..data.len() {
            assert!(parse(&data[..cut]).is_none());
        }
    }
}
