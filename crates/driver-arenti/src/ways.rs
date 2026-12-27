//! A camera with an address and an account: at its address whenever it answers there, and by
//! the account otherwise. At home nothing goes out to the internet, not even the login.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nvr_device as dev;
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
}

#[async_trait]
impl Away for OfAccount {
    async fn check(&self) -> dev::Result<()> {
        self.camera().await.map(drop)
    }

    async fn open(&self, stream: dev::StreamKind) -> dev::Result<Box<dyn dev::MediaStream>> {
        let (cloud, channel) = self.camera().await?;
        let opened = dev::Live::open(&*cloud, channel, stream).await;
        if opened.is_err() {
            // The session of the account may be over: the next time it is checked.
            self.cloud.lock().await.take_if(|(c, _)| Arc::ptr_eq(c, &cloud));
        }
        opened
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
