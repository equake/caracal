//! One session with the device over UDP: what is written is sent again until the other
//! end confirms it, and what arrives out of order is kept until its turn comes. Many
//! connections travel on it, each known by a number of its own.
//!
//! All of them share one stream, so holding the device back holds every one. That is done
//! only when a connection is alone in its session, as a recording is, which is read at the
//! pace it is shown. Where there are others, the one read too slowly is ended.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UdpSocket;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior, interval};

use crate::find::Met;
use crate::ptcp::{self, Body, Head, before};
use crate::signal::fresh;
use crate::{Error, Result};

/// Asking whether the other end is still there, and giving up without an answer.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
const GONE_AFTER: Duration = Duration::from_secs(30);
/// Before what was sent is sent again, growing each time to at most eight times.
const AGAIN_AFTER: Duration = Duration::from_millis(1500);
const MOST_TRIES: u32 = 10;
/// Of each piece of what is sent, so that it fits in one datagram.
const PIECE: usize = 1200;
/// Sent and not yet confirmed, at most.
const WINDOW: usize = 64 * 1024;
/// Received ahead of its turn, at most, past which it is left to come again.
const AHEAD: usize = 8 * 1024 * 1024;
/// Bytes waiting for the reader of a connection, at most: as many as can come at once
/// when what was missing arrives.
#[cfg(not(test))]
const ROOM: usize = AHEAD;
#[cfg(test)]
pub(crate) const ROOM: usize = 256 * 1024;
/// Past that, for what was on its way when the device was told there is no more room.
const SLACK: usize = 64 * 1024;
/// For the device to say a connection is open.
const OPENED_IN: Duration = Duration::from_secs(10);
/// For the device to confirm the last that was sent, once nobody uses the session.
const CLOSED_IN: Duration = Duration::from_secs(3);

/// What waits for the reader of a connection.
struct Waiting {
    bytes: AtomicUsize,
    /// The device ended the connection, rather than the session losing it.
    ended: AtomicBool,
    /// Tells the session that there is room again.
    read: Arc<Notify>,
}

/// A connection to one port of the device. Dropping it closes it.
pub struct Stream {
    /// What the device sent. It ends when the device or the session ends the connection.
    from_device: mpsc::UnboundedReceiver<Vec<u8>>,
    waiting: Arc<Waiting>,
    /// What is written goes here, with the number of the connection.
    written: mpsc::UnboundedSender<(u32, Vec<u8>)>,
    realm: u32,
    ahead: VecDeque<u8>,
    /// Which lasts as long as its connections.
    _session: Arc<Session>,
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.ahead.is_empty() {
            let n = buf.remaining().min(self.ahead.len());
            buf.put_slice(&self.ahead.iter().take(n).copied().collect::<Vec<u8>>());
            self.ahead.drain(..n);
            return Poll::Ready(Ok(()));
        }
        match self.from_device.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => {
                let before = self.waiting.bytes.fetch_sub(bytes.len(), Ordering::AcqRel);
                if before > ROOM / 2 && before - bytes.len() <= ROOM / 2 {
                    self.waiting.read.notify_one();
                }
                let n = buf.remaining().min(bytes.len());
                buf.put_slice(&bytes[..n]);
                self.ahead.extend(&bytes[n..]);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(None) if self.waiting.ended.load(Ordering::Acquire) => Poll::Ready(Ok(())),
            // Not the end of what the device had to say.
            Poll::Ready(None) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "the connection through the cloud was lost",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let n = buf.len().min(usize::from(u16::MAX));
        match self.written.send((self.realm, buf[..n].to_vec())) {
            Ok(()) => Poll::Ready(Ok(n)),
            Err(_) => {
                Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "the connection ended")))
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl Drop for Stream {
    /// Tells the session, which tells the device.
    fn drop(&mut self) {
        self.written.send((self.realm, Vec::new())).ok();
    }
}

/// What is written to a connection: its number and the bytes, none when the reader of
/// it was dropped, which ends the connection.
type Written = (u32, Vec<u8>);

/// What the application asks of the session.
enum Order {
    /// A connection to a port of the device.
    Open { realm: u32, port: u16, connection: Connection },
}

struct Connection {
    to_app: mpsc::UnboundedSender<Vec<u8>>,
    waiting: Arc<Waiting>,
    /// Told once the device says `CONN`.
    opened: Option<oneshot::Sender<()>>,
}

/// One session with the device. Dropping it ends it.
pub struct Session {
    orders: mpsc::Sender<Order>,
    /// What the applications write to their connections.
    written: mpsc::UnboundedSender<Written>,
    read: Arc<Notify>,
}

impl Session {
    /// Takes over the socket of the handshake.
    pub fn start(met: Met) -> Self {
        let (orders, from_app) = mpsc::channel::<Order>(64);
        let (written, from_writers) = mpsc::unbounded_channel();
        let read = Arc::new(Notify::new());
        let was_read = read.clone();
        tokio::spawn(async move {
            if let Err(e) = run(met, from_app, from_writers, was_read).await {
                log::debug!("cloud: {e}");
            }
        });
        Self { orders, written, read }
    }

    /// A connection to one port of the device, once the device says it is connected.
    pub async fn open(self: &Arc<Self>, port: u16) -> Result<Stream> {
        // Not 0, which the device may take for no connection.
        let realm = u32::from_be_bytes(fresh::bytes(4).try_into().unwrap()).max(1);
        let (to_app, from_device) = mpsc::unbounded_channel::<Vec<u8>>();
        let (opened, is_open) = oneshot::channel();
        let waiting = Arc::new(Waiting {
            bytes: AtomicUsize::new(0),
            ended: AtomicBool::new(false),
            read: self.read.clone(),
        });
        let connection = Connection { to_app, waiting: waiting.clone(), opened: Some(opened) };
        self.orders.send(Order::Open { realm, port, connection }).await.map_err(|_| Error::Lost)?;
        let stream = Stream {
            from_device,
            waiting,
            written: self.written.clone(),
            realm,
            ahead: VecDeque::new(),
            _session: self.clone(),
        };
        match tokio::time::timeout(OPENED_IN, is_open).await {
            Ok(Ok(())) => Ok(stream),
            _ if self.orders.is_closed() => Err(Error::Lost),
            // The device refused, or never said the connection is open.
            _ => Err(Error::NoWayThrough),
        }
    }
}

struct Sent {
    seq: u32,
    body: Vec<u8>,
    /// When it was sent, the last time: not yet, when `None`.
    at: Option<Instant>,
    tries: u32,
}

/// The session, while it lasts.
struct Live {
    socket: Arc<UdpSocket>,
    agent: SocketAddr,
    /// The next byte to be sent.
    next: u32,
    /// The first byte not yet confirmed by the device.
    unconfirmed: u32,
    /// Sent, in order, each until the device confirms it.
    sent: VecDeque<Sent>,
    /// The next byte expected from the device.
    expecting: u32,
    /// Received before its turn, by first byte.
    ahead: BTreeMap<u32, Vec<u8>>,
    ahead_bytes: usize,
    /// What comes next has to wait for the only connection to be read.
    held: bool,
    /// Ours in each datagram, and the device's last.
    mid: u32,
    their_mid: u32,
    /// How long to wait before sending again what was not confirmed.
    again_after: Duration,
    /// The same confirmation received in a row: a piece was lost.
    same_answer: u32,
    connections: HashMap<u32, Connection>,
    heard: Instant,
}

impl Live {
    async fn send(&mut self, seq: u32, body: &[u8]) -> Result<()> {
        self.mid = self.mid.wrapping_add(1);
        let head = Head {
            seq,
            ack: self.expecting,
            pid: self.room(),
            lmid: self.mid,
            rmid: self.their_mid,
        };
        self.socket.send_to(&ptcp::encode(&head, body), self.agent).await.map_err(Error::Io)?;
        Ok(())
    }

    /// What the device is told it can still send.
    fn room(&self) -> u32 {
        match self.only() {
            Some(connection) => {
                let left = ROOM.saturating_sub(connection.waiting.bytes.load(Ordering::Acquire));
                ptcp::ROOM.min(left as u32)
            }
            None => ptcp::ROOM,
        }
    }

    fn only(&self) -> Option<&Connection> {
        self.connections.values().next().filter(|_| self.connections.len() == 1)
    }

    /// Puts what to send after what was sent, in its place in the stream.
    fn queue(&mut self, body: Vec<u8>) {
        let seq = self.next;
        self.next = self.next.wrapping_add(body.len() as u32);
        self.sent.push_back(Sent { seq, body, at: None, tries: 0 });
    }

    /// Sent and not yet confirmed.
    fn in_flight(&self) -> usize {
        self.sent.iter().filter(|piece| piece.at.is_some()).map(|piece| piece.body.len()).sum()
    }

    /// Sends what is waiting and fits in the window.
    async fn send_waiting(&mut self) -> Result<()> {
        let mut in_flight = self.in_flight();
        let now = Instant::now();
        let ready: Vec<(u32, Vec<u8>)> = self
            .sent
            .iter_mut()
            .filter(|piece| piece.at.is_none())
            .take_while(|piece| {
                in_flight += piece.body.len();
                in_flight <= WINDOW
            })
            .map(|piece| {
                piece.at = Some(now);
                piece.tries = 1;
                (piece.seq, piece.body.clone())
            })
            .collect();
        for (seq, body) in ready {
            self.send(seq, &body).await?;
        }
        Ok(())
    }

    /// Sends the oldest unconfirmed piece again.
    async fn send_again(&mut self) -> Result<()> {
        let Some(piece) = self.sent.front_mut() else { return Ok(()) };
        if piece.at.is_none() {
            return Ok(());
        }
        piece.tries += 1;
        piece.at = Some(Instant::now());
        let (seq, body, tries) = (piece.seq, piece.body.clone(), piece.tries);
        if tries > MOST_TRIES {
            return Err(Error::Lost);
        }
        self.send(seq, &body).await
    }

    /// Of one datagram of the device: whether it is to be acknowledged.
    async fn take(&mut self, head: Head, body: &[u8]) -> Result<bool> {
        self.heard = Instant::now();
        self.their_mid = head.lmid;
        self.confirmed(head.ack);
        if body.is_empty() {
            return Ok(false);
        }
        // Ahead of its turn: kept, unless too much is already waiting for it.
        let next = head.seq == self.expecting;
        let kept = before(self.expecting, head.seq) && self.ahead_bytes + body.len() <= AHEAD;
        if (next || kept) && !self.ahead.contains_key(&head.seq) {
            self.ahead_bytes += body.len();
            self.ahead.insert(head.seq, body.to_vec());
        }
        self.pass_on();
        Ok(true)
    }

    /// Gives to the connections what came in its turn, while there is room for it.
    fn pass_on(&mut self) {
        self.held = false;
        while let Some(body) = self.ahead.remove(&self.expecting) {
            if !self.deliver(&body) {
                self.ahead.insert(self.expecting, body);
                self.held = true;
                return;
            }
            self.ahead_bytes -= body.len();
            self.expecting = self.expecting.wrapping_add(body.len() as u32);
        }
    }

    /// What was written to a connection, or that its reader was dropped.
    fn write(&mut self, (realm, bytes): Written) {
        if bytes.is_empty() {
            if self.connections.remove(&realm).is_some() {
                self.queue(ptcp::state(realm, false));
            }
        } else if self.connections.contains_key(&realm) {
            // Also before the device says `CONN`: the connection is asked for already,
            // and what is written to it is sent after that.
            for piece in bytes.chunks(PIECE) {
                self.queue(ptcp::data(realm, piece));
            }
        }
    }

    fn confirmed(&mut self, ack: u32) {
        if before(self.unconfirmed, ack) && !before(self.next, ack) {
            self.unconfirmed = ack;
            while let Some(piece) = self.sent.front() {
                let end = piece.seq.wrapping_add(piece.body.len() as u32);
                if piece.at.is_some() && !before(ack, end) {
                    self.sent.pop_front();
                } else {
                    break;
                }
            }
            self.again_after = AGAIN_AFTER;
            self.same_answer = 0;
        } else if ack == self.unconfirmed && self.sent.front().is_some_and(|p| p.at.is_some()) {
            self.same_answer += 1;
            if self.same_answer == 3 {
                // Three times the same: the oldest piece is sent again at once.
                self.same_answer = 0;
                if let Some(piece) = self.sent.front_mut() {
                    piece.at = Some(Instant::now() - AGAIN_AFTER);
                }
            }
        }
    }

    /// Whether it was taken: not while the only connection has no room.
    fn deliver(&mut self, body: &[u8]) -> bool {
        match ptcp::parse(body) {
            Body::Data { realm, bytes } => {
                if let Some(connection) = self.connections.get(&realm) {
                    if connection.waiting.bytes.load(Ordering::Acquire) >= ROOM + SLACK {
                        if self.connections.len() == 1 {
                            return false;
                        }
                        // A reader that is too slow loses its connection, not the others.
                        log::debug!("cloud: a connection is read too slowly, and was ended");
                        self.connections.remove(&realm);
                        self.queue(ptcp::state(realm, false));
                        return true;
                    }
                    connection.waiting.bytes.fetch_add(bytes.len(), Ordering::AcqRel);
                    // Of one that was dropped, the session is about to be told.
                    connection.to_app.send(bytes.to_vec()).ok();
                }
            }
            Body::State { realm, connected } => {
                if connected {
                    if let Some(opened) =
                        self.connections.get_mut(&realm).and_then(|c| c.opened.take())
                    {
                        let _ = opened.send(());
                    }
                } else if let Some(connection) = self.connections.remove(&realm) {
                    connection.waiting.ended.store(true, Ordering::Release);
                    // The device ended it: told so, for its records.
                    self.queue(ptcp::state(realm, false));
                }
            }
            Body::Heartbeat | Body::Sync | Body::Bind { .. } | Body::Other | Body::Empty => {}
        }
        true
    }
}

async fn run(
    met: Met,
    mut from_app: mpsc::Receiver<Order>,
    mut from_writers: mpsc::UnboundedReceiver<Written>,
    read: Arc<Notify>,
) -> Result<()> {
    let Met { socket, agent, their_mid } = met;
    // Both Syncs are behind: the stream starts after them.
    let mut live = Live {
        socket,
        agent,
        next: 4,
        unconfirmed: 4,
        sent: VecDeque::new(),
        expecting: 4,
        ahead: BTreeMap::new(),
        ahead_bytes: 0,
        held: false,
        mid: 1,
        their_mid,
        again_after: AGAIN_AFTER,
        same_answer: 0,
        connections: HashMap::new(),
        heard: Instant::now(),
    };
    let mut heartbeat = interval(HEARTBEAT_EVERY);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    heartbeat.tick().await;
    let mut buf = vec![0u8; 65_536];
    // Once nobody uses the session, until when the device has to confirm its end.
    let mut closing: Option<Instant> = None;
    loop {
        if closing.is_some_and(|by| live.sent.is_empty() || Instant::now() >= by) {
            return Ok(());
        }
        let wake = closing.map_or_else(|| when(&live), |by| by.min(when(&live)));
        tokio::select! {
            got = live.socket.recv_from(&mut buf) => {
                let Ok((len, from)) = got else { continue };
                if from != agent {
                    continue;
                }
                let Some((head, body)) = ptcp::decode(&buf[..len]) else { continue };
                if live.take(head, body).await? {
                    // What came is confirmed: the next byte expected, and nothing more.
                    live.send(live.next, &[]).await?;
                }
                live.send_waiting().await?;
            }
            order = from_app.recv(), if closing.is_none() => {
                match order {
                    Some(Order::Open { realm, port, connection }) => {
                        live.queue(ptcp::bind(realm, port));
                        live.connections.insert(realm, connection);
                    }
                    // The last holder of the session let go of it: the device is told, as
                    // it only plays so many at once.
                    None => {
                        while let Ok(written) = from_writers.try_recv() {
                            live.write(written);
                        }
                        closing = Some(Instant::now() + CLOSED_IN);
                    }
                }
                live.send_waiting().await?;
            }
            // There is room again: the device is told, even if nothing was held.
            _ = read.notified() => {
                live.pass_on();
                live.send(live.next, &[]).await?;
                live.send_waiting().await?;
            }
            // What was written to a connection.
            Some(written) = from_writers.recv() => {
                live.write(written);
                live.send_waiting().await?;
            }
            _ = heartbeat.tick(), if closing.is_none() => {
                live.queue(ptcp::heartbeat());
                live.send_waiting().await?;
            }
            _ = tokio::time::sleep_until(wake) => {
                if live.heard.elapsed() >= GONE_AFTER {
                    return Err(Error::Lost);
                }
                if overdue(&live) {
                    live.again_after = (live.again_after * 2).min(Duration::from_secs(8));
                    live.send_again().await?;
                }
            }
        }
        // The only connection may have ended, or be the only one no more.
        if live.held {
            let before = live.expecting;
            live.pass_on();
            if live.expecting != before {
                live.send(live.next, &[]).await?;
                live.send_waiting().await?;
            }
        }
    }
}

/// When the session must act: when it gives up on the device, or when the oldest piece
/// is to be sent again.
fn when(live: &Live) -> Instant {
    let give_up = live.heard + GONE_AFTER;
    live.sent
        .front()
        .and_then(|piece| piece.at)
        .map(|at| give_up.min(at + live.again_after))
        .unwrap_or(give_up)
}

fn overdue(live: &Live) -> bool {
    live.sent.front().and_then(|piece| piece.at).is_some_and(|at| at.elapsed() >= live.again_after)
}
