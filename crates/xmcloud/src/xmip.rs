//! A stream over UDP: what is written is cut into numbered slices, each sent again until
//! the other end tells it came, and put back in order on arrival.

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::net::UdpSocket;
use tokio::time::Instant;

use crate::find::{HELLO_REQ, HELLO_RSP, Peer, Way, hello, u32_at};

const DATA: u32 = 0x07D3_2012;
const CLOSE: u32 = 0x07D4_2012;
const CLOSE_EX: u32 = 0x07D6_2014;
const MAGIC: &[u8; 4] = b"XMIP";
const HEADER: usize = 24;
/// Of each slice, so that it fits in one packet on any network.
pub(crate) const SLICE: usize = 1388;
const ACK: u8 = 0x01;
const SLICE_DATA: u8 = 0x02;
const FIRST: u8 = 0x04;
const LAST: u8 = 0x08;

const RESEND_AFTER: Duration = Duration::from_millis(300);
const MAX_TRIES: u32 = 12;
/// Slices sent and not yet acknowledged, at most.
const WINDOW: usize = 512;
/// Received and not yet read, past which the device is left to send again.
const INBOX: usize = 4 << 20;
/// With nothing from the device, it is taken as gone.
const QUIET: Duration = Duration::from_secs(40);
/// Between the reader and the stream.
const PIPE: usize = 256 << 10;

/// A connection to the device. Dropping it ends it.
#[derive(Debug)]
pub struct Stream {
    io: DuplexStream,
    way: Way,
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
}

impl Drop for Stream {
    /// Also when the program ends, which stops the task first: a device that is not told
    /// keeps the connection for a while, and then may not take new ones.
    fn drop(&mut self) {
        for close in closing() {
            let _ = self.socket.try_send_to(&close, self.peer);
        }
    }
}

impl Stream {
    pub(crate) fn start(peer: Peer) -> Self {
        let (mine, theirs) = tokio::io::duplex(PIPE);
        let (way, addr) = (peer.way, peer.addr);
        let socket = Arc::new(peer.socket);
        let task = socket.clone();
        tokio::spawn(async move {
            if let Err(e) = run(&task, addr, theirs).await {
                log::debug!("cloud: {e}");
            }
        });
        Self { io: mine, way, socket, peer: addr }
    }

    /// How the device was reached.
    pub fn way(&self) -> Way {
        self.way
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

struct Sent {
    wire: Vec<u8>,
    at: Instant,
    tries: u32,
}

/// Of a slice: the sequence number, how many it acknowledges, its flags and what it
/// carries.
#[derive(Debug, PartialEq)]
pub(crate) struct Slice<'a> {
    pub seq: u32,
    pub count: u8,
    pub flags: u8,
    pub data: &'a [u8],
}

/// Tells the device the connection ends.
fn closing() -> Vec<Vec<u8>> {
    let close = |cmd: u32| {
        let mut wire = cmd.to_le_bytes().to_vec();
        wire.extend([0; 8]);
        wire
    };
    vec![close(CLOSE), close(CLOSE_EX)]
}

pub(crate) fn encode(seq: u32, count: u8, flags: u8, data: &[u8]) -> Vec<u8> {
    let mut wire = Vec::with_capacity(HEADER + data.len());
    wire.extend(DATA.to_le_bytes());
    wire.extend(0u16.to_le_bytes());
    wire.extend(((12 + data.len()) as u16).to_le_bytes());
    wire.extend(0u32.to_le_bytes());
    wire.extend(MAGIC);
    wire.extend(seq.to_le_bytes());
    wire.push(count);
    wire.push(flags);
    wire.extend(0u16.to_le_bytes());
    wire.extend(data);
    wire
}

pub(crate) fn decode(d: &[u8]) -> Option<Slice<'_>> {
    if d.len() < HEADER || u32_at(d, 0)? != DATA || &d[12..16] != MAGIC {
        return None;
    }
    let inner = usize::from(u16::from_le_bytes([d[6], d[7]]));
    let data = d.get(HEADER..HEADER + inner.checked_sub(12)?)?;
    Some(Slice { seq: u32_at(d, 16)?, count: d[20], flags: d[21], data })
}

/// Cuts what is written into slices from `seq` on.
pub(crate) fn slices(seq: &mut u32, data: &[u8]) -> Vec<(u32, Vec<u8>)> {
    let chunks: Vec<&[u8]> =
        if data.is_empty() { vec![&[][..]] } else { data.chunks(SLICE).collect() };
    let last = chunks.len() - 1;
    chunks
        .into_iter()
        .enumerate()
        .map(|(i, chunk)| {
            let mut flags = SLICE_DATA;
            if i == 0 {
                flags |= FIRST;
            }
            if i == last {
                flags |= LAST;
            }
            let at = *seq;
            *seq = seq.wrapping_add(1);
            (at, encode(at, 1, flags, chunk))
        })
        .collect()
}

/// What came, in order.
#[derive(Default)]
pub(crate) struct Arriving {
    next: Option<u32>,
    ahead: BTreeMap<u32, Vec<u8>>,
}

impl Arriving {
    /// Whether it is new, and what can be read now.
    pub(crate) fn take(&mut self, seq: u32, data: &[u8], out: &mut VecDeque<u8>) -> bool {
        // From 0, as devices do; but from where they start, if that is far from it.
        if self.next.is_none() {
            log::debug!("cloud: the first slice from the device is {seq}");
        }
        let next = *self.next.get_or_insert(if seq < WINDOW as u32 { 0 } else { seq });
        let behind = seq.wrapping_sub(next) > u32::MAX / 2;
        if behind || self.ahead.contains_key(&seq) {
            return false;
        }
        if seq != next {
            // Not without bound: what is too far ahead comes again later.
            if self.ahead.len() < WINDOW * 2 {
                self.ahead.insert(seq, data.to_vec());
            }
            return true;
        }
        out.extend(data);
        let mut next = next.wrapping_add(1);
        while let Some(more) = self.ahead.remove(&next) {
            out.extend(more);
            next = next.wrapping_add(1);
        }
        self.next = Some(next);
        true
    }
}

async fn run(socket: &UdpSocket, peer: SocketAddr, pipe: DuplexStream) -> io::Result<()> {
    let (mut from_app, mut to_app) = tokio::io::split(pipe);
    let mut seq = 0u32;
    let mut sent: BTreeMap<u32, Sent> = BTreeMap::new();
    let mut arriving = Arriving::default();
    let mut inbox: VecDeque<u8> = VecDeque::new();
    let mut heard = Instant::now();
    let mut buf = vec![0u8; 65_536];
    let mut chunk = vec![0u8; SLICE * 8];
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    loop {
        tokio::select! {
            read = from_app.read(&mut chunk), if sent.len() < WINDOW => {
                let n = read?;
                if n == 0 {
                    // The stream was dropped, which told the device.
                    return Ok(());
                }
                for (at, wire) in slices(&mut seq, &chunk[..n]) {
                    socket.send_to(&wire, peer).await?;
                    sent.insert(at, Sent { wire, at: Instant::now(), tries: 1 });
                }
            }
            got = socket.recv_from(&mut buf), if inbox.len() < INBOX => {
                let Ok((len, from)) = got else { continue };
                if from != peer {
                    continue;
                }
                heard = Instant::now();
                let d = &buf[..len];
                if let Some(slice) = decode(d) {
                    if slice.flags & ACK != 0 {
                        for n in 0..u32::from(slice.count.max(1)) {
                            sent.remove(&slice.seq.wrapping_add(n));
                        }
                    } else {
                        // Each slice is acknowledged, even one that came again.
                        socket.send_to(&encode(slice.seq, 1, ACK, &[]), peer).await?;
                        arriving.take(slice.seq, slice.data, &mut inbox);
                    }
                } else if u32_at(d, 0) == Some(HELLO_REQ) {
                    // Hellos still on their way.
                    let session = u32_at(d, 4).unwrap_or(0);
                    let _ = socket.send_to(&hello(HELLO_RSP, session, "", 0, true), peer).await;
                }
            }
            wrote = to_app.write(inbox.as_slices().0), if !inbox.is_empty() => {
                let n = wrote?;
                inbox.drain(..n);
            }
            _ = tick.tick() => {
                let now = Instant::now();
                for slice in sent.values_mut() {
                    if now - slice.at >= RESEND_AFTER {
                        if slice.tries >= MAX_TRIES {
                            return Err(io::Error::new(io::ErrorKind::TimedOut, "no acknowledgement"));
                        }
                        socket.send_to(&slice.wire, peer).await?;
                        slice.at = now;
                        slice.tries += 1;
                    }
                }
                if now - heard > QUIET {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "the device went quiet"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_and_reads_slices() {
        let mut seq = 7;
        let data: Vec<u8> = (0..3000).map(|i| i as u8).collect();
        let cut = slices(&mut seq, &data);
        assert_eq!(seq, 10);
        let back: Vec<Slice> = cut.iter().map(|(_, w)| decode(w).unwrap()).collect();
        assert_eq!(back.iter().map(|s| s.seq).collect::<Vec<_>>(), [7, 8, 9]);
        assert_eq!(back[0].flags, SLICE_DATA | FIRST);
        assert_eq!(back[1].flags, SLICE_DATA);
        assert_eq!(back[2].flags, SLICE_DATA | LAST);
        assert_eq!(back.iter().flat_map(|s| s.data.to_vec()).collect::<Vec<_>>(), data);
        assert_eq!(cut[0].1.len(), HEADER + SLICE);
        // Short, or saying it carries more than it does.
        assert!(decode(&cut[2].1[..HEADER - 1]).is_none());
        let mut long = cut[2].1.clone();
        long[6] = 0xFF;
        assert!(decode(&long).is_none());
    }

    #[test]
    fn puts_slices_back_in_order() {
        let mut arriving = Arriving::default();
        let mut out = VecDeque::new();
        // From 0, even if the first is lost.
        let mut from_zero = Arriving::default();
        assert!(from_zero.take(1, b"b", &mut out) && out.is_empty());
        assert!(from_zero.take(0, b"a", &mut out));
        assert_eq!(out.drain(..).collect::<Vec<_>>(), b"ab");
        assert!(arriving.take(1000, b"a", &mut out));
        assert!(arriving.take(1002, b"c", &mut out));
        assert!(!arriving.take(1002, b"c", &mut out));
        assert_eq!(out.iter().copied().collect::<Vec<_>>(), b"a");
        assert!(arriving.take(1001, b"b", &mut out));
        assert!(!arriving.take(1000, b"a", &mut out));
        assert_eq!(out.iter().copied().collect::<Vec<_>>(), b"abc");
        assert!(arriving.take(1003, b"d", &mut out));
        assert_eq!(out.len(), 4);
    }

    #[test]
    fn damaged_slices_never_panic() {
        let mut x = 0x1234_5678u32;
        let mut random = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as usize
        };
        let mut arriving = Arriving::default();
        let mut out = VecDeque::new();
        for n in 0..20_000 {
            let mut wire = encode(n, 1, SLICE_DATA, &[7; 40]);
            // Of the header, the kind and the mark stay, or little would be read.
            let i = [4, 5, 6, 7, 16, 17, 18, 19, 20, 21][random() % 10];
            wire[i] = random() as u8;
            if random() % 4 == 0 {
                wire.truncate(random() % (wire.len() + 1));
            }
            if let Some(slice) = decode(&wire) {
                arriving.take(slice.seq, slice.data, &mut out);
                assert!(arriving.ahead.len() <= WINDOW * 2);
            }
            out.clear();
        }
    }
}
