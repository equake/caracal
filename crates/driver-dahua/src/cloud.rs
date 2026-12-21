//! How the device is reached: on the local network, or through the maker's cloud.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use nvr_dahua::binary::DhipConnection;
use nvr_dahua::cgi::Cgi;
use nvr_dahua::rtsp::{self, RtspSession};
use nvr_dahua::{Apart, Credentials, IoStream, Tunnel};
use nvr_device as dev;
use tokio::sync::mpsc;

/// To find the device on the cloud and open the way to it.
const CLOUD_TIMEOUT: Duration = Duration::from_secs(30);
/// For what the device tells about itself when it connects: not worth delaying the
/// connection for longer.
const ABOUT_TIMEOUT: Duration = Duration::from_secs(3);
/// The same through a cloud, where each question opens a connection of its own.
const ABOUT_THROUGH_CLOUD: Duration = Duration::from_secs(15);

/// The device, either at its address on the network or through a tunnel to its ports.
#[derive(Clone)]
pub(crate) struct Link {
    /// When set, the device is reached only through it.
    tunnel: Option<Arc<dyn Tunnel>>,
    /// Of the clouds, the one it was reached through, by the name it is known by.
    via: Option<&'static str>,
    /// Where the device is, as URLs say it.
    host: String,
}

impl Link {
    pub(crate) fn local(host: &str) -> Self {
        Self { tunnel: None, via: None, host: host.to_owned() }
    }

    pub(crate) fn through(cloud: Arc<dyn Tunnel>, via: Option<&'static str>, host: &str) -> Self {
        let host = if host.trim().is_empty() { "127.0.0.1" } else { host.trim() };
        Self { tunnel: Some(cloud), via, host: host.to_owned() }
    }

    /// Which cloud the device was reached through, if any.
    pub(crate) fn cloud_via(&self) -> Option<&'static str> {
        self.via
    }

    /// How long to wait for each thing the device tells about itself.
    pub(crate) fn about_timeout(&self) -> Duration {
        if self.tunnel.is_some() { ABOUT_THROUGH_CLOUD } else { ABOUT_TIMEOUT }
    }

    pub(crate) fn cgi(&self, port: u16, credentials: Credentials) -> Cgi {
        match &self.tunnel {
            Some(tunnel) => Cgi::through(tunnel.clone(), port, credentials),
            None => Cgi::new(self.host.clone(), port, credentials),
        }
    }

    pub(crate) async fn live(
        &self,
        port: u16,
        path: &str,
        credentials: Credentials,
    ) -> nvr_dahua::Result<RtspSession> {
        match &self.tunnel {
            Some(cloud) => {
                rtsp::connect_through(cloud.as_ref(), &self.host, port, path, credentials).await
            }
            None => rtsp::connect(&self.host, port, path, credentials).await,
        }
    }

    pub(crate) async fn playback(
        &self,
        port: u16,
        path: &str,
        credentials: Credentials,
        range: Option<String>,
    ) -> nvr_dahua::Result<RtspSession> {
        match &self.tunnel {
            Some(cloud) => {
                // Read at the pace it is shown, and not at all while paused.
                let apart = cloud.apart().await;
                rtsp::connect_playback_through(
                    apart.as_deref().unwrap_or(cloud.as_ref()),
                    &self.host,
                    port,
                    path,
                    credentials,
                    range,
                )
                .await
            }
            None => rtsp::connect_playback(&self.host, port, path, credentials, range).await,
        }
    }

    pub(crate) async fn rpc2(&self, port: u16) -> nvr_dahua::Result<DhipConnection> {
        match &self.tunnel {
            Some(cloud) => DhipConnection::through(cloud.as_ref(), port).await,
            None => DhipConnection::connect(&self.host, port).await,
        }
    }
}

/// Why the cloud did not lead to the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// The cloud does not know the device, or it is not connected to it.
    Offline,
    /// The cloud did not answer.
    NoAnswer,
    /// The device was found, but there is no way to it this way.
    NoWayThrough,
    /// The device asks for a password for its cloud access, which is not supported.
    Password,
    Other,
}

impl Fault {
    fn of_intelbras(error: &nvr_ibcloud::Error) -> Self {
        match error {
            nvr_ibcloud::Error::Offline => Self::Offline,
            nvr_ibcloud::Error::NoAnswer => Self::NoAnswer,
            nvr_ibcloud::Error::NoWayThrough => Self::NoWayThrough,
            _ => Self::Other,
        }
    }

    fn of_dahua(error: &nvr_dhcloud::Error) -> Self {
        match error {
            nvr_dhcloud::Error::Offline | nvr_dhcloud::Error::Refused(_) => Self::Offline,
            nvr_dhcloud::Error::NoAnswer => Self::NoAnswer,
            nvr_dhcloud::Error::NoWayThrough | nvr_dhcloud::Error::Lost => Self::NoWayThrough,
            nvr_dhcloud::Error::Password => Self::Password,
            _ => Self::Other,
        }
    }
}

/// The names of the clouds, as they are kept with a saved device.
pub(crate) const INTELBRAS: &str = "intelbras";
pub(crate) const EASY4IP: &str = "easy4ip";

/// Either cloud: an Intelbras recorder is on Intelbras Cloud and a Dahua one on Easy4IP,
/// and which it is cannot be known before reaching it.
pub(crate) enum Cloud {
    Intelbras(nvr_ibcloud::Tunnel),
    Dahua(nvr_dhcloud::Tunnel),
}

impl Cloud {
    fn name(&self) -> &'static str {
        match self {
            Self::Intelbras(_) => "Intelbras Cloud",
            Self::Dahua(_) => "Easy4IP",
        }
    }

    /// The name the cloud is kept by with a saved device.
    pub(crate) fn id(&self) -> &'static str {
        match self {
            Self::Intelbras(_) => INTELBRAS,
            Self::Dahua(_) => EASY4IP,
        }
    }

    async fn reach(&self) -> Result<(), Fault> {
        match self {
            Self::Intelbras(tunnel) => tunnel.reach().await.map_err(|e| Fault::of_intelbras(&e)),
            Self::Dahua(tunnel) => tunnel.reach().await.map_err(|e| Fault::of_dahua(&e)),
        }
    }

    async fn open(&self, port: u16) -> Result<Box<dyn IoStream>, Fault> {
        match self {
            Self::Intelbras(tunnel) => match tunnel.open(port).await {
                Ok(stream) => Ok(Box::new(stream) as Box<dyn IoStream>),
                Err(e) => Err(Fault::of_intelbras(&e)),
            },
            Self::Dahua(tunnel) => match tunnel.open(port).await {
                Ok(stream) => Ok(Box::new(stream) as Box<dyn IoStream>),
                Err(e) => Err(Fault::of_dahua(&e)),
            },
        }
    }
}

impl Tunnel for Cloud {
    fn open(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn IoStream>>> + Send + '_>> {
        Box::pin(async move {
            self.open(port)
                .await
                .map_err(|fault| io::Error::new(io::ErrorKind::TimedOut, format!("{fault:?}")))
        })
    }

    /// On Easy4IP all the connections share one stream. On Intelbras Cloud each has its own.
    fn apart(&self) -> Apart<'_> {
        Box::pin(async move {
            let Self::Dahua(tunnel) = self else { return None };
            let apart = Self::Dahua(tunnel.apart());
            match apart.reach().await {
                Ok(()) => Some(Arc::new(apart) as Arc<dyn Tunnel>),
                Err(fault) => {
                    log::debug!("cloud: no session apart ({fault:?}): on the one there is");
                    None
                }
            }
        })
    }
}

/// The clouds to ask for the device. When it was reached through one before, only that
/// one is asked: the same is kept while the device has the same serial number.
fn clouds_for(serial: &str, via: Option<&str>) -> Vec<Arc<Cloud>> {
    let both = || {
        [
            Arc::new(Cloud::Intelbras(nvr_ibcloud::Tunnel::new(serial))),
            Arc::new(Cloud::Dahua(nvr_dhcloud::Tunnel::new(serial))),
        ]
    };
    let Some(via) = via else { return both().to_vec() };
    let both = both();
    let chosen: Vec<Arc<Cloud>> = both.iter().filter(|cloud| cloud.id() == via).cloned().collect();
    if chosen.is_empty() {
        log::debug!("cloud: no cloud is named {via:?}; asking both");
        both.to_vec()
    } else {
        chosen
    }
}

/// Finds the device by its serial number on the maker's cloud. When none was kept before,
/// both are asked at once and the first that opens the way to `port` is taken. A device may
/// have nothing on that port and still answer on others, so one that only finds it will do
/// if neither opens it.
pub(crate) async fn through_cloud(
    serial: &str,
    via: Option<&str>,
    port: u16,
) -> dev::Result<Arc<Cloud>> {
    let clouds = clouds_for(serial, via);
    let alone = clouds.len() == 1;
    let asked = clouds.into_iter().map(|cloud| async move {
        cloud.reach().await.map_err(|fault| (cloud.name(), fault))?;
        // With no other to choose, the ports are for the connection to try.
        let way = if alone || cloud.open(port).await.is_ok() { Way::Open } else { Way::Found };
        log::debug!("cloud: the device is on {}, port {port}: {way:?}", cloud.name());
        Ok((cloud, way))
    });
    first_way(asked).await.map_err(|faults| why_not(&faults))
}

/// How far a cloud led to the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Open,
    /// It is there, but the port did not open.
    Found,
}

type Faults = Vec<(&'static str, Fault)>;

/// The first that opened the way or, when none did, the first that found the device.
async fn first_way<T: Send + 'static>(
    asked: impl IntoIterator<
        Item = impl Future<Output = Result<(T, Way), (&'static str, Fault)>> + Send + 'static,
    >,
) -> Result<T, Faults> {
    let (tx, mut rx) = mpsc::channel(2);
    for asking in asked {
        let tx = tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(asking.await).await;
        });
    }
    drop(tx);
    let by = tokio::time::Instant::now() + CLOUD_TIMEOUT;
    let (mut found, mut faults) = (None, Vec::new());
    while let Ok(Some(answer)) = tokio::time::timeout_at(by, rx.recv()).await {
        match answer {
            Ok((cloud, Way::Open)) => return Ok(cloud),
            Ok((cloud, Way::Found)) => found = found.or(Some(cloud)),
            Err(fault) => faults.push(fault),
        }
    }
    found.ok_or(faults)
}

fn why_not(faults: &Faults) -> dev::Error {
    log::debug!("cloud: no way to the device: {faults:?}");
    let has = |wanted: Fault| faults.iter().any(|(_, fault)| *fault == wanted);
    if has(Fault::Password) {
        dev::Error::Protocol("the device asks for a cloud password, which is not supported".into())
    } else if faults.iter().all(|(_, fault)| *fault == Fault::NoAnswer) {
        dev::Error::Timeout("the cloud does not answer")
    } else {
        dev::Error::NotInCloud
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opens nothing, and says which it is.
    struct Shut(&'static str);

    impl Tunnel for Shut {
        fn open(
            &self,
            _: u16,
        ) -> Pin<Box<dyn Future<Output = io::Result<Box<dyn IoStream>>> + Send + '_>> {
            Box::pin(async { Err(io::Error::other(self.0)) })
        }

        fn apart(&self) -> Apart<'_> {
            Box::pin(async { Some(Arc::new(Shut("apart")) as Arc<dyn Tunnel>) })
        }
    }

    #[tokio::test]
    async fn recordings_go_apart_from_the_rest() {
        let link = Link::through(Arc::new(Shut("shared")), None, "");
        let login = || Credentials { username: "admin".into(), password: "secret".into() };
        let live = link.live(554, "/", login()).await.err().unwrap();
        assert_eq!(live.to_string(), "shared");
        let playback = link.playback(554, "/", login(), None).await.err().unwrap();
        assert_eq!(playback.to_string(), "apart");
        // What it tells about itself takes longer through a cloud.
        assert!(link.about_timeout() > Link::local("10.0.0.2").about_timeout());
    }

    #[tokio::test]
    async fn takes_the_cloud_that_leads_furthest() {
        type Told = Result<Way, Fault>;
        let ask = async |first: Told, second: Told| {
            let told = [("first", first), ("second", second)];
            first_way(told.into_iter().enumerate().map(|(n, (name, told))| async move {
                tokio::time::sleep(Duration::from_millis(50 * n as u64)).await;
                told.map(|way| (name, way)).map_err(|fault| (name, fault))
            }))
            .await
        };
        let (open, found) = (Ok(Way::Open), Ok(Way::Found));
        assert_eq!(ask(open, open).await, Ok("first"));
        assert_eq!(ask(found, open).await, Ok("second"));
        // Nothing on that port, but it may answer on another.
        assert_eq!(ask(found, Err(Fault::Offline)).await, Ok("first"));
        assert_eq!(ask(Err(Fault::NoAnswer), found).await, Ok("second"));
        let faults = ask(Err(Fault::NoAnswer), Err(Fault::Offline)).await.unwrap_err();
        assert!(matches!(why_not(&faults), dev::Error::NotInCloud));
        let faults = ask(Err(Fault::NoAnswer), Err(Fault::NoAnswer)).await.unwrap_err();
        assert!(matches!(why_not(&faults), dev::Error::Timeout(_)));
    }

    #[test]
    fn keeps_the_cloud_that_reached_it() {
        let both = clouds_for("9F0A1B2C3D4E5F60", None);
        assert_eq!(both.iter().map(|c| c.id()).collect::<Vec<_>>(), [INTELBRAS, EASY4IP]);
        let only = clouds_for("9F0A1B2C3D4E5F60", Some("easy4ip"));
        assert_eq!(only.iter().map(|c| c.id()).collect::<Vec<_>>(), [EASY4IP]);
        let only = clouds_for("9F0A1B2C3D4E5F60", Some("intelbras"));
        assert_eq!(only.iter().map(|c| c.id()).collect::<Vec<_>>(), [INTELBRAS]);
        // A name from another version: better to ask both than to lose the device.
        assert_eq!(clouds_for("9F0A1B2C3D4E5F60", Some("other")).len(), 2);
    }
}
