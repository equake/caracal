//! A camera with an address and an account: at its address whenever it answers there, and by
//! the account otherwise. At home no pictures go out to the internet: neither the live ones
//! nor the recorded. Those need an introduction by the account, and the events come by it.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nvr_device as dev;
use nvr_meari::Ways as Reach;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, sleep, timeout};

use crate::cloud::{Accounts, Cloud};
use crate::{Home, Stream, Streams, info};

/// On the local network a camera answers at once, and from elsewhere it does not.
const LOCAL_TIMEOUT: Duration = Duration::from_secs(3);
/// To tell its streams, once it answered. It may be something else at the same address.
const TELL_TIMEOUT: Duration = Duration::from_secs(10);
const PICTURE_TIMEOUT: Duration = Duration::from_secs(10);

/// How often to look for the camera at its address.
struct Pace {
    /// While its pictures come by the account.
    look: Duration,
    /// If what answers there is not the camera. The login is not to be sent to it all the time.
    look_at_other: Duration,
    /// Who opens another stream does not look again, if someone just did.
    still_away: Duration,
}

const PACE: Pace = Pace {
    look: Duration::from_secs(20),
    look_at_other: Duration::from_secs(300),
    still_away: Duration::from_secs(30),
};

/// The camera by the account.
#[async_trait]
pub trait Away: Send + Sync + 'static {
    /// Whether it is there.
    async fn check(&self) -> dev::Result<()>;
    async fn open(&self, stream: dev::StreamKind) -> dev::Result<Box<dyn dev::MediaStream>>;
    async fn events(&self) -> dev::Result<Box<dyn dev::EventStream>>;
    async fn days(&self, year: u16, month: u8, reach: Reach) -> dev::Result<Vec<u8>>;
    async fn find(
        &self,
        from: dev::DateTime,
        to: dev::DateTime,
        reach: Reach,
    ) -> dev::Result<Vec<dev::Recording>>;
    async fn play(
        &self,
        recording: &dev::Recording,
        from: dev::DateTime,
        reach: Reach,
    ) -> dev::Result<Box<dyn dev::MediaStream>>;
    async fn noticed(
        &self,
        from: dev::DateTime,
        to: dev::DateTime,
    ) -> dev::Result<Vec<dev::Moment>>;
}

pub struct OfAccount {
    accounts: Arc<Accounts>,
    login: dev::Account,
    /// Once it was needed.
    cloud: Mutex<Option<(Arc<Cloud>, dev::ChannelId)>>,
}

impl OfAccount {
    pub fn new(accounts: Arc<Accounts>, login: dev::Account) -> Self {
        Self { accounts, login, cloud: Mutex::default() }
    }

    async fn camera(&self) -> dev::Result<(Arc<Cloud>, dev::ChannelId)> {
        let mut known = self.cloud.lock().await;
        if let Some(known) = &*known {
            return Ok(known.clone());
        }
        let cloud = self.accounts.connect(&self.login).await?;
        let channel = cloud.find(&self.login.camera)?;
        Ok(known.insert((Arc::new(cloud), channel)).clone())
    }

    /// The session of the account may be over: the next time it is checked.
    async fn checked<T>(&self, cloud: &Arc<Cloud>, result: dev::Result<T>) -> dev::Result<T> {
        if result.is_err() {
            self.cloud.lock().await.take_if(|(c, _)| Arc::ptr_eq(c, cloud));
        }
        result
    }
}

#[async_trait]
impl Away for OfAccount {
    async fn check(&self) -> dev::Result<()> {
        self.camera().await.map(drop)
    }

    async fn open(&self, stream: dev::StreamKind) -> dev::Result<Box<dyn dev::MediaStream>> {
        let (cloud, channel) = self.camera().await?;
        let opened = dev::Live::open(&*cloud, channel, stream).await;
        self.checked(&cloud, opened).await
    }

    async fn events(&self) -> dev::Result<Box<dyn dev::EventStream>> {
        let (cloud, channel) = self.camera().await?;
        let opened = cloud.follow(Some(channel)).await;
        Ok(Box::new(Only(self.checked(&cloud, opened).await?)))
    }

    async fn days(&self, year: u16, month: u8, reach: Reach) -> dev::Result<Vec<u8>> {
        let (cloud, channel) = self.camera().await?;
        let found = cloud.card(channel)?.days(year, month, reach).await;
        self.checked(&cloud, found).await
    }

    async fn find(
        &self,
        from: dev::DateTime,
        to: dev::DateTime,
        reach: Reach,
    ) -> dev::Result<Vec<dev::Recording>> {
        let (cloud, channel) = self.camera().await?;
        let found = cloud.card(channel)?.find(from, to, reach).await;
        self.checked(&cloud, found).await
    }

    async fn play(
        &self,
        recording: &dev::Recording,
        from: dev::DateTime,
        reach: Reach,
    ) -> dev::Result<Box<dyn dev::MediaStream>> {
        let (cloud, channel) = self.camera().await?;
        let playing = cloud.card(channel)?.play(recording, from, reach).await;
        self.checked(&cloud, playing).await
    }

    async fn noticed(
        &self,
        from: dev::DateTime,
        to: dev::DateTime,
    ) -> dev::Result<Vec<dev::Moment>> {
        let (cloud, channel) = self.camera().await?;
        let found = dev::Recordings::noticed(&*cloud, channel, from, to).await;
        self.checked(&cloud, found).await
    }
}

/// With the events of a camera as those of the only channel.
struct Only(Box<dyn dev::EventStream>);

#[async_trait]
impl dev::EventStream for Only {
    async fn next(&mut self) -> dev::Result<Option<dev::Event>> {
        let event = self.0.next().await?;
        Ok(event.map(|e| dev::Event { channel: e.channel.map(|_| dev::ChannelId(0)), ..e }))
    }
}

pub struct Camera<A> {
    info: dev::DeviceInfo,
    ways: Arc<Ways<A>>,
}

impl<A: Away> Camera<A> {
    /// `name` is how it goes by in the account, if told.
    pub async fn connect(home: Home, away: A, name: &str) -> dev::Result<Self> {
        Self::at_pace(PACE, home, away, name).await
    }

    async fn at_pace(pace: Pace, home: Home, away: A, name: &str) -> dev::Result<Self> {
        let ways = Ways { pace, home, away, known: Mutex::default() };
        let model = match ways.streams().await {
            Ok(streams) => streams.model,
            Err(e) if refused(&e) => return Err(e),
            Err(e) => {
                log::debug!("not at its address ({e}): by the account");
                ways.away.check().await?;
                None
            }
        };
        Ok(Self { info: info(model, name.trim()), ways: Arc::new(ways) })
    }
}

/// Not a reason to go another way: the camera is there.
fn refused(e: &dev::Error) -> bool {
    matches!(e, dev::Error::Auth | dev::Error::Forbidden)
}

struct Ways<A> {
    pace: Pace,
    home: Home,
    away: A,
    known: Mutex<Known>,
}

#[derive(Default)]
struct Known {
    /// Where its streams are at its address, if it told.
    streams: Option<Streams>,
    /// When it last did not answer there.
    away: Option<Instant>,
}

impl<A: Away> Ways<A> {
    /// Asks the camera, if it is at its address and did not tell before. Others wait for it
    /// instead of asking the same.
    async fn streams(&self) -> dev::Result<Streams> {
        let mut known = self.known.lock().await;
        if known.away.is_some_and(|at| at.elapsed() < self.pace.still_away) {
            return Err(dev::Error::Timeout("looking for the camera at its address"));
        }
        self.look(&mut known).await
    }

    async fn look(&self, known: &mut Known) -> dev::Result<Streams> {
        let found = async {
            self.answers().await?;
            if let Some(streams) = &known.streams {
                return Ok(streams.clone());
            }
            let told = timeout(TELL_TIMEOUT, self.home.streams()).await;
            told.map_err(|_| dev::Error::Timeout("asking the camera for its streams"))?
        };
        let found = found.await;
        match &found {
            Ok(streams) => *known = Known { streams: Some(streams.clone()), away: None },
            Err(_) => known.away = Some(Instant::now()),
        }
        found
    }

    /// Whether any of its ports takes a connection. Sends nothing.
    async fn answers(&self) -> dev::Result<()> {
        let (ports, endpoint) = (&self.home.ports, &self.home.endpoint);
        let onvif = endpoint.port.map_or_else(|| ports.onvif.clone(), |p| vec![p]);
        let mut tries = JoinSet::new();
        for port in onvif.into_iter().chain([ports.rtsp]) {
            let host = endpoint.host.trim().to_owned();
            tries.spawn(async move { TcpStream::connect((host, port)).await });
        }
        let any = async {
            let mut problem = None;
            while let Some(done) = tries.join_next().await {
                match done {
                    Ok(Ok(_)) => return Ok(()),
                    Ok(Err(e)) => problem = Some(e),
                    Err(_) => {}
                }
            }
            Err(problem.map_or(dev::Error::Timeout("connecting to the camera"), dev::Error::Io))
        };
        let limit = dev::Error::Timeout("connecting to the camera");
        timeout(LOCAL_TIMEOUT, any).await.unwrap_or(Err(limit))
    }

    async fn at_home(&self, streams: &Streams, kind: dev::StreamKind) -> dev::Result<Stream> {
        let opened = self.home.open(streams, kind).await;
        if opened.is_err() {
            // They may have changed.
            *self.known.lock().await = Known { streams: None, away: Some(Instant::now()) };
        }
        opened
    }

    /// Waits for the camera to be at its address, with pictures. `None` if that is useless.
    async fn back(&self, kind: dev::StreamKind) -> Option<(Stream, dev::MediaPacket)> {
        let mut wait = self.pace.look;
        loop {
            sleep(wait).await;
            wait = self.pace.look;
            // Apart, so that nobody waits for it.
            if self.answers().await.is_err() {
                self.known.lock().await.away = Some(Instant::now());
                continue;
            }
            let streams = {
                let mut known = self.known.lock().await;
                self.look(&mut known).await
            };
            let opened = match streams {
                Ok(streams) => self.at_home(&streams, kind).await,
                Err(e) => Err(e),
            };
            let shown = match opened {
                Ok(stream) => timeout(PICTURE_TIMEOUT, picture(stream)).await.ok().flatten(),
                Err(e) if refused(&e) => {
                    log::warn!("the address of the camera refuses the login: staying away");
                    return None;
                }
                Err(e) => {
                    log::debug!("something at the address of the camera, but no pictures: {e}");
                    None
                }
            };
            if shown.is_some() {
                return shown;
            }
            wait = self.pace.look_at_other;
        }
    }
}

/// The first packet that can be shown with nothing before it.
async fn picture(mut stream: Stream) -> Option<(Stream, dev::MediaPacket)> {
    loop {
        match dev::MediaStream::next(&mut stream).await {
            Ok(Some(packet @ dev::MediaPacket::Video(dev::VideoPacket { keyframe: true, .. }))) => {
                return Some((stream, packet));
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return None,
        }
    }
}

impl<A: Away> dev::Device for Camera<A> {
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

impl<A: Away> Camera<A> {
    /// How the recordings may come. At home they are not to leave it.
    async fn reach(&self, channel: dev::ChannelId) -> dev::Result<Reach> {
        if channel.0 != 0 {
            return Err(dev::Error::NoCamera);
        }
        match self.ways.streams().await {
            Ok(_) => Ok(Reach::OnlyLocal),
            Err(e) if refused(&e) => Err(e),
            Err(_) => Ok(Reach::All),
        }
    }
}

#[async_trait]
impl<A: Away> dev::Events for Camera<A> {
    async fn open(&self) -> dev::Result<Box<dyn dev::EventStream>> {
        self.ways.away.events().await
    }
}

#[async_trait]
impl<A: Away> dev::Recordings for Camera<A> {
    async fn days(&self, channel: dev::ChannelId, year: u16, month: u8) -> dev::Result<Vec<u8>> {
        let reach = self.reach(channel).await?;
        self.ways.away.days(year, month, reach).await
    }

    async fn find(
        &self,
        channel: dev::ChannelId,
        from: dev::DateTime,
        to: dev::DateTime,
    ) -> dev::Result<Vec<dev::Recording>> {
        let reach = self.reach(channel).await?;
        self.ways.away.find(from, to, reach).await
    }

    async fn play(
        &self,
        channel: dev::ChannelId,
        recording: &dev::Recording,
        from: dev::DateTime,
    ) -> dev::Result<Box<dyn dev::MediaStream>> {
        let reach = self.reach(channel).await?;
        self.ways.away.play(recording, from, reach).await
    }

    async fn noticed(
        &self,
        channel: dev::ChannelId,
        from: dev::DateTime,
        to: dev::DateTime,
    ) -> dev::Result<Vec<dev::Moment>> {
        if channel.0 != 0 {
            return Err(dev::Error::NoCamera);
        }
        // Like the events, by the account wherever the camera is.
        self.ways.away.noticed(from, to).await
    }

    fn one_at_a_time(&self, _: dev::ChannelId) -> bool {
        true
    }
}

#[async_trait]
impl<A: Away> dev::Live for Camera<A> {
    async fn open(
        &self,
        channel: dev::ChannelId,
        stream: dev::StreamKind,
    ) -> dev::Result<Box<dyn dev::MediaStream>> {
        if channel.0 != 0 {
            return Err(dev::Error::NoCamera);
        }
        let at_home = match self.ways.streams().await {
            Ok(streams) => self.ways.at_home(&streams, stream).await,
            Err(e) => Err(e),
        };
        match at_home {
            Ok(stream) => return Ok(Box::new(stream)),
            Err(e) if refused(&e) => return Err(e),
            Err(e) => log::debug!("not at its address ({e}): by the account"),
        }
        let far = self.ways.away.open(stream).await?;
        let ways = self.ways.clone();
        let back = tokio::spawn(async move { ways.back(stream).await });
        Ok(Box::new(Returning { stream: far, back: Some(Back(back)), ways: self.ways.clone() }))
    }
}

/// Looks for the camera until dropped.
struct Back(JoinHandle<Option<(Stream, dev::MediaPacket)>>);

impl Drop for Back {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// By the account, until the camera is at its address: what comes then is from there, with
/// nothing missing in between.
struct Returning<A> {
    stream: Box<dyn dev::MediaStream>,
    back: Option<Back>,
    ways: Arc<Ways<A>>,
}

#[async_trait]
impl<A: Away> dev::MediaStream for Returning<A> {
    async fn next(&mut self) -> dev::Result<Option<dev::MediaPacket>> {
        while let Some(back) = &mut self.back {
            tokio::select! {
                found = &mut back.0 => {
                    self.back = None;
                    if let Ok(Some((stream, packet))) = found {
                        log::debug!("the camera is at its address again: no more by the account");
                        self.stream = Box::new(stream);
                        return Ok(Some(packet));
                    }
                }
                packet = self.stream.next() => {
                    if !matches!(packet, Ok(Some(_))) {
                        // Perhaps the network changed, so it is worth looking there first.
                        if let Ok(mut known) = self.ways.known.try_lock() {
                            known.away = None;
                        }
                    }
                    return packet;
                }
            }
        }
        self.stream.next().await
    }

    fn by_cloud(&self) -> bool {
        self.stream.by_cloud()
    }
}

#[cfg(test)]
mod tests;
