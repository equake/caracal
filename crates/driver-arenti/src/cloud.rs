//! The cameras of an account, from anywhere: each one is a channel.

use std::sync::{Arc, Mutex as Lock};
use std::time::Duration;

use async_trait::async_trait;
use nvr_device as dev;
use nvr_meari::{Account, Camera, Codec, Error, Live, Login, Packet, Quality, Ways};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, sleep_until, timeout};

use crate::card::Reader;
use crate::events;

/// Where the accounts that do not tell were made: those saved before it was asked.
const COUNTRY: &str = "BR";
const OPENING: Duration = Duration::from_secs(40);
const CLOSING: Duration = Duration::from_secs(3);
/// The cameras stop sending about 118 s after the start, with no warning. Another session takes
/// over before that.
const RENEW: Duration = Duration::from_secs(95);
const RENEW_AGAIN: Duration = Duration::from_secs(5);
/// Some sessions never bring pictures, while another made at once does. A good one brings them
/// in about 2 s, or 4 by the relay, so after this another is tried beside it.
const HURRY: Duration = Duration::from_secs(5);
const TRIES: usize = 3;
/// A session outlives who watched it by this much, for who comes back or wants another size.
const LINGER: Duration = Duration::from_secs(3);
const LOOK_AROUND: Duration = Duration::from_millis(50);
/// The cameras seen so far change the size in 0.4 s at most.
const CHANGE: Duration = Duration::from_secs(3);
/// For who wants the other size to go, before being given what there is.
const HOLD: Duration = Duration::from_secs(2);
/// Packets that may wait for a viewer: some seconds of them.
const WAITING: usize = 256;

/// The one in use, as each login ends the one before.
#[derive(Default)]
pub struct Accounts(Mutex<Option<(dev::Account, Arc<Account>)>>);

impl Accounts {
    /// The session in use, if there is one.
    pub async fn current(&self, login: &dev::Account) -> Option<Arc<Account>> {
        let last = self.0.lock().await;
        last.as_ref().filter(|(known, _)| same(known, login)).map(|(_, account)| account.clone())
    }

    pub async fn connect(self: &Arc<Self>, login: &dev::Account) -> dev::Result<Cloud> {
        let start = Instant::now();
        let mut last = self.0.lock().await;
        if let Some((known, account)) = &*last
            && same(known, login)
        {
            match account.cameras().await {
                Ok(cameras) => {
                    log::debug!("the same session, in {:.1?}", start.elapsed());
                    return Ok(self.cloud(login, account.clone(), cameras));
                }
                Err(e @ (Error::Io(_) | Error::Timeout(_))) => return Err(convert(e)),
                Err(e) => log::debug!("the session of the account is over: {e}"),
            }
        }
        *last = None;
        let country = if login.country.is_empty() { COUNTRY } else { &login.country };
        let prefix = nvr_meari::prefix(country)
            .ok_or_else(|| dev::Error::Protocol(format!("there is no country {country}")))?;
        let login_there = Login {
            email: login.credentials.username.trim().into(),
            password: login.credentials.password.clone(),
            country: country.into(),
            prefix: prefix.into(),
        };
        let account = Arc::new(Account::open(&login_there).await.map_err(convert)?);
        let cameras = account.cameras().await.map_err(convert)?;
        log::debug!("a new session, with {} cameras, in {:.1?}", cameras.len(), start.elapsed());
        *last = Some((login.clone(), account.clone()));
        Ok(self.cloud(login, account, cameras))
    }

    fn cloud(
        self: &Arc<Self>,
        login: &dev::Account,
        account: Arc<Account>,
        cameras: Vec<Camera>,
    ) -> Cloud {
        Cloud::new(self.clone(), login.clone(), account, cameras)
    }
}

/// Whether it is the same account, whatever the camera.
fn same(one: &dev::Account, other: &dev::Account) -> bool {
    (&one.credentials, &one.country) == (&other.credentials, &other.country)
}

pub struct Cloud {
    info: dev::DeviceInfo,
    accounts: Arc<Accounts>,
    login: dev::Account,
    account: Arc<Account>,
    cameras: Vec<Camera>,
    cards: Vec<Reader>,
    /// To the session of each camera, while there is one.
    sessions: Vec<Lock<Option<mpsc::UnboundedSender<Viewer>>>>,
}

impl Cloud {
    fn new(
        accounts: Arc<Accounts>,
        login: dev::Account,
        account: Arc<Account>,
        cameras: Vec<Camera>,
    ) -> Self {
        let channel = |(i, camera): (usize, &Camera)| dev::Channel {
            id: dev::ChannelId(i as u16),
            name: if camera.name.is_empty() { format!("CH{}", i + 1) } else { camera.name.clone() },
            model: Some(camera.model.clone()).filter(|m| !m.is_empty()),
            moves: None,
            presets: vec![],
        };
        let info = dev::DeviceInfo {
            model: "Arenti".into(),
            channels: cameras.iter().enumerate().map(channel).collect(),
            cloud_id: None,
            cloud_via: None,
        };
        let sessions = cameras.iter().map(|_| Lock::default()).collect();
        let cards = cameras.iter().map(|c| Reader::new(account.clone(), c.clone())).collect();
        Self { info, accounts, login, account, cameras, cards, sessions }
    }

    pub fn card(&self, channel: dev::ChannelId) -> dev::Result<&Reader> {
        self.cards.get(usize::from(channel.0)).ok_or(dev::Error::NoCamera)
    }

    /// What happens in all the cameras, or in one.
    pub async fn follow(
        &self,
        only: Option<dev::ChannelId>,
    ) -> dev::Result<Box<dyn dev::EventStream>> {
        let mut all: Vec<_> = self.info.channels.iter().map(|c| c.id).zip(&self.cameras).collect();
        all.retain(|(id, _)| only.is_none_or(|o| o == *id));
        let cameras = all.into_iter().map(|(id, camera)| (id, camera.clone())).collect();
        let source =
            events::Cloud::new(self.accounts.clone(), self.login.clone(), self.account.clone());
        Ok(Box::new(events::Stream::open(source, cameras).await?))
    }

    /// The channel of a camera by its name, or of the only one there is.
    pub fn find(&self, camera: &str) -> dev::Result<dev::ChannelId> {
        let names = self.cameras.iter().map(|c| c.name.as_str());
        find(names, camera).map(dev::ChannelId)
    }
}

fn find<'a>(names: impl Iterator<Item = &'a str> + Clone, wanted: &str) -> dev::Result<u16> {
    let same = |name: &str| name.trim().to_lowercase() == wanted.trim().to_lowercase();
    let mut fitting = names.clone().enumerate().filter(|(_, n)| wanted.is_empty() || same(n));
    match (fitting.next(), fitting.next()) {
        (Some((i, _)), None) => Ok(i as u16),
        (None, _) if wanted.is_empty() => Err(dev::Error::NotInCloud),
        // The names are shown to the user, who can then type the right one.
        (found, _) => {
            let all = names.collect::<Vec<_>>().join(", ");
            let why = if found.is_some() { "more than one camera" } else { "no such camera" };
            Err(dev::Error::Protocol(format!("{why} in the account, which has: {all}")))
        }
    }
}

impl dev::Device for Cloud {
    fn info(&self) -> &dev::DeviceInfo {
        &self.info
    }

    fn live(&self) -> Option<&dyn dev::Live> {
        Some(self)
    }

    fn events(&self) -> Option<&dyn dev::Events> {
        Some(self)
    }

    fn recordings(&self) -> Option<&dyn dev::Recordings> {
        Some(self)
    }
}

#[async_trait]
impl dev::Events for Cloud {
    async fn open(&self) -> dev::Result<Box<dyn dev::EventStream>> {
        self.follow(None).await
    }
}

#[async_trait]
impl dev::Recordings for Cloud {
    async fn days(&self, channel: dev::ChannelId, year: u16, month: u8) -> dev::Result<Vec<u8>> {
        self.card(channel)?.days(year, month, Ways::All).await
    }

    async fn find(
        &self,
        channel: dev::ChannelId,
        from: dev::DateTime,
        to: dev::DateTime,
    ) -> dev::Result<Vec<dev::Recording>> {
        self.card(channel)?.find(from, to, Ways::All).await
    }

    async fn play(
        &self,
        channel: dev::ChannelId,
        recording: &dev::Recording,
        from: dev::DateTime,
    ) -> dev::Result<Box<dyn dev::MediaStream>> {
        self.card(channel)?.play(recording, from, Ways::All).await
    }

    async fn noticed(
        &self,
        channel: dev::ChannelId,
        from: dev::DateTime,
        to: dev::DateTime,
    ) -> dev::Result<Vec<dev::Moment>> {
        let camera = self.cameras.get(usize::from(channel.0)).ok_or(dev::Error::NoCamera)?;
        events::between(&self.account, camera, from, to).await
    }

    fn one_at_a_time(&self, _: dev::ChannelId) -> bool {
        true
    }
}

#[async_trait]
impl dev::Live for Cloud {
    async fn open(
        &self,
        channel: dev::ChannelId,
        stream: dev::StreamKind,
    ) -> dev::Result<Box<dyn dev::MediaStream>> {
        let i = usize::from(channel.0);
        let camera = self.cameras.get(i).ok_or(dev::Error::NoCamera)?;
        let quality = match stream {
            dev::StreamKind::Main => Quality::Best,
            dev::StreamKind::Sub => Quality::Smallest,
        };
        log::debug!("channel {}: opening the {stream:?} pictures", channel.0);
        loop {
            let (to, mut packets) = mpsc::channel(WAITING);
            let viewer = Viewer { quality, to, started: false };
            {
                let mut session = self.sessions[i].lock().expect("nobody panics with it");
                let left = match &*session {
                    Some(session) => session.send(viewer).err().map(|e| e.0),
                    None => Some(viewer),
                };
                if let Some(viewer) = left {
                    let (viewers, new) = mpsc::unbounded_channel();
                    let _ = viewers.send(viewer);
                    *session = Some(viewers);
                    let (account, camera) = (self.account.clone(), camera.clone());
                    let open = move |quality| {
                        let (account, camera) = (account.clone(), camera.clone());
                        async move {
                            timeout(OPENING, Live::open(&account, &camera, quality, Ways::All))
                                .await
                                .map_err(|_| Error::Timeout("connecting to the camera"))?
                        }
                    };
                    tokio::spawn(serve(open, new, channel.0));
                }
            }
            // Nothing at all if the session was just ending.
            if let Some(first) = packets.recv().await {
                return Ok(Box::new(Stream(Some(first?), packets)));
            }
        }
    }
}

/// Someone who watches a camera.
struct Viewer {
    quality: Quality,
    to: mpsc::Sender<dev::Result<dev::MediaPacket>>,
    /// Whether it had a keyframe that what comes now follows.
    started: bool,
}

/// What [`serve`] needs of a [`Live`].
trait Source: Send + 'static {
    /// May be dropped halfway and called again.
    fn next(&mut self) -> impl Future<Output = Result<Packet, Error>> + Send;
    /// Asks for pictures of this size, from a keyframe on, once the last change is done.
    fn choose(&mut self, quality: Quality) -> Result<(), Error>;
    /// The size of the last packet.
    fn showing(&self) -> Quality;
    fn close(self) -> impl Future<Output = ()> + Send;
}

impl Source for Live {
    fn next(&mut self) -> impl Future<Output = Result<Packet, Error>> + Send {
        Live::next(self)
    }

    fn choose(&mut self, quality: Quality) -> Result<(), Error> {
        Live::choose(self, quality)
    }

    fn showing(&self) -> Quality {
        Live::showing(self)
    }

    fn close(self) -> impl Future<Output = ()> + Send {
        Live::close(self)
    }
}

/// With the first packet that can be shown, so that nothing is seen of the change. `None` if
/// nobody wants it any more, and then the camera is told.
async fn ready<S: Source>(
    open: impl Future<Output = Result<S, Error>>,
    mut wanted: watch::Receiver<()>,
) -> Option<Result<(S, Packet), Error>> {
    let mut live = tokio::select! {
        live = open => match live {
            Ok(live) => live,
            Err(e) => return Some(Err(e)),
        },
        _ = wanted.changed() => return None,
    };
    loop {
        let packet = tokio::select! {
            packet = live.next() => packet,
            _ = wanted.changed() => {
                close(live).await;
                return None;
            }
        };
        match packet {
            Ok(packet @ Packet::Video { keyframe: true, .. }) => return Some(Ok((live, packet))),
            Ok(_) => {}
            Err(e) => {
                close(live).await;
                return Some(Err(e));
            }
        }
    }
}

/// The first session to bring pictures, of a few if the first ones do not. May be dropped.
async fn first<S, F>(open: &(impl Fn() -> F + Sync), channel: u16) -> Result<(S, Packet), Error>
where
    S: Source,
    F: Future<Output = Result<S, Error>> + Send + 'static,
{
    // The others end when this is dropped.
    let (_wanted, still) = watch::channel(());
    let (to, mut done) = mpsc::channel::<Result<(S, Packet), Error>>(TRIES);
    let (mut tries, mut going) = (0, 0);
    loop {
        if tries < TRIES {
            tries += 1;
            going += 1;
            let (attempt, to) = (ready(open(), still.clone()), to.clone());
            tokio::spawn(async move {
                let Some(result) = attempt.await else { return };
                if let Err(mpsc::error::SendError(Ok((live, _)))) = to.send(result).await {
                    close(live).await;
                }
            });
        }
        let result = tokio::select! {
            result = done.recv() => result.expect("we hold a sender"),
            () = sleep(HURRY), if tries < TRIES => {
                log::debug!("channel {channel}: no pictures yet, trying another session too");
                continue;
            }
        };
        going -= 1;
        match result {
            Ok(found) => {
                // Another may have come at the same time.
                done.close();
                while let Ok(other) = done.try_recv() {
                    if let Ok((live, _)) = other {
                        tokio::spawn(close(live));
                    }
                }
                return Ok(found);
            }
            // Only these may go better the next time.
            Err(e @ (Error::Io(_) | Error::Timeout(_))) if going > 0 || tries < TRIES => {
                log::debug!("channel {channel}: a session failed: {e}");
            }
            Err(e) => return Err(e),
        }
    }
}

async fn close(live: impl Source) {
    let _ = timeout(CLOSING, live.close()).await;
}

/// Who watches a camera, and what they want.
struct Viewers {
    all: Vec<Viewer>,
    new: mpsc::UnboundedReceiver<Viewer>,
    /// Nobody else can come.
    last: bool,
    /// Since when nobody watches.
    alone: Option<Instant>,
    /// Kept when nobody watches, as they may come back.
    wanted: Quality,
    /// When what they want changed.
    since: Instant,
}

impl Viewers {
    fn add(&mut self, viewer: Option<Viewer>) {
        match viewer {
            Some(viewer) => self.all.push(viewer),
            None => self.last = true,
        }
        self.look_around();
    }

    /// The largest wins: there is one size at a time.
    fn look_around(&mut self) {
        self.all.retain(|v| !v.to.is_closed());
        if self.all.is_empty() {
            self.alone.get_or_insert_with(Instant::now);
            return;
        }
        self.alone = None;
        let best = self.all.iter().any(|v| v.quality == Quality::Best);
        let wanted = if best { Quality::Best } else { Quality::Smallest };
        if wanted != self.wanted {
            (self.wanted, self.since) = (wanted, Instant::now());
        }
    }

    fn gone(&self) -> bool {
        self.alone.is_some_and(|since| self.last || since.elapsed() >= LINGER)
    }

    /// Nobody waits for the others: who falls behind goes on from a later keyframe.
    fn give(&mut self, packet: Packet, showing: Quality) {
        let keyframe = matches!(packet, Packet::Video { keyframe: true, .. });
        let held = self.since.elapsed() < HOLD;
        let packet = media(packet, None);
        for viewer in &mut self.all {
            // The size does not change under who is about to leave.
            let suits = viewer.quality == showing || (showing == self.wanted && !held);
            viewer.started = suits && (viewer.started || keyframe);
            if viewer.started {
                viewer.started = viewer.to.try_send(Ok(packet.clone())).is_ok();
            }
        }
    }

    async fn fail(self, error: Error) {
        // Not all errors can be copied.
        let mut error = Some(convert(error));
        for viewer in self.all {
            let error = error.take().unwrap_or(dev::Error::Timeout("waiting for pictures"));
            let _ = timeout(CLOSING, viewer.to.send(Err(error))).await;
        }
    }
}

/// The one session with a camera, for all who watch it. On its own, so that the camera is told
/// when nobody does any more.
async fn serve<S, F>(
    open: impl Fn(Quality) -> F + Clone + Send + Sync + 'static,
    new: mpsc::UnboundedReceiver<Viewer>,
    channel: u16,
) where
    S: Source,
    F: Future<Output = Result<S, Error>> + Send + 'static,
{
    let mut viewers = Viewers {
        all: vec![],
        new,
        last: false,
        alone: None,
        wanted: Quality::Smallest,
        since: Instant::now(),
    };
    let viewer = viewers.new.recv().await;
    viewers.add(viewer);
    let mut look = interval(LOOK_AROUND);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let begin = |quality| {
        let open = open.clone();
        tokio::spawn(async move { first(&|| open(quality), channel).await })
    };

    let mut coming: Option<JoinHandle<Result<(S, Packet), Error>>> = Some(begin(viewers.wanted));
    let mut live: Option<S> = None;
    // Why the last one ended, while the next is still coming.
    let mut ended = None;
    let (mut start, mut renew) = (Instant::now(), Instant::now());
    // What was asked of the one in use, and when.
    let mut asked = (viewers.wanted, Instant::now());
    let error = loop {
        let packet = tokio::select! {
            packet = async { live.as_mut().expect("checked").next().await }, if live.is_some() => {
                packet
            }
            viewer = viewers.new.recv(), if !viewers.last => {
                viewers.add(viewer);
                // At once, and not only from the next keyframe on.
                if let Some(live) = &mut live
                    && !viewers.last
                    && asked.0 == viewers.wanted
                    && live.showing() == asked.0
                {
                    let _ = live.choose(asked.0);
                }
                follow(&mut live, &viewers, &mut asked);
                continue;
            }
            _ = look.tick() => {
                viewers.look_around();
                if viewers.gone() {
                    break None;
                }
                follow(&mut live, &viewers, &mut asked);
                let stuck = live.as_ref().is_some_and(|l| l.showing() != asked.0);
                if stuck && asked.1.elapsed() > CHANGE && coming.is_none() {
                    log::debug!("channel {channel}: the size did not change, trying another session");
                    asked.1 = Instant::now();
                    renew = Instant::now();
                }
                continue;
            }
            () = sleep_until(renew), if coming.is_none() => {
                coming = Some(begin(viewers.wanted));
                continue;
            }
            next = async { coming.as_mut().expect("checked").await }, if coming.is_some() => {
                coming = None;
                match next {
                    Ok(Ok((next, packet))) => {
                        asked = (next.showing(), Instant::now());
                        if let Some(before) = live.replace(next) {
                            log::debug!("channel {channel}: the next session took over");
                            tokio::spawn(close(before));
                        }
                        // What comes now does not follow what came before.
                        viewers.all.iter_mut().for_each(|v| v.started = false);
                        start = Instant::now();
                        renew = start + RENEW;
                        ended = None;
                        Ok(packet)
                    }
                    failed => {
                        let e = match failed {
                            Ok(Err(e)) => e,
                            _ => Error::Protocol("the session broke"),
                        };
                        if live.is_none() {
                            break Some(ended.take().unwrap_or(e));
                        }
                        log::debug!("channel {channel}: no next session: {e}");
                        renew = Instant::now() + RENEW_AGAIN;
                        continue;
                    }
                }
            }
        };
        match packet {
            Ok(packet) => {
                let showing = live.as_ref().expect("it came from there").showing();
                viewers.give(packet, showing);
                follow(&mut live, &viewers, &mut asked);
            }
            Err(e) => {
                log::warn!(
                    "channel {channel} of the account was cut after {:.0?}: {e}",
                    start.elapsed()
                );
                if let Some(live) = live.take() {
                    tokio::spawn(close(live));
                }
                if coming.is_none() {
                    break Some(e);
                }
                ended = Some(e);
            }
        }
    };
    // Who comes from now on begins another.
    viewers.new.close();
    if let Some(error) = error {
        viewers.fail(error).await;
    }
    if let Some(live) = live {
        close(live).await;
    }
    if let Some(coming) = coming {
        // Ends what it began, unless it is already done.
        coming.abort();
        if let Ok(Ok((next, _))) = coming.await {
            close(next).await;
        }
    }
}

/// Asks for another size if they want one, but not in the middle of another change.
fn follow(live: &mut Option<impl Source>, viewers: &Viewers, asked: &mut (Quality, Instant)) {
    if let Some(live) = live
        && viewers.alone.is_none()
        && live.showing() == asked.0
        && viewers.wanted != asked.0
        && live.choose(viewers.wanted).is_ok()
    {
        *asked = (viewers.wanted, Instant::now());
    }
}

/// With the first packet.
struct Stream(Option<dev::MediaPacket>, mpsc::Receiver<dev::Result<dev::MediaPacket>>);

#[async_trait]
impl dev::MediaStream for Stream {
    async fn next(&mut self) -> dev::Result<Option<dev::MediaPacket>> {
        match self.0.take() {
            Some(first) => Ok(Some(first)),
            None => self.1.recv().await.transpose(),
        }
    }

    fn by_cloud(&self) -> bool {
        true
    }
}

pub fn media(packet: Packet, at: Option<dev::DateTime>) -> dev::MediaPacket {
    match packet {
        Packet::Video { codec, keyframe, data, .. } => dev::MediaPacket::Video(dev::VideoPacket {
            codec: match codec {
                Codec::H264 => dev::VideoCodec::H264,
                Codec::H265 => dev::VideoCodec::H265,
            },
            keyframe,
            data: data.into(),
            fps: None,
            at,
        }),
        Packet::Audio { data } => dev::MediaPacket::Audio(dev::AudioPacket {
            codec: dev::AudioCodec::PcmMulaw,
            sample_rate: 8000,
            data: data.into(),
        }),
    }
}

pub fn convert(error: Error) -> dev::Error {
    match error {
        // The others are not about what was typed.
        Error::Refused(why) if why.contains("(1017)") || why.contains("(1018)") => dev::Error::Auth,
        Error::Offline(_) => dev::Error::CameraOffline,
        Error::Timeout(what) => dev::Error::Timeout(what),
        Error::Io(e) => dev::Error::Io(e),
        other => dev::Error::Protocol(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    /// Sends a picture each 100 ms, with the number of the session and the size in it, and stops
    /// after some time.
    struct Fake {
        number: u32,
        count: u32,
        /// When the next picture comes, as asking may be interrupted.
        due: Instant,
        end: Instant,
        closed: Arc<AtomicU32>,
        showing: Quality,
        /// And when it does as told.
        next: Option<(Quality, Instant)>,
        deaf: bool,
    }

    impl Fake {
        fn new(number: u32, lasts: Duration, closed: &Arc<AtomicU32>) -> Self {
            let (end, closed) = (Instant::now() + lasts, closed.clone());
            let showing = Quality::Smallest;
            let due = Instant::now();
            Self { number, count: 0, due, end, closed, showing, next: None, deaf: false }
        }
    }

    impl Source for Fake {
        async fn next(&mut self) -> Result<Packet, Error> {
            sleep_until(self.due).await;
            self.due = Instant::now() + Duration::from_millis(100);
            if Instant::now() > self.end {
                return Err(Error::Timeout("waiting for more pictures"));
            }
            self.count += 1;
            if let Some((quality, _)) = self.next.take_if(|(_, at)| *at <= Instant::now()) {
                // From a keyframe on.
                (self.showing, self.count) = (quality, 25);
            }
            let data = vec![self.number as u8, u8::from(self.showing == Quality::Best)];
            // Starts in the middle, as a camera that others watch.
            Ok(Packet::Video { codec: Codec::H264, keyframe: self.count % 20 == 5, time: 0, data })
        }

        fn choose(&mut self, quality: Quality) -> Result<(), Error> {
            assert!(self.next.is_none_or(|(next, _)| next == quality), "in the middle of another");
            if !self.deaf {
                self.next = Some((quality, Instant::now() + Duration::from_millis(250)));
            }
            Ok(())
        }

        fn showing(&self) -> Quality {
            self.showing
        }

        async fn close(self) {
            self.closed.fetch_add(1, Ordering::Relaxed);
        }
    }

    type Packets = mpsc::Receiver<dev::Result<dev::MediaPacket>>;

    /// A served camera whose sessions are made by this, from their number.
    struct Served {
        viewers: mpsc::UnboundedSender<Viewer>,
        opened: Arc<AtomicU32>,
        closed: Arc<AtomicU32>,
        task: JoinHandle<()>,
    }

    impl Served {
        fn new(make: impl Fn(u32) -> Option<Fake> + Clone + Send + Sync + 'static) -> Self {
            let (opened, closed) = <(Arc<AtomicU32>, Arc<AtomicU32>)>::default();
            let (count, all_closed) = (opened.clone(), closed.clone());
            let open = move |quality| {
                let number = count.fetch_add(1, Ordering::Relaxed);
                let fake = make(number).map(|fake| Fake {
                    showing: quality,
                    closed: all_closed.clone(),
                    ..fake
                });
                async move {
                    sleep(Duration::from_secs(1)).await;
                    fake.ok_or(Error::Timeout("waiting for the camera to answer"))
                }
            };
            let (viewers, new) = mpsc::unbounded_channel();
            Self { viewers, opened, closed, task: tokio::spawn(serve(open, new, 0)) }
        }

        fn watch(&self, quality: Quality) -> Packets {
            let (to, packets) = mpsc::channel(WAITING);
            assert!(self.viewers.send(Viewer { quality, to, started: false }).is_ok());
            packets
        }

        fn opened(&self) -> u32 {
            self.opened.load(Ordering::Relaxed)
        }

        /// Once nobody watches: every session that came to be is closed.
        async fn end(self, failed: u32) {
            self.task.await.unwrap();
            tokio::task::yield_now().await;
            let opened = self.opened.load(Ordering::Relaxed);
            assert_eq!(self.closed.load(Ordering::Relaxed), opened - failed);
        }
    }

    /// The session, whether it is large, and whether it is a keyframe.
    async fn picture(packets: &mut Packets) -> (u8, bool, bool) {
        match timeout(Duration::from_secs(20), packets.recv()).await {
            Ok(Some(Ok(dev::MediaPacket::Video(p)))) => (p.data[0], p.data[1] == 1, p.keyframe),
            other => panic!("no picture: {other:?}"),
        }
    }

    fn lasting(seconds: u64) -> impl Fn(u32) -> Option<Fake> + Clone + Send + Sync + 'static {
        move |number| Some(Fake::new(number, Duration::from_secs(seconds), &Arc::default()))
    }

    #[tokio::test(start_paused = true)]
    async fn the_next_session_takes_over_before_the_end() {
        let served = Served::new(|number| {
            // One in the way fails.
            lasting(118)(number).filter(|_| number != 2)
        });
        let mut packets = served.watch(Quality::Smallest);
        let (mut before, _, keyframe) = picture(&mut packets).await;
        assert!(keyframe);
        let (start, mut last) = (Instant::now(), Instant::now());
        while start.elapsed() < Duration::from_secs(600) {
            let (number, _, keyframe) = picture(&mut packets).await;
            assert!(last.elapsed() < Duration::from_millis(300), "a pause");
            last = Instant::now();
            assert!(number == before || keyframe);
            before = number;
        }
        assert!(before >= 6);
        drop(packets);
        served.end(1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn changes_the_size_without_another_session() {
        let served = Served::new(lasting(118));
        let mut small = served.watch(Quality::Smallest);
        assert!(!picture(&mut small).await.1);

        let start = Instant::now();
        let mut large = served.watch(Quality::Best);
        assert_eq!(picture(&mut large).await, (0, true, true));
        assert!(start.elapsed() < Duration::from_millis(500), "{:?}", start.elapsed());
        // The small one goes on until then, and does not change by itself.
        while let Ok(Ok(dev::MediaPacket::Video(p))) = small.try_recv() {
            assert_eq!(p.data[1], 0);
        }
        drop(small);

        // Back again, with a moment when nobody watches.
        drop(large);
        sleep(Duration::from_secs(1)).await;
        let start = Instant::now();
        let mut small = served.watch(Quality::Smallest);
        assert_eq!(picture(&mut small).await, (0, false, true));
        assert!(start.elapsed() < Duration::from_millis(500), "{:?}", start.elapsed());

        // Another who wants the same does not wait for the next keyframe, 2 s apart.
        sleep(Duration::from_millis(300)).await;
        let start = Instant::now();
        let mut other = served.watch(Quality::Smallest);
        assert_eq!(picture(&mut other).await, (0, false, true));
        assert!(start.elapsed() < Duration::from_millis(500), "{:?}", start.elapsed());
        assert_eq!(served.opened(), 1);
        drop((small, other));
        served.end(0).await;
    }

    #[tokio::test(start_paused = true)]
    async fn clicking_fast_ends_with_the_right_size() {
        let served = Served::new(lasting(118));
        let mut small = served.watch(Quality::Smallest);
        picture(&mut small).await;
        for _ in 0..5 {
            let large = served.watch(Quality::Best);
            sleep(Duration::from_millis(70)).await;
            drop(large);
            sleep(Duration::from_millis(70)).await;
        }
        let mut large = served.watch(Quality::Best);
        for _ in 0..30 {
            assert!(picture(&mut large).await.1);
        }
        // Who stays with the small size is not left without pictures.
        while !picture(&mut small).await.1 {}
        assert_eq!(served.opened(), 1);
        drop((small, large));
        served.end(0).await;
    }

    #[tokio::test(start_paused = true)]
    async fn makes_another_session_if_the_size_does_not_change() {
        let served = Served::new(|number| Some(Fake { deaf: true, ..lasting(118)(number)? }));
        let mut small = served.watch(Quality::Smallest);
        picture(&mut small).await;
        let mut large = served.watch(Quality::Best);
        assert_eq!(picture(&mut large).await, (1, true, true));
        drop((small, large));
        served.end(0).await;
    }

    #[tokio::test(start_paused = true)]
    async fn tells_all_who_watch_of_the_end() {
        let served = Served::new(|number| lasting(10)(number).filter(|_| number == 0));
        let mut both = [served.watch(Quality::Smallest), served.watch(Quality::Smallest)];
        for packets in &mut both {
            loop {
                match packets.recv().await {
                    Some(Ok(_)) => {}
                    Some(Err(e)) => break assert!(matches!(e, dev::Error::Timeout(_))),
                    None => panic!("not told"),
                }
            }
        }
        served.end(0).await;
    }

    /// Sessions that bring pictures, or not, in this order.
    fn sessions(
        good: &'static [bool],
        closed: &Arc<AtomicU32>,
    ) -> impl Fn() -> std::pin::Pin<Box<dyn Future<Output = Result<Fake, Error>> + Send>> + Sync
    {
        let (count, closed) = (AtomicU32::new(0), closed.clone());
        move || {
            let (number, closed) = (count.fetch_add(1, Ordering::Relaxed), closed.clone());
            Box::pin(async move {
                if !good[number as usize] {
                    // Not even a frame that cannot be shown.
                    sleep(Duration::from_secs(12)).await;
                    return Err(Error::Timeout("waiting for the camera to send anything"));
                }
                Ok(Fake::new(number, Duration::from_secs(3600), &closed))
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_wait_for_a_session_without_pictures() {
        let closed = Arc::new(AtomicU32::new(0));
        let start = Instant::now();
        let open = sessions(&[false, false, true], &closed);
        let Ok((live, _)) = first(&open, 0).await else { panic!("no pictures") };
        assert_eq!(live.number, 2);
        assert!(start.elapsed() < Duration::from_secs(12), "{:?}", start.elapsed());

        let Err(e) = first(&sessions(&[false; TRIES], &closed), 0).await else { panic!() };
        assert!(matches!(e, Error::Timeout(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn the_camera_is_told_if_nobody_waits_any_more() {
        let closed = Arc::new(AtomicU32::new(0));
        let open = sessions(&[true], &closed);
        // The first picture that can be shown comes later than this.
        assert!(timeout(Duration::from_millis(250), first(&open, 0)).await.is_err());
        sleep(Duration::from_secs(1)).await;
        assert_eq!(closed.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn a_refusal_is_not_tried_again() {
        let count = Arc::new(AtomicU32::new(0));
        let open = || {
            count.fetch_add(1, Ordering::Relaxed);
            async { Err::<Fake, _>(Error::Refused("wrong password (1017)".into())) }
        };
        assert!(matches!(first(&open, 0).await, Err(Error::Refused(_))));
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn finds_a_camera_by_its_name() {
        let found = |names: &[&str], wanted| find(names.iter().copied(), wanted);
        assert_eq!(found(&["Garage", "Street "], "street").unwrap(), 1);
        assert_eq!(found(&["Garage"], "").unwrap(), 0);
        assert!(matches!(found(&[], ""), Err(dev::Error::NotInCloud)));
        for (names, wanted) in
            [(&["Garage", "Street"][..], ""), (&["Garage", "garage"], "Garage"), (&["Garage"], "x")]
        {
            let e = found(names, wanted).unwrap_err().to_string();
            assert!(e.contains("Garage") && !e.contains("\n"), "{e}");
        }
    }

    #[test]
    fn tells_a_wrong_password_from_other_refusals() {
        let refused = |why: &str| convert(Error::Refused(why.into()));
        assert!(matches!(refused("wrong password (1017)"), dev::Error::Auth));
        assert!(matches!(refused("too many attempts (1099)"), dev::Error::Protocol(_)));
        assert!(matches!(convert(Error::Offline("offline".into())), dev::Error::CameraOffline));
    }
}
