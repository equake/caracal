//! PTCP, "phony TCP": a reliable, ordered stream over UDP, as Dahua devices speak it
//! through their cloud. Every datagram carries a 24-byte head and a body.
//!
//! ```text
//! "PTCP" | seq u32 | ack u32 | pid u32 | lmid u32 | rmid u32 | body…      (big endian)
//! ```
//!
//! - `seq` is where the body starts in what the sender has sent; the 4 bytes of the
//!   Sync count.
//! - `ack` is what the sender expects next from the other end.
//! - `pid` is `0x0002FFFF` on a Sync, and otherwise tells how much room is left.
//! - `lmid` is the sender's own, changing with each datagram; `rmid` echoes the last
//!   one received.
//!
//! An empty body is only an acknowledgement, and takes no place in the stream.

/// The head of every datagram.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Head {
    pub seq: u32,
    pub ack: u32,
    pub pid: u32,
    pub lmid: u32,
    pub rmid: u32,
}

pub(crate) const HEADER: usize = 24;
const MAGIC: &[u8; 4] = b"PTCP";
pub(crate) const SYNC_BODY: [u8; 4] = [0x00, 0x03, 0x01, 0x00];
pub(crate) const PID_SYNC: u32 = 0x0002_FFFF;
/// What we tell the device of our room, which is not limited.
pub(crate) const ROOM: u32 = 0xFFFF;

pub(crate) fn encode(head: &Head, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + body.len());
    out.extend_from_slice(MAGIC);
    for word in [head.seq, head.ack, head.pid, head.lmid, head.rmid] {
        out.extend_from_slice(&word.to_be_bytes());
    }
    out.extend_from_slice(body);
    out
}

pub(crate) fn decode(datagram: &[u8]) -> Option<(Head, &[u8])> {
    if datagram.len() < HEADER || &datagram[0..4] != MAGIC {
        return None;
    }
    let word = |at: usize| Some(u32::from_be_bytes(datagram.get(at..at + 4)?.try_into().ok()?));
    let head =
        Head { seq: word(4)?, ack: word(8)?, pid: word(12)?, lmid: word(16)?, rmid: word(20)? };
    Some((head, &datagram[HEADER..]))
}

/// What a body says.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Body<'a> {
    /// Only an acknowledgement.
    Empty,
    /// Both ends agree to start, at the beginning of the stream.
    Sync,
    /// Of one connection: what was written to it, or read from it.
    Data { realm: u32, bytes: &'a [u8] },
    /// To open a connection to a port of the device.
    Bind { realm: u32, port: u16 },
    /// `CONN` or `DISC`, of one connection.
    State { realm: u32, connected: bool },
    /// Asking whether the other end is still there.
    Heartbeat,
    /// A command of the direct mode, which is not used here.
    Other,
}

fn be(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

pub(crate) fn parse(body: &[u8]) -> Body<'_> {
    match body.first() {
        None => Body::Empty,
        Some(0x00) if body == SYNC_BODY => Body::Sync,
        Some(0x10) => {
            let Some(len) = be(body, 0).map(|w| w & 0xFFFF) else { return Body::Other };
            match (be(body, 4), body.get(12..)) {
                (Some(realm), Some(bytes)) if bytes.len() as u32 == len => {
                    Body::Data { realm, bytes }
                }
                _ => Body::Other,
            }
        }
        Some(0x11) => match (be(body, 4), be(body, 12)) {
            (Some(realm), Some(port)) => Body::Bind { realm, port: port as u16 },
            _ => Body::Other,
        },
        Some(0x12) => match (be(body, 4), body.get(12..)) {
            (Some(realm), Some(b"CONN")) => Body::State { realm, connected: true },
            (Some(realm), Some(b"DISC")) => Body::State { realm, connected: false },
            _ => Body::Other,
        },
        Some(0x13) => Body::Heartbeat,
        _ => Body::Other,
    }
}

pub(crate) fn data(realm: u32, bytes: &[u8]) -> Vec<u8> {
    debug_assert!(bytes.len() <= 0xFFFF);
    let mut out = Vec::with_capacity(12 + bytes.len());
    out.extend_from_slice(&(0x1000_0000u32 | bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(&realm.to_be_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(bytes);
    out
}

pub(crate) fn bind(realm: u32, port: u16) -> Vec<u8> {
    let mut out = vec![0x11, 0, 0, 0];
    out.extend_from_slice(&realm.to_be_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&u32::from(port).to_be_bytes());
    out.extend_from_slice(&[127, 0, 0, 1]);
    out
}

pub(crate) fn state(realm: u32, connected: bool) -> Vec<u8> {
    let mut out = vec![0x12, 0, 0, 0];
    out.extend_from_slice(&realm.to_be_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(if connected { b"CONN" } else { b"DISC" });
    out
}

pub(crate) fn heartbeat() -> Vec<u8> {
    vec![0x13, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
}

/// Whether `a` comes before `b` in the stream, when the count may have wrapped around.
pub(crate) fn before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_writes_the_head() {
        let head = Head { seq: 1, ack: 2, pid: 3, lmid: 4, rmid: 5 };
        let wire = encode(&head, b"xyz");
        assert_eq!(decode(&wire), Some((head, b"xyz".as_slice())));
        assert!(decode(&wire[..HEADER - 1]).is_none());
        let mut other = wire.clone();
        other[0] = b'X';
        assert!(decode(&other).is_none());
    }

    #[test]
    fn reads_and_writes_bodies() {
        // As the devices send them.
        assert_eq!(
            bind(0x0102_0304, 554),
            vec![0x11, 0, 0, 0, 1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 2, 0x2a, 127, 0, 0, 1]
        );
        assert_eq!(parse(&bind(0x0102_0304, 554)), Body::Bind { realm: 0x0102_0304, port: 554 });
        assert_eq!(parse(&state(9, true)), Body::State { realm: 9, connected: true });
        assert_eq!(parse(&state(9, false)), Body::State { realm: 9, connected: false });
        assert_eq!(
            parse(&data(0xdead_beef, b"hello")),
            Body::Data { realm: 0xdead_beef, bytes: b"hello" }
        );
        assert_eq!(data(1, b"hi").len(), 12 + 2);
        assert_eq!(parse(&heartbeat()), Body::Heartbeat);
        assert_eq!(parse(&SYNC_BODY), Body::Sync);
        assert_eq!(parse(&[]), Body::Empty);
        // Damaged: not the length it says, or cut short.
        let mut short = data(7, b"hello");
        short.pop();
        assert_eq!(parse(&short), Body::Other);
        assert_eq!(parse(&[0x11, 0, 0]), Body::Other);
        assert_eq!(parse(&[0x17, 0, 0, 0, 0]), Body::Other);
    }

    #[test]
    fn compares_where_the_count_wraps() {
        assert!(before(0xFFFF_FFF0, 0x10));
        assert!(!before(0x10, 0xFFFF_FFF0));
        assert!(!before(5, 5));
    }
}
