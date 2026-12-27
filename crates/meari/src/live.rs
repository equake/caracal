//! Live video, by the shortest way to the camera that works.

use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::{Duration, Instant};

use md5::{Digest as _, Md5};
use tokio::net::UdpSocket;
use tokio::time::timeout;

use crate::crypto::random;
use crate::kcp::Kcp;
use crate::media::{self, Answer, Key, Reader};
use crate::signal::{Offer, Relay, Way};
use crate::stun::{self, Message};
use crate::{Account, Camera, Error, Packet, Result, Signal};

/// While looking for a direct way, as the app does.
const CHECK_OFTEN: Duration = Duration::from_millis(30);
const CHECK: Duration = Duration::from_secs(1);
const LOOK_FOR: Duration = Duration::from_secs(12);
/// For a direct way, before the relay is let in as the last resort. Nearly all are found in 0.1 s.
const HEAD_START: Duration = Duration::from_secs(2);
/// For the relay to work, once it is let in.
const RELAY: Duration = Duration::from_millis(700);
/// From when a way works until something is asked by it. Before the camera is done with the
/// checks itself it takes no notice of requests, and some then leave the session: one in three
/// times without this, and none of 30 with it.
const SETTLE: Duration = Duration::from_millis(250);
/// With a direct way, and checks going out all the time, a camera silent for this long is gone.
const GONE: Duration = Duration::from_secs(1);
const HELLO: Duration = Duration::from_secs(3);
const ALIVE: Duration = Duration::from_secs(10);
/// The allocation lasts 10 minutes, and each way through it 5.
const RENEW: Duration = Duration::from_secs(120);
const FIRST: Duration = Duration::from_secs(12);
/// Pictures come 0.1 to 0.3 s after a request that is taken notice of. Each wait is twice the one before, up to the longest, as a request may start the pictures over.
const ASK_SOON: Duration = Duration::from_millis(500);
const ASK_AGAIN: Duration = Duration::from_secs(4);
/// For the direct way to bring pictures, before asking for them by the relay.
const TRUST: Duration = Duration::from_secs(5);
const SILENCE: Duration = Duration::from_secs(10);
/// The camera sends again what is lost, if it still has it.
const GIVE_UP: Duration = Duration::from_millis(1500);
/// To play from somewhere else. After this, what comes is taken as it is.
const ANSWERS_BY: Duration = Duration::from_secs(2);
const FIRST_CHANNEL: u16 = 0x4000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    Best,
    Smallest,
}

/// Which ways may be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ways {
    All,
    /// To see how it goes where there is no direct way.
    OnlyRelay,
    /// Nothing recorded or seen leaves the network that both are in. Only the introduction
    /// goes by the internet.
    OnlyLocal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Straight to the camera.
    Direct,
    /// By a server of the maker.
    Relay,
}

/// Our side of the relay.
struct Turn {
    socket: UdpSocket,
    server: SocketAddrV4,
    user: String,
    realm: Vec<u8>,
    nonce: Vec<u8>,
    key: Vec<u8>,
    relayed: SocketAddrV4,
    /// How the internet sees us.
    mapped: Option<SocketAddrV4>,
    /// Each has the number of its place, from [`FIRST_CHANNEL`].
    channels: Vec<SocketAddrV4>,
}

/// Where a datagram came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum From {
    Server,
    Direct(SocketAddrV4),
    Relayed(SocketAddrV4),
}

impl Turn {
    async fn open(relay: &Relay) -> Result<Self> {
        let raw = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
        // Large pictures come in bursts. The system may allow less.
        let _ = raw.set_recv_buffer_size(4 * 1024 * 1024);
        raw.set_nonblocking(true)?;
        raw.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)).into())?;
        let mut turn = Self {
            socket: UdpSocket::from_std(raw.into())?,
            server: relay.at,
            user: relay.user.clone(),
            realm: vec![],
            nonce: vec![],
            key: vec![],
            relayed: relay.at,
            mapped: None,
            channels: vec![],
        };
        let udp: &[(u16, &[u8])] = &[(stun::TRANSPORT, &[17, 0, 0, 0])];
        // The first is refused, and tells what to sign with.
        let answer = turn.ask(stun::ALLOCATE, udp).await?;
        let mut answer = stun::parse(&answer).ok_or(Error::Protocol("damaged relay answer"))?;
        let again;
        if answer.kind != stun::ALLOCATE | stun::FINE {
            turn.learn(&answer);
            let realm = String::from_utf8_lossy(&turn.realm).into_owned();
            let realm = realm.trim_end_matches('\0');
            turn.key = Md5::digest(format!("{}:{realm}:{}", relay.user, relay.password)).to_vec();
            again = turn.ask(stun::ALLOCATE, udp).await?;
            answer = stun::parse(&again).ok_or(Error::Protocol("damaged relay answer"))?;
        }
        if answer.kind != stun::ALLOCATE | stun::FINE {
            return Err(Error::Answer(format!("relay error {}", answer.error().unwrap_or(0))));
        }
        turn.relayed = answer.address(stun::RELAYED).ok_or(Error::Protocol("no relay address"))?;
        turn.mapped = answer.address(stun::MAPPED);
        Ok(turn)
    }

    fn learn(&mut self, answer: &stun::Parsed<'_>) {
        if let Some(nonce) = answer.get(stun::NONCE) {
            self.nonce = nonce.to_vec();
        }
        if let Some(realm) = answer.get(stun::REALM) {
            self.realm = realm.to_vec();
        }
    }

    fn message(&self, kind: u16, id: stun::Id, attributes: &[(u16, &[u8])]) -> Vec<u8> {
        let message =
            attributes.iter().fold(Message::new(kind, id), |m, (kind, value)| m.with(*kind, value));
        if self.key.is_empty() {
            return message.bytes();
        }
        message
            .with(stun::USERNAME, self.user.as_bytes())
            .with(stun::REALM, &self.realm)
            .with(stun::NONCE, &self.nonce)
            .signed(&self.key)
            .bytes()
    }

    /// Asks until it answers. What else comes is dropped, and is sent again if it matters.
    async fn ask(&self, kind: u16, attributes: &[(u16, &[u8])]) -> Result<Vec<u8>> {
        let id = random();
        let message = self.message(kind, id, attributes);
        let mut data = vec![0; 2048];
        for _ in 0..5 {
            self.socket.send_to(&message, self.server).await?;
            let answer = async {
                loop {
                    let (n, from) = self.socket.recv_from(&mut data).await?;
                    let ours = stun::parse(&data[..n]).is_some_and(|p| p.id == id);
                    if ours && from == SocketAddr::V4(self.server) {
                        return Ok::<_, io::Error>(n);
                    }
                }
            };
            if let Ok(n) = timeout(Duration::from_millis(700), answer).await {
                data.truncate(n?);
                return Ok(data);
            }
        }
        Err(Error::Timeout("waiting for the relay"))
    }

    fn channel(&self, place: usize) -> Vec<u8> {
        let number = (FIRST_CHANNEL + place as u16).to_be_bytes();
        let number = [number[0], number[1], 0, 0];
        let peer = stun::address(self.channels[place]);
        self.message(stun::CHANNEL, random(), &[(stun::NUMBER, &number), (stun::PEER, &peer)])
    }

    /// Lost ones do no harm: it is asked again long before the end.
    fn renew(&self) {
        let lasts = 600u32.to_be_bytes();
        self.throw(
            &self.message(stun::REFRESH, random(), &[(stun::LIFETIME, &lasts)]),
            self.server,
        );
        for place in 0..self.channels.len() {
            self.throw(&self.channel(place), self.server);
        }
    }

    /// Some ways do not exist from here, and a full buffer is the same as a loss.
    fn throw(&self, data: &[u8], to: SocketAddrV4) {
        let _ = self.socket.try_send_to(data, to.into());
    }

    fn by_relay(&self, data: &[u8], to: SocketAddrV4) {
        let Some(place) = self.channels.iter().position(|c| *c == to) else { return };
        let mut framed = (FIRST_CHANNEL + place as u16).to_be_bytes().to_vec();
        // The app counts one zero more, and some cameras want it.
        framed.extend((data.len() as u16 + 1).to_be_bytes());
        framed.extend_from_slice(data);
        framed.push(0);
        framed.resize(framed.len().next_multiple_of(4), 0);
        self.throw(&framed, self.server);
    }

    /// Takes off what the relay put around.
    fn unwrap<'a>(&self, data: &'a [u8], from: SocketAddrV4) -> Option<(From, &'a [u8])> {
        if from != self.server {
            return Some((From::Direct(from), data));
        }
        if data.first()? & 0xC0 == 0x40 {
            let number = u16::from_be_bytes([data[0], *data.get(1)?]);
            let length = usize::from(u16::from_be_bytes([*data.get(2)?, *data.get(3)?]));
            let peer = self.channels.get(usize::from(number.checked_sub(FIRST_CHANNEL)?))?;
            return Some((From::Relayed(*peer), data.get(4..4 + length)?));
        }
        let message = stun::parse(data)?;
        if message.kind == stun::DATA {
            return Some((
                From::Relayed(message.address(stun::PEER)?),
                message.get(stun::PAYLOAD)?,
            ));
        }
        Some((From::Server, data))
    }
}

/// What a session is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    Live,
    /// What the camera recorded. Nothing comes until asked for.
    Card,
}

pub struct Live {
    purpose: Purpose,
    signal: Signal,
    /// The pictures go on without it.
    signal_open: bool,
    turn: Turn,
    /// Their ways that the relay can reach. It refuses them until told to let them in.
    public: Vec<SocketAddrV4>,
    camera: Camera,
    key: Key,
    stream: u8,
    /// What was asked for last, and what the last packet given was.
    asked_for: Quality,
    showing: Quality,
    /// What the pictures coming now are, and how they start.
    coming: Quality,
    header: Option<Vec<u8>>,
    /// Our side of the checks, and theirs.
    ours: (String, String),
    theirs: Offer,
    kcp: Kcp,
    reader: Reader,
    ready: VecDeque<(Packet, Quality)>,
    answers: VecDeque<Answer>,
    /// Requests to play from somewhere else not answered yet, and when the last was made. What
    /// comes before the answer is from where it was.
    moving: Option<(u32, Instant)>,
    requests: u32,
    /// By the checks.
    relay_works: bool,
    /// Found by the checks, but nothing came by it yet.
    promising: Option<(SocketAddrV4, Instant)>,
    /// What the camera uses.
    route: Option<(SocketAddrV4, Route)>,
    opened: Instant,
    started: Instant,
    /// When something is to be done next.
    check: Instant,
    hello: Instant,
    alive: Instant,
    renew: Instant,
    signal_alive: Instant,
    asked: Instant,
    patience: Duration,
    pictures: Option<Instant>,
    /// When anything came from the camera, even an answer to a check.
    heard: Instant,
    needs_keyframe: bool,
    lost: u32,
    buffer: Vec<u8>,
}

impl Live {
    pub async fn open(
        account: &Account,
        camera: &Camera,
        quality: Quality,
        ways: Ways,
    ) -> Result<Self> {
        let key = camera.key()?;
        Self::start(Signal::open(account).await?, camera, key, quality, ways).await
    }

    /// With nothing asked for yet.
    pub(crate) async fn for_card(account: &Account, camera: &Camera, ways: Ways) -> Result<Self> {
        let signal = Signal::open(account).await?;
        let mut card =
            Self::connect(signal, camera, camera.key()?, Quality::Best, ways, Purpose::Card)
                .await?;
        card.flush();
        Ok(card)
    }

    async fn start(
        signal: Signal,
        camera: &Camera,
        key: Key,
        quality: Quality,
        ways: Ways,
    ) -> Result<Self> {
        let mut live = Self::connect(signal, camera, key, quality, ways, Purpose::Live).await?;
        live.choose_again();
        live.flush();
        Ok(live)
    }

    /// Up to where requests can be made.
    async fn connect(
        mut signal: Signal,
        camera: &Camera,
        key: Key,
        quality: Quality,
        ways: Ways,
        purpose: Purpose,
    ) -> Result<Self> {
        let stream = size(camera, quality)?;
        let (opened, number) = (Instant::now(), signal.number);
        log::debug!("session {number}: stream {stream}, {ways:?}");
        let relay = signal.relay(camera).await?;
        let mut turn = Turn::open(&relay).await?;
        log::debug!("session {number} at {:.1?}: has a relay", opened.elapsed());
        let ours = (hex(&random::<4>()), hex(&random::<12>()));
        let mut theirs = signal.offer(camera, &describe(&turn, &ours, ways)?).await?;
        if ways == Ways::OnlyRelay {
            // Neither checked nor listened to.
            theirs.ways.iter_mut().for_each(|w| w.relayed = true);
        }
        if ways == Ways::OnlyLocal {
            theirs.ways.retain(|w| !w.relayed && is_local(*w.at.ip()));
        }
        let count = theirs.ways.len();
        log::debug!("session {number} at {:.1?}: {count} ways", opened.elapsed());

        // The relay cannot reach their local network.
        let public =
            theirs.ways.iter().filter(|w| ways != Ways::OnlyLocal && !w.at.ip().is_private());
        let public: Vec<_> = public.map(|w| w.at).collect();
        if ways == Ways::OnlyRelay {
            turn.open_channels(&public, number).await?;
        }

        let now = Instant::now();
        let mut live = Self {
            purpose,
            signal_alive: now + signal.every,
            signal,
            signal_open: true,
            turn,
            public,
            camera: camera.clone(),
            key,
            stream,
            asked_for: quality,
            showing: quality,
            coming: quality,
            header: None,
            ours,
            theirs,
            kcp: Kcp::new(now),
            reader: Reader::default(),
            ready: VecDeque::new(),
            answers: VecDeque::new(),
            moving: None,
            requests: 0,
            relay_works: false,
            promising: None,
            route: None,
            opened,
            started: now,
            check: now,
            hello: now,
            alive: now + ALIVE,
            renew: now + RENEW,
            asked: now,
            patience: ASK_SOON,
            pictures: None,
            heard: now,
            needs_keyframe: true,
            lost: 0,
            buffer: vec![0; 65536],
        };
        if ways == Ways::All {
            while live.promising.is_none() && live.started.elapsed() < HEAD_START {
                live.checks(Instant::now());
                live.receive(CHECK_OFTEN).await?;
            }
            if live.promising.is_none() {
                live.say("no direct way: letting the relay in");
                live.turn.open_channels(&live.public, number).await?;
                let start = Instant::now();
                while live.promising.is_none() && !live.relay_works && start.elapsed() < RELAY {
                    live.checks(Instant::now());
                    live.receive(CHECK_OFTEN).await?;
                }
            }
            let start = Instant::now();
            while start.elapsed() < SETTLE {
                live.checks(Instant::now());
                live.receive(CHECK_OFTEN).await?;
            }
        }
        if ways == Ways::OnlyLocal {
            while live.promising.is_none() {
                if live.started.elapsed() > HEAD_START {
                    let _ = live.signal.leave(&live.camera).await;
                    return Err(Error::Timeout("looking for the camera on the local network"));
                }
                live.checks(Instant::now());
                live.receive(CHECK_OFTEN).await?;
            }
            let start = Instant::now();
            while start.elapsed() < SETTLE {
                live.checks(Instant::now());
                live.receive(CHECK_OFTEN).await?;
            }
        }
        live.started = Instant::now();
        live.say(&format!("asking, with a direct way: {}", live.promising.is_some()));
        live.say_hello(live.started);
        Ok(live)
    }

    /// `None` while the camera did not send anything.
    pub fn route(&self) -> Option<Route> {
        self.route.map(|(_, route)| route)
    }

    /// How many times something was lost for good.
    pub fn lost(&self) -> u32 {
        self.lost
    }

    /// May be dropped halfway and called again.
    pub async fn next(&mut self) -> Result<Packet> {
        loop {
            if let Some((packet, quality)) = self.ready.pop_front() {
                self.showing = quality;
                return Ok(packet);
            }
            let now = Instant::now();
            self.keep(now)?;
            if self.signal_open && now >= self.signal_alive {
                self.signal_alive = now + self.signal.every;
                if let Err(e) = self.signal.alive().await {
                    self.signal_failed(&e);
                }
            }
            self.receive(Duration::from_millis(20)).await?;
            self.gather();
            self.flush();
        }
    }

    pub async fn close(mut self) {
        if self.purpose == Purpose::Live {
            self.ask(media::STOP, &media::stream(0));
        }
        self.flush();
        let _ = self.signal.leave(&self.camera).await;
    }

    fn keep(&mut self, now: Instant) -> Result<()> {
        self.checks(now);
        if now >= self.hello {
            self.say_hello(now);
        }
        if now >= self.alive {
            self.alive = now + ALIVE;
            self.ask(media::ALIVE, &media::stream(0));
        }
        if now >= self.renew {
            self.renew = now + RENEW;
            self.turn.renew();
        }
        let silence = now - self.pictures.unwrap_or(self.started);
        let live = self.purpose == Purpose::Live;
        if live && silence > if self.pictures.is_some() { SILENCE } else { FIRST } {
            return Err(Error::Timeout(if self.pictures.is_some() {
                "waiting for more pictures"
            } else if self.route.is_some() {
                "waiting for the first picture"
            } else {
                "waiting for the camera to send anything"
            }));
        }
        let direct = matches!(self.route, Some((_, Route::Direct)));
        if self.promising.is_some() && !direct && now - self.heard > GONE {
            return Err(Error::Timeout("waiting for the camera, which went silent"));
        }
        if self.turn.channels.is_empty() && !self.public.is_empty() && self.direct().is_none() {
            self.say("nothing by the direct way: letting the relay in");
            self.turn.channels.clone_from(&self.public);
            self.turn.renew();
        }
        let patience = if self.pictures.is_some() { ASK_AGAIN } else { self.patience };
        // Large ones take a while to come whole.
        let coming = self.kcp.large().is_some_and(|at| at > self.asked);
        if live
            && silence > patience
            && now - self.asked > if coming { ASK_AGAIN } else { patience }
        {
            self.say(&format!("no pictures for {silence:.1?}: asking again"));
            self.patience = (self.patience * 2).min(ASK_AGAIN);
            // By which way may have changed.
            self.say_hello(now);
            self.choose_again();
        }
        Ok(())
    }

    /// The direct way, if there is one worth using.
    fn direct(&self) -> Option<SocketAddrV4> {
        match self.route {
            Some((at, Route::Direct)) => Some(at),
            _ => {
                let (at, since) = self.promising?;
                (since.max(self.started).elapsed() < TRUST).then_some(at)
            }
        }
    }

    /// For whoever looks for problems, as many go on at once.
    fn say(&self, what: &str) {
        log::debug!("session {} at {:.1?}: {what}", self.signal.number, self.opened.elapsed());
    }

    fn signal_failed(&mut self, error: &Error) {
        self.say(&format!("the signaling ended: {error}"));
        self.signal_open = false;
    }

    fn say_hello(&mut self, now: Instant) {
        self.hello = now + HELLO;
        self.kcp.send(&media::hello(self.direct().is_some()), now);
    }

    fn choose_again(&mut self) {
        self.asked = Instant::now();
        self.ask(media::START, &media::stream(self.stream));
    }

    /// The number of the request, which its answer has too.
    pub(crate) fn ask(&mut self, command: u32, body: &[u8]) -> u32 {
        let count = self.requests;
        self.kcp.send(&media::request(&self.key, command, count, body), Instant::now());
        self.requests += 1;
        count
    }

    /// What the camera asks for in web requests.
    pub(crate) fn password(&self) -> &str {
        &self.key.host
    }

    /// Keeps the session for a while. What comes is left unread, so the camera is to wait too,
    /// unless `read`.
    pub(crate) async fn stay(&mut self, most: Duration, read: bool) -> Result<()> {
        let end = Instant::now() + most;
        loop {
            self.keep(Instant::now())?;
            self.receive(Duration::from_millis(20)).await?;
            if read {
                self.gather();
            }
            self.flush();
            if Instant::now() >= end || read && !(self.ready.is_empty() && self.answers.is_empty())
            {
                return Ok(());
            }
        }
    }

    pub(crate) fn answer(&mut self) -> Option<Answer> {
        self.answers.pop_front()
    }

    pub(crate) fn packet(&mut self) -> Option<Packet> {
        self.ready.pop_front().map(|(packet, _)| packet)
    }

    /// Asks to play from somewhere else, which `body` tells.
    pub(crate) fn play(&mut self, body: &[u8]) {
        self.start_over();
        self.ask(media::PLAY, body);
        let before = self.moving.map_or(0, |(n, _)| n);
        self.moving = Some((before + 1, Instant::now()));
    }

    /// Forgets the pictures so far: others are to come.
    fn start_over(&mut self) {
        self.ready.clear();
        self.needs_keyframe = true;
        self.pictures = None;
    }

    fn checks(&mut self, now: Instant) {
        if now < self.check {
            return;
        }
        let settled = matches!(self.route, Some((_, Route::Direct)))
            || (self.route.is_some() && now - self.started > LOOK_FOR);
        self.check = now + if settled { CHECK } else { CHECK_OFTEN };
        // Each check also tells the camera to use that way, and it may keep to the first: the
        // relay is only offered when there is no direct one.
        let relay = !self.turn.channels.is_empty() && self.direct().is_none();
        for way in self.theirs.ways.iter().filter(|w| !w.relayed) {
            let check = stun::check(&self.ours.0, &self.theirs.user, &self.theirs.password);
            self.turn.throw(&check, way.at);
            if relay {
                self.turn.by_relay(&check, way.at);
            }
        }
    }

    fn flush(&mut self) {
        for data in self.kcp.output(Instant::now()) {
            match (self.route, self.direct()) {
                (Some((at, Route::Relay)), direct) => {
                    // The first answers may come by it even if the pictures are to come directly.
                    self.turn.by_relay(&data, at);
                    if let Some(at) = direct {
                        self.turn.throw(&data, at);
                    }
                }
                (_, Some(at)) => self.turn.throw(&data, at),
                (_, None) => {
                    for Way { at, relayed } in &self.theirs.ways {
                        self.turn.by_relay(&data, *at);
                        if !relayed {
                            self.turn.throw(&data, *at);
                        }
                    }
                }
            }
        }
    }

    /// All that comes at once, waiting for the first at most this.
    async fn receive(&mut self, most: Duration) -> Result<()> {
        if let Ok(ready) = timeout(most, self.turn.socket.readable()).await {
            ready?;
        }
        let mut buffer = std::mem::take(&mut self.buffer);
        for _ in 0..512 {
            match self.turn.socket.try_recv_from(&mut buffer) {
                Ok((n, SocketAddr::V4(from))) => self.take(&buffer[..n], from),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                // Something refused what we threw.
                Err(e) => log::debug!("UDP: {e}"),
            }
        }
        self.buffer = buffer;
        // Nothing there matters by now, but it is not to pile up.
        while self.signal_open {
            match timeout(Duration::ZERO, self.signal.receive()).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => self.signal_failed(&e),
                Err(_) => break,
            }
        }
        Ok(())
    }

    /// Asks for other pictures in the same session, or for the same from a keyframe on. The
    /// ones before go on coming until [`Self::showing`] tells otherwise.
    pub fn choose(&mut self, quality: Quality) -> Result<()> {
        let stream = size(&self.camera, quality)?;
        if stream == self.stream {
            self.coming = quality;
        }
        (self.stream, self.asked_for) = (stream, quality);
        self.say(&format!("asking for stream {stream}"));
        self.choose_again();
        self.flush();
        Ok(())
    }

    /// Of the last packet.
    pub fn showing(&self) -> Quality {
        self.showing
    }

    fn knows(&self, at: SocketAddrV4) -> bool {
        self.theirs.ways.iter().any(|w| w.at == at && !w.relayed)
    }

    fn take(&mut self, data: &[u8], from: SocketAddrV4) {
        let Some((from, data)) = self.turn.unwrap(data, from) else { return };
        if from != From::Server {
            self.heard = Instant::now();
        }
        if let Some(message) = stun::parse(data) {
            match (from, message.kind) {
                (From::Server, kind) if kind & stun::REFUSED == stun::REFUSED => {
                    // 438: only the nonce is old.
                    if message.error() == Some(438) {
                        self.turn.learn(&message);
                        self.turn.renew();
                    }
                }
                (From::Direct(at), stun::BINDING) => {
                    self.turn.throw(&Message::new(stun::BOUND, message.id).bytes(), at);
                }
                (From::Relayed(at), stun::BINDING) => {
                    self.turn.by_relay(&Message::new(stun::BOUND, message.id).bytes(), at);
                }
                // It goes both ways.
                (From::Direct(at), stun::BOUND) if self.knows(at) => {
                    if self.promising.is_none() {
                        self.say("there is a direct way");
                        // If the relay is in use, the camera is told to leave it.
                        self.hello = Instant::now();
                    }
                    let since = self.promising.map_or_else(Instant::now, |(_, since)| since);
                    self.promising = Some((at, since));
                }
                (From::Relayed(_), stun::BOUND) => self.relay_works = true,
                _ => {}
            }
            return;
        }
        let route = match from {
            From::Server => return,
            // Anyone may send to us, but only the camera was told of.
            From::Direct(at) if self.knows(at) => (at, Route::Direct),
            From::Direct(_) => return,
            From::Relayed(at) => (at, Route::Relay),
        };
        if !self.kcp.receive(data, Instant::now()) {
            return;
        }
        if self.route.is_none_or(|(_, r)| r == Route::Relay && route.1 == Route::Direct) {
            self.say(&format!("the camera sends by {:?}", route.1));
            self.route = Some(route);
        }
    }

    fn gather(&mut self) {
        let now = Instant::now();
        if self.kcp.waiting(now) > GIVE_UP && self.kcp.skip(media::starts_keyframe) {
            self.lost += 1;
            self.say("something was lost");
            self.needs_keyframe = true;
        }
        while let Some(message) = self.kcp.message() {
            if self.pictures.is_none() && self.moving.is_none() {
                self.say(&format!("{} bytes came", message.len()));
            }
            if self.purpose == Purpose::Card
                && let Some(answer) = media::answer(&message)
            {
                if answer.command == media::PLAY_ANSWER
                    && let Some((left, _)) = &mut self.moving
                {
                    *left -= 1;
                    if *left == 0 {
                        self.moving = None;
                        self.start_over();
                    }
                }
                self.answers.push_back(answer);
                continue;
            }
            let old = self.moving.is_some_and(|(_, since)| now - since < ANSWERS_BY);
            for packet in self.reader.read(&message).into_iter().filter(|_| !old) {
                if let Packet::Video { codec, keyframe, data, .. } = &packet {
                    let (keyframe, header) = (*keyframe, media::header(*codec, data));
                    if keyframe && header.is_some() && header != self.header {
                        if self.header.is_some() && self.coming != self.asked_for {
                            self.say(&format!("now the {:?} pictures", self.asked_for));
                            self.coming = self.asked_for;
                        }
                        self.header = header;
                    }
                    if self.pictures.is_none() {
                        self.say("the first picture");
                    }
                    self.pictures = Some(now);
                    self.needs_keyframe &= !keyframe;
                    if self.needs_keyframe {
                        continue;
                    }
                }
                self.ready.push_back((packet, self.coming));
            }
        }
    }
}

impl Turn {
    async fn open_channels(&mut self, to: &[SocketAddrV4], number: u32) -> Result<()> {
        self.channels = to.to_vec();
        for place in 0..to.len() {
            let answer = self.ask_channel(place).await?;
            log::debug!("session {number}: way {place} by the relay: {answer}");
        }
        Ok(())
    }

    /// Whether it was taken. Some ways are not allowed, and there may be others.
    async fn ask_channel(&self, place: usize) -> Result<bool> {
        let number = (FIRST_CHANNEL + place as u16).to_be_bytes();
        let number = [number[0], number[1], 0, 0];
        let peer = stun::address(self.channels[place]);
        let answer =
            self.ask(stun::CHANNEL, &[(stun::NUMBER, &number), (stun::PEER, &peer)]).await?;
        Ok(stun::parse(&answer).is_some_and(|a| a.kind == stun::CHANNEL | stun::FINE))
    }
}

/// Whether it can only be reached from the same network.
fn is_local(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local() || ip.is_loopback()
}

fn size(camera: &Camera, quality: Quality) -> Result<u8> {
    let sizes = camera.sizes();
    let size = match quality {
        Quality::Best => sizes.last(),
        Quality::Smallest => sizes.first(),
    };
    Ok(size.ok_or(Error::Protocol("no pictures to choose from"))?.0)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The ways to us, as the app writes them.
fn describe(turn: &Turn, ours: &(String, String), ways: Ways) -> Result<String> {
    let port = turn.socket.local_addr()?.port();
    // Sends nothing: only asks the system which address it would use.
    let probe = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    probe.connect(turn.server)?;
    let SocketAddr::V4(local) = probe.local_addr()? else {
        return Err(Error::Protocol("no IPv4 address"));
    };
    let local = local.ip();
    // The way for when there is no other.
    let main = if ways == Ways::OnlyLocal { SocketAddrV4::new(*local, port) } else { turn.relayed };
    let mut out = format!(
        "n=0 0 0 0 0\na=transport:auto\na=ice-ufrag:{}\na=ice-pwd:{}\n\
         m=audio {} RTP / AVP 0\nc=IN IP4 {}\n",
        ours.0,
        ours.1,
        main.port(),
        main.ip(),
    );
    if ways == Ways::OnlyRelay {
        return Ok(out);
    }
    out += &format!(
        "a=candidate:H{} 1 UDP 1694498815 {local} {port} typ host\n",
        hex(&local.octets())
    );
    if let Some(mapped) = turn.mapped.filter(|_| ways != Ways::OnlyLocal) {
        out += &format!(
            "a=candidate:S{} 1 UDP 1862270975 {} {} typ srflx\n",
            hex(&local.octets()),
            mapped.ip(),
            mapped.port()
        );
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{HashMap, HashSet};

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::signal;

    const NONCE: &[u8] = b"a nonce";

    #[derive(Clone, Copy, PartialEq)]
    enum Kind {
        Direct,
        Relayed,
        /// Can only be reached directly after some time.
        DirectLater,
        /// Its first answer comes by the relay, but it only listens to the direct way.
        AnswersByRelay,
        /// Sends nothing more once the relay is offered, as it has a direct way.
        KeepsToTheFirst,
        /// Leaves if asked for anything before it is done with the checks.
        Hasty,
        /// Answers one check and nothing else.
        StopsAtOnce,
    }

    /// Introduces to a camera whose own address and whose relay are these.
    async fn introduce(listener: TcpListener, relay: SocketAddrV4, camera: SocketAddrV4) {
        let (mut tcp, _) = listener.accept().await.unwrap();
        loop {
            let mut data = vec![0; 8];
            if tcp.read_exact(&mut data).await.is_err() {
                return;
            }
            data.resize(signal::length(&data).unwrap(), 0);
            tcp.read_exact(&mut data[8..]).await.unwrap();
            let asked = signal::parse(&data).unwrap();
            let inner = asked["content"].as_str().map(|c| STANDARD.decode(c).unwrap());
            let inner: Value = inner.map_or(Value::Null, |c| serde_json::from_slice(&c).unwrap());
            let content = |inner: Value| {
                json!({
                    "from": {"ip": "127.0.0.1", "port": 1, "domain": "introducer"},
                    "content": STANDARD.encode(inner.to_string()),
                })
            };
            let answers = match (asked["action"].as_str(), inner["cmd"].as_str()) {
                (Some("register"), _) => vec![json!({"result": "OK", "uuid": "us", "token": 5})],
                (Some("status"), _) => vec![json!({"status": "online"})],
                (_, Some("hello")) => vec![content(json!({"tag": "tag"}))],
                (_, Some("option")) => vec![content(json!({
                    "coturn_ip": relay.ip().to_string(),
                    "coturn_port": relay.port(),
                    "username": "user",
                    "pwd": "password",
                }))],
                (_, Some("offer")) => {
                    assert_eq!(
                        (&asked["to"]["domain"], &inner["tag"]),
                        (&json!("introducer"), &json!("tag01"))
                    );
                    let one = json!({"ip": "127.0.0.1", "port": camera.port(), "type": "host"});
                    vec![
                        content(
                            json!({"sdp": "a=ice-ufrag:cam\na=ice-pwd:era\nm=audio 9 RTP / AVP 0\nc=IN IP4 127.0.0.9\n"}),
                        ),
                        content(json!({"candidate": one})),
                    ]
                }
                _ => vec![],
            };
            for answer in answers {
                tcp.write_all(&signal::frame(0xB1, 0xC6, &answer)).await.unwrap();
            }
        }
    }

    /// The relay and the camera in one. Loses some of what it sends.
    ///
    /// As the real ones, takes no notice of the first request.
    async fn film(server: UdpSocket, camera: UdpSocket, kind: Kind) {
        let direct = kind != Kind::Relayed;
        let opened = Instant::now();
        let mut kcp = Kcp::new(Instant::now());
        let mut channels = HashMap::<u16, SocketAddr>::new();
        let mut client = None;
        // The channel, or none for the direct way.
        let mut route: Option<Option<u16>> = None;
        let mut filming = None;
        let mut checked = None;
        let mut requests = 0;
        let mut answered = false;
        let mut confused = false;
        let mut dropped = HashSet::new();
        let (mut count, mut luck) = (0u32, 1u32);
        let mut every = tokio::time::interval(Duration::from_millis(20));
        let (mut a, mut b) = (vec![0; 4096], vec![0; 4096]);
        loop {
            let mut came: Option<(Option<u16>, Vec<u8>)> = None;
            tokio::select! {
                Ok((n, from)) = server.recv_from(&mut a) => {
                    client = Some(from);
                    let data = &a[..n];
                    if data[0] & 0xC0 == 0x40 {
                        let number = u16::from_be_bytes([data[0], data[1]]);
                        let length = usize::from(u16::from_be_bytes([data[2], data[3]]));
                        // Nobody is behind the other channel.
                        let there = channels[&number] == camera.local_addr().unwrap();
                        if there && kind != Kind::AnswersByRelay {
                            came = Some((Some(number), data[4..4 + length].to_vec()));
                        }
                    } else {
                        let asked = stun::parse(data).unwrap();
                        let SocketAddr::V4(from4) = from else { unreachable!() };
                        let answer = if asked.get(stun::NONCE) != Some(NONCE) {
                            Message::new(asked.kind | stun::REFUSED, asked.id)
                                .with(stun::ERROR, &[0, 0, 4, 1])
                                .with(stun::REALM, b"hangzhou")
                                .with(stun::NONCE, NONCE)
                        } else {
                            // Signs the same again, to check it.
                            let key = Md5::digest(b"user:hangzhou:password");
                            let end = n - 24;
                            let mut signed = data[..end].to_vec();
                            signed[2..4].copy_from_slice(&((n - 20) as u16).to_be_bytes());
                            assert_eq!(crate::crypto::hmac(&signed, &key), data[end + 4..]);
                            if let Some(number) = asked.get(stun::NUMBER) {
                                let number = u16::from_be_bytes([number[0], number[1]]);
                                channels.insert(number, asked.address(stun::PEER).unwrap().into());
                            }
                            Message::new(asked.kind | stun::FINE, asked.id)
                                .with(stun::RELAYED, &stun::address("127.0.0.8:8".parse().unwrap()))
                                .with(stun::MAPPED, &stun::address(from4))
                        };
                        server.send_to(&answer.bytes(), from).await.unwrap();
                    }
                }
                Ok((n, from)) = camera.recv_from(&mut b), if direct => {
                    if kind != Kind::DirectLater || opened.elapsed() > Duration::from_secs(5) {
                        client = Some(from);
                        came = Some((None, b[..n].to_vec()));
                    }
                }
                _ = every.tick() => if let Some(stream) = filming {
                    count += 1;
                    kcp.send(&filmed(stream, count), Instant::now());
                }
            }
            if let Some((way, data)) = came {
                if let Some(check) = stun::parse(&data) {
                    assert_eq!(check.get(stun::USERNAME).unwrap()[..4], *b"cam:");
                    confused |= way.is_some() && kind == Kind::KeepsToTheFirst;
                    checked.get_or_insert_with(Instant::now);
                    let answer = Message::new(stun::BOUND, check.id).bytes();
                    if let Some(number) =
                        way.filter(|_| matches!(kind, Kind::Relayed | Kind::DirectLater))
                    {
                        let mut framed = number.to_be_bytes().to_vec();
                        framed.extend((answer.len() as u16).to_be_bytes());
                        framed.extend(&answer);
                        server.send_to(&framed, client.unwrap()).await.unwrap();
                    }
                    if way.is_none() {
                        camera.send_to(&answer, client.unwrap()).await.unwrap();
                        if kind == Kind::StopsAtOnce {
                            return;
                        }
                    }
                } else if kind == Kind::Hasty
                    && checked.is_none_or(|at: Instant| at.elapsed() < Duration::from_millis(150))
                {
                    return;
                } else if kcp.receive(&data, Instant::now()) {
                    route = Some(way);
                }
            }
            while let Some(message) = kcp.message() {
                if message.get(32..36) == Some(&media::START.to_be_bytes()) {
                    requests += 1;
                    if requests > 1 {
                        // From a keyframe on.
                        (filming, count) = (Some(message[76]), 0);
                    }
                }
                let Some(asked) = media::answer(&message) else { continue };
                if asked.command == media::WEB {
                    requests += 1;
                    let asked_for = String::from_utf8(asked.body).unwrap();
                    let answer = if asked_for.contains("by_month") {
                        json!({"http_code": 200, "http_result": "[0,1,0,1]"})
                    } else if asked_for.contains("20260104") {
                        json!({"http_code": 200, "http_result": r#"["010000-010130"]"#})
                    } else {
                        json!({"http_code": 500, "http_result": ""})
                    };
                    if requests > 1 {
                        let key = Key { host: String::new(), licence: String::new() };
                        let body = answer.to_string();
                        let answer =
                            media::request(&key, media::WEB_ANSWER, asked.count, body.as_bytes());
                        kcp.send(&answer, Instant::now());
                    }
                } else if asked.command == media::PLAY {
                    // What it was playing goes on for a little.
                    if let Some(stream) = filming {
                        kcp.send(&filmed(stream, 101), Instant::now());
                    }
                    let key = Key { host: String::new(), licence: String::new() };
                    let answer = media::request(&key, media::PLAY_ANSWER, 0, &[16; 12]);
                    kcp.send(&answer, Instant::now());
                    (filming, count) = ((asked.body[4] == 16).then_some(102), 0);
                }
            }
            let (Some(way), Some(to)) = (route, client) else { continue };
            if confused {
                continue;
            }
            for data in kcp.output(Instant::now()) {
                luck = luck.wrapping_mul(1_103_515_245).wrapping_add(12345);
                // Each only once: giving up after more is for the tests of KCP.
                if (luck >> 16).is_multiple_of(10) && dropped.insert(data[12..16].to_vec()) {
                    continue;
                }
                let first = !std::mem::replace(&mut answered, true);
                let by_relay = channels.iter().find(|(_, at)| **at == camera.local_addr().unwrap());
                let way = match by_relay {
                    Some((number, _)) if first && kind == Kind::AnswersByRelay => Some(*number),
                    _ => way,
                };
                match way {
                    None => _ = camera.send_to(&data, to).await,
                    Some(number) => {
                        let mut framed = number.to_be_bytes().to_vec();
                        framed.extend((data.len() as u16).to_be_bytes());
                        framed.extend(data);
                        _ = server.send_to(&framed, to).await;
                    }
                }
            }
        }
    }

    /// One in ten is a keyframe. Each ends in its number, if odd.
    fn filmed(stream: u8, count: u32) -> Vec<u8> {
        let kind = if count % 10 == 1 { 0xFC } else { 0xFD };
        let mut frame = vec![0, 0, 1, kind];
        frame.resize(if kind == 0xFC { 0x30 } else { 0x28 }, 0xEE);
        frame.extend([0, 0, 0, 1, 0x67, stream, 0, 0, 1, 0x65]);
        frame.resize(5000, count as u8 | 1);
        let head = [0xFF, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10, 0x70];
        [&head[..], &(frame.len() as u32).to_le_bytes(), &frame].concat()
    }

    fn v4(socket: &UdpSocket) -> SocketAddrV4 {
        let SocketAddr::V4(at) = socket.local_addr().unwrap() else { unreachable!() };
        at
    }

    async fn open(kind: Kind, ways: Ways) -> Live {
        let (signal, key) = reach(kind).await;
        Live::start(signal, &Camera::fake(), key, Quality::Smallest, ways).await.unwrap()
    }

    pub(crate) async fn open_card(by_relay: bool) -> Live {
        let (signal, key) = reach(if by_relay { Kind::Relayed } else { Kind::Direct }).await;
        let (camera, quality) = (Camera::fake(), Quality::Best);
        Live::connect(signal, &camera, key, quality, Ways::All, Purpose::Card).await.unwrap()
    }

    async fn reach(kind: Kind) -> (Signal, Key) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let film_at = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        tokio::spawn(introduce(listener, v4(&server), v4(&film_at)));
        tokio::spawn(film(server, film_at, kind));
        let account = Account::fake();
        let signal = Signal::register(at, &account).await.unwrap();
        (signal, Key { host: "0123456789abcdef".into(), licence: "1".into() })
    }

    async fn watch(kind: Kind, ways: Ways, expected: Route) {
        let mut live = open(kind, ways).await;
        let mut count = 0;
        let all = async {
            while count < 60 {
                let Packet::Video { keyframe, data, .. } = live.next().await.unwrap() else {
                    panic!("no sound was sent")
                };
                assert!(count > 0 || keyframe);
                assert!(data.len() > 4900);
                count += 1;
            }
        };
        timeout(Duration::from_secs(20), all).await.unwrap();
        assert_eq!((live.route(), live.lost()), (Some(expected), 0));
        live.close().await;
    }

    #[tokio::test]
    async fn goes_straight_to_the_camera_if_it_can() {
        watch(Kind::Direct, Ways::All, Route::Direct).await;
    }

    #[tokio::test]
    async fn goes_straight_even_if_first_answered_by_the_relay() {
        watch(Kind::AnswersByRelay, Ways::All, Route::Direct).await;
    }

    #[tokio::test]
    async fn does_not_offer_the_relay_if_there_is_a_direct_way() {
        watch(Kind::KeepsToTheFirst, Ways::All, Route::Direct).await;
    }

    #[tokio::test]
    async fn goes_by_the_relay_otherwise() {
        watch(Kind::Relayed, Ways::All, Route::Relay).await;
    }

    #[tokio::test]
    async fn lets_the_camera_finish_the_checks() {
        watch(Kind::Hasty, Ways::All, Route::Direct).await;
    }

    #[tokio::test]
    async fn changes_the_size_in_the_same_session() {
        let mut live = open(Kind::Direct, Ways::All).await;
        for quality in [Quality::Smallest, Quality::Best, Quality::Smallest, Quality::Smallest] {
            live.choose(quality).unwrap();
            let mut last = live.showing();
            for i in 0.. {
                assert!(i < 100, "{quality:?} never came");
                let packet = timeout(Duration::from_secs(5), live.next()).await.unwrap().unwrap();
                let Packet::Video { codec, keyframe, data, .. } = packet else { panic!() };
                let large = media::header(codec, &data).unwrap()[1] == 102;
                assert_eq!(live.showing() == Quality::Best, large);
                assert!(live.showing() == last || keyframe, "in the middle");
                last = live.showing();
                if last == quality && i > 20 {
                    break;
                }
            }
        }
        live.close().await;
    }

    #[tokio::test]
    async fn notices_soon_that_the_camera_is_gone() {
        let mut live = open(Kind::StopsAtOnce, Ways::All).await;
        let start = Instant::now();
        assert!(matches!(live.next().await, Err(Error::Timeout(_))));
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    }

    #[tokio::test]
    async fn leaves_the_relay_for_a_direct_way_found_later() {
        let mut live = open(Kind::DirectLater, Ways::All).await;
        let mut first = None;
        let all = async {
            while live.route() != Some(Route::Direct) {
                live.next().await.unwrap();
                first = first.or(live.route());
            }
        };
        timeout(Duration::from_secs(20), all).await.unwrap();
        assert_eq!((first, live.lost()), (Some(Route::Relay), 0));
        live.next().await.unwrap();
        live.close().await;
    }

    #[tokio::test]
    async fn stays_in_the_local_network_if_told_to() {
        // The one simulated is here.
        watch(Kind::Direct, Ways::OnlyLocal, Route::Direct).await;
        let (signal, key) = reach(Kind::Relayed).await;
        let camera = Camera::fake();
        let live = Live::start(signal, &camera, key, Quality::Best, Ways::OnlyLocal).await;
        assert!(matches!(live.err(), Some(Error::Timeout(_))), "the relay is not to be used");
        assert!(is_local("192.168.1.2".parse().unwrap()));
        assert!(!is_local("203.0.113.5".parse().unwrap()));
    }

    #[tokio::test]
    async fn describes_no_way_from_outside_if_only_local() {
        let relay = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let turn = Turn {
            server: v4(&relay),
            socket: relay,
            user: String::new(),
            realm: vec![],
            nonce: vec![],
            key: vec![],
            relayed: "203.0.113.7:7".parse().unwrap(),
            mapped: Some("203.0.113.8:8".parse().unwrap()),
            channels: vec![],
        };
        let told = |ways| describe(&turn, &("a".into(), "b".into()), ways).unwrap();
        assert!(!told(Ways::OnlyLocal).contains("203.0.113"));
        assert!(told(Ways::OnlyLocal).contains("typ host"));
        assert!(told(Ways::All).contains("203.0.113.7") && told(Ways::All).contains("srflx"));
    }

    #[tokio::test]
    async fn stays_with_the_relay_if_told_to() {
        watch(Kind::Direct, Ways::OnlyRelay, Route::Relay).await;
    }
}
