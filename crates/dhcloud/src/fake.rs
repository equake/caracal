//! The maker's servers, the relay and a device, on this machine. The main server, the p2p
//! server and the relay are one socket here, as each answers by what it asks. Once the
//! client has a session, each `Bind` opens a connection to the local address given for
//! that port of the device, and what each side writes the other reads.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{Mutex, mpsc};

use crate::ptcp;
use crate::signal::{self, Request};

pub(crate) const SERIAL: &str = "9F0A1B2C3D4E5F60";

/// Sent by the device and not yet confirmed, at most.
const WINDOW: usize = 32 * 1024;

#[derive(Clone, Copy, Default)]
pub(crate) struct Manner {
    /// The cloud does not know the device.
    pub unknown: bool,
    /// The device asks for a cloud password.
    pub wants_password: bool,
    /// It never answers the Sync.
    pub no_sync: bool,
    /// Of every so many datagrams one is lost, each way.
    pub lose_every: u64,
    /// The device sends whatever the room it is told of.
    pub ignores_room: bool,
    /// How long the cloud takes to answer the first request.
    pub slow: Duration,
}

pub(crate) struct Cloud {
    pub server: String,
    /// The paths of the requests of the handshakes, in order.
    pub reached: Arc<Mutex<Vec<String>>>,
    /// How many connections to the device were asked for.
    pub binds: Arc<AtomicUsize>,
    /// And how many of them the client ended.
    pub ended: Arc<AtomicUsize>,
}

pub(crate) async fn start(ports: Vec<(u16, SocketAddr)>, manner: Manner) -> Cloud {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let reached = Arc::new(Mutex::new(Vec::new()));
    let binds = Arc::new(AtomicUsize::new(0));
    let server = socket.local_addr().unwrap();
    let ended = Arc::new(AtomicUsize::new(0));
    let counts = (binds.clone(), ended.clone());
    tokio::spawn(serve(socket.clone(), ports, manner, reached.clone(), counts));
    Cloud { server: server.to_string(), reached, binds, ended }
}

async fn serve(
    socket: Arc<UdpSocket>,
    ports: Vec<(u16, SocketAddr)>,
    manner: Manner,
    reached: Arc<Mutex<Vec<String>>>,
    (binds, ended): (Arc<AtomicUsize>, Arc<AtomicUsize>),
) {
    let server = socket.local_addr().unwrap();
    let ports = Arc::new(ports);
    let mut buf = [0u8; 8192];
    // By client: each session is with one.
    let mut devices: HashMap<SocketAddr, mpsc::UnboundedSender<Vec<u8>>> = HashMap::new();
    let mut count = 0u64;
    while let Ok((len, from)) = socket.recv_from(&mut buf).await {
        let got = buf[..len].to_vec();
        if got.starts_with(b"PTCP") {
            count += 1;
            if manner.lose_every > 0 && count.is_multiple_of(manner.lose_every) {
                continue;
            }
            if let Some(device) = devices.get(&from) {
                let _ = device.send(got);
            }
            continue;
        }
        let Some(Request { cseq, path, .. }) = signal::parse_request(&got) else { continue };
        reached.lock().await.push(path.clone());
        let answer = |status: u16, body: &str| signal::answer(cseq, status, body);
        let myself = server.to_string();
        let reply = match path.as_str() {
            "/probe/p2psrv" => {
                tokio::time::sleep(manner.slow).await;
                answer(200, "")
            }
            "/online/relay" => answer(200, &format!("<body><Address>{myself}</Address></body>")),
            p if p.starts_with("/online/p2psrv/") || p.starts_with("/probe/device/") => {
                if manner.unknown {
                    answer(404, "")
                } else {
                    answer(200, &format!("<body><US>{myself}</US></body>"))
                }
            }
            "/relay/agent" => {
                let token = format!("{:x}", crate::signal::fresh::bytes(4)[0]);
                let _ = socket
                    .send_to(
                        &answer(
                            200,
                            &format!("<body><Token>{token}</Token><Agent>{myself}</Agent></body>"),
                        ),
                        from,
                    )
                    .await;
                let (to_device, mut from_cloud) = mpsc::unbounded_channel::<Vec<u8>>();
                let counts = (binds.clone(), ended.clone());
                let mut device = Device::new(socket.clone(), from, ports.clone(), counts, manner);
                tokio::spawn(async move {
                    // Each datagram of the client, then what the device's ports have said.
                    let mut passing = tokio::time::interval(Duration::from_millis(20));
                    passing.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        tokio::select! {
                            got = from_cloud.recv() => {
                                let Some(got) = got else { break };
                                device.heard(&got).await;
                            }
                            _ = passing.tick() => device.pass_on().await,
                        }
                    }
                });
                devices.insert(from, to_device);
                continue;
            }
            p if p.starts_with("/relay/start/") => answer(200, ""),
            p if p.ends_with("/p2p-channel") => {
                if manner.wants_password {
                    answer(403, "")
                } else {
                    answer(200, "<body><PubAddr>127.0.0.1:1</PubAddr></body>")
                }
            }
            p if p.ends_with("/relay-channel") => answer(200, "<body></body>"),
            _ => answer(404, ""),
        };
        let _ = socket.send_to(&reply, from).await;
    }
}

/// The device's end of the session with one client. One task keeps it: it takes what
/// the client sends, and from time to time passes on what the device's ports have said.
struct Device {
    socket: Arc<UdpSocket>,
    client: SocketAddr,
    ports: Arc<Vec<(u16, SocketAddr)>>,
    binds: Arc<AtomicUsize>,
    ended: Arc<AtomicUsize>,
    manner: Manner,
    /// What the client told it can take.
    room: usize,
    /// By realm: what tells the task reading the device's port to stop.
    open: HashMap<u32, mpsc::UnboundedSender<()>>,
    /// By realm: the half of the connection that the device's port is written through.
    writing: HashMap<u32, Arc<Mutex<tokio::io::WriteHalf<TcpStream>>>>,
    /// What the device has to say to the client.
    said: mpsc::UnboundedReceiver<(u32, Vec<u8>)>,
    /// Sent and not yet confirmed by the client, to be sent again.
    unconfirmed: VecDeque<(u32, Vec<u8>)>,
    to_said: mpsc::UnboundedSender<(u32, Vec<u8>)>,
    /// The next byte expected from the client.
    expecting: u32,
    /// The next byte the device sends.
    next: u32,
    mid: u32,
    their_mid: u32,
    said_sync: bool,
}

impl Device {
    fn new(
        socket: Arc<UdpSocket>,
        client: SocketAddr,
        ports: Arc<Vec<(u16, SocketAddr)>>,
        (binds, ended): (Arc<AtomicUsize>, Arc<AtomicUsize>),
        manner: Manner,
    ) -> Self {
        let (to_said, said) = mpsc::unbounded_channel();
        Self {
            socket,
            client,
            ports,
            binds,
            ended,
            manner,
            room: WINDOW,
            open: HashMap::new(),
            writing: HashMap::new(),
            said,
            to_said,
            unconfirmed: VecDeque::new(),
            expecting: 4,
            next: 4,
            mid: 0x5A5A_5A5A,
            their_mid: 0,
            said_sync: false,
        }
    }

    async fn send(&mut self, seq: u32, body: &[u8]) {
        self.mid = self.mid.wrapping_add(1);
        let head = ptcp::Head {
            seq,
            ack: self.expecting,
            pid: 0xFFFF,
            lmid: self.mid,
            rmid: self.their_mid,
        };
        let _ = self.socket.send_to(&ptcp::encode(&head, body), self.client).await;
    }

    /// Sends what the device has for the client, taking the next place in the stream,
    /// and keeps it until the client confirms it.
    async fn say(&mut self, body: Vec<u8>) {
        self.send(self.next, &body).await;
        self.unconfirmed.push_back((self.next, body.clone()));
        self.next = self.next.wrapping_add(body.len() as u32);
    }

    /// Sends again the oldest of what the client has not confirmed, as a device does
    /// when a datagram is lost.
    async fn say_again(&mut self) {
        if let Some((seq, body)) = self.unconfirmed.front().cloned() {
            self.send(seq, &body).await;
        }
    }

    /// What the device does with one datagram of the client.
    async fn heard(&mut self, got: &[u8]) {
        let Some((head, body)) = ptcp::decode(got) else { return };
        self.their_mid = head.lmid;
        self.room = if self.manner.ignores_room { WINDOW } else { head.pid as usize };
        // What the client confirmed comes off the list of what is sent again.
        // Whether this datagram is the next of the client's stream: one sent again
        // because it was lost is not, and is only acknowledged.
        let body_is_new = !body.is_empty() && head.seq == self.expecting;
        // Only what came in order counts, as on the other side.
        while self
            .unconfirmed
            .front()
            .is_some_and(|(seq, body)| seq.wrapping_add(body.len() as u32) <= head.ack)
        {
            self.unconfirmed.pop_front();
        }
        if !body.is_empty() && head.seq == self.expecting {
            self.expecting = head.seq.wrapping_add(body.len() as u32);
        }
        match ptcp::parse(body) {
            ptcp::Body::Sync if !self.said_sync => {
                self.said_sync = true;
                if !self.manner.no_sync {
                    self.send(0, &ptcp::SYNC_BODY).await;
                }
            }
            ptcp::Body::Bind { realm, port } => {
                self.binds.fetch_add(1, Ordering::Relaxed);
                if let Some((_, device)) = self.ports.iter().find(|(p, _)| *p == port)
                    && let Ok(device) = TcpStream::connect(device).await
                {
                    self.say(ptcp::state(realm, true)).await;
                    // From then on, what the device's port says the client hears, until
                    // the connection ends.
                    let to_said = self.to_said.clone();
                    let (stop, mut stopped) = mpsc::unbounded_channel::<()>();
                    // The task reads the device's port; the session writes to it.
                    let (reading, writing) = tokio::io::split(device);
                    let mut reading = reading;
                    let writing = Arc::new(Mutex::new(writing));
                    self.writing.insert(realm, writing);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1200];
                        loop {
                            tokio::select! {
                                _ = stopped.recv() => break,
                                read = reading.read(&mut buf) => {
                                    let Ok(n) = read else { break };
                                    if n == 0 || to_said.send((realm, buf[..n].to_vec())).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                    self.open.insert(realm, stop);
                }
            }
            ptcp::Body::State { realm, connected: false } => {
                if let Some(stop) = self.open.remove(&realm) {
                    self.ended.fetch_add(1, Ordering::Relaxed);
                    let _ = stop.send(());
                    self.writing.remove(&realm);
                    self.say(ptcp::state(realm, false)).await;
                }
            }
            ptcp::Body::Data { realm, bytes } => {
                // Only what comes in order, once: what was lost on the way is sent
                // again by the client, and a device does not take it twice.
                let fresh = body_is_new;
                if fresh && let Some(writing) = self.writing.get(&realm) {
                    let _ = writing.lock().await.write_all(bytes).await;
                }
            }
            _ => {}
        }
        // Confirming only what came in order.
        self.send(self.next, &[]).await;
        self.pass_on().await;
    }

    /// Passes on what the device's ports have said since the last time, and again what
    /// the client has not confirmed.
    async fn pass_on(&mut self) {
        while self.unconfirmed.iter().map(|(_, body)| body.len()).sum::<usize>()
            < self.room.min(WINDOW)
            && let Ok((realm, bytes)) = self.said.try_recv()
        {
            self.say(ptcp::data(realm, &bytes)).await;
        }
        self.say_again().await;
    }
}
