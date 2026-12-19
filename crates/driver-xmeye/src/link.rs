//! A connection to the device: straight over TCP, or through the maker's cloud.

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};
use std::time::Duration;

use nvr_device as dev;
use nvr_dvrip as dvrip;
use nvr_xmcloud as xmcloud;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// When the cloud is there to fall back on: on the local network a device answers at
/// once, and from elsewhere its address does not.
const LOCAL_TIMEOUT: Duration = Duration::from_secs(3);
/// Finding the device through the cloud takes a few seconds, more through the relay.
const CLOUD_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) enum Link {
    Tcp(TcpStream),
    Cloud(xmcloud::Stream),
}

impl Link {
    /// Through the maker's relay, which passes on only so much: devices then refuse to
    /// send the main stream.
    pub(crate) fn relayed(&self) -> bool {
        matches!(self, Self::Cloud(s) if s.way() == xmcloud::Way::Relay)
    }
}

/// Of each device reached through the cloud, by its cloud id: whether the last connection
/// went that way, to try it first the next time.
static BY_CLOUD: Mutex<Option<HashMap<String, bool>>> = Mutex::new(None);

fn went_by_cloud(id: &str) -> bool {
    let known = BY_CLOUD.lock().unwrap_or_else(|e| e.into_inner());
    known.as_ref().and_then(|k| k.get(id)).copied().unwrap_or(false)
}

fn remember(id: &str, cloud: bool) {
    let mut known = BY_CLOUD.lock().unwrap_or_else(|e| e.into_inner());
    known.get_or_insert_default().insert(id.to_owned(), cloud);
}

/// Over the local network if the device answers there, else through the cloud, when it
/// has a cloud id. The way that worked last is tried first.
pub(crate) async fn connect(ep: &dev::Endpoint) -> dev::Result<Link> {
    let cloud = ep.cloud.as_deref().map(str::trim).filter(|c| !c.is_empty());
    let Some(id) = cloud else { return Ok(Link::Tcp(tcp(ep, CONNECT_TIMEOUT).await?)) };
    if ep.host.trim().is_empty() {
        return through_cloud(id).await;
    }
    if went_by_cloud(id) {
        match through_cloud(id).await {
            Ok(link) => return Ok(link),
            Err(e) => log::debug!("cloud: {e}; on the local network"),
        }
        let link = tcp(ep, LOCAL_TIMEOUT).await?;
        remember(id, false);
        return Ok(Link::Tcp(link));
    }
    match tcp(ep, LOCAL_TIMEOUT).await {
        Ok(link) => Ok(Link::Tcp(link)),
        Err(e) => {
            log::debug!("not on the local network ({e}): through the cloud");
            let link = through_cloud(id).await?;
            remember(id, true);
            Ok(link)
        }
    }
}

async fn tcp(ep: &dev::Endpoint, wait: Duration) -> dev::Result<TcpStream> {
    let addr = (ep.host.as_str(), ep.port.unwrap_or(dvrip::DEFAULT_PORT));
    let tcp = tokio::time::timeout(wait, TcpStream::connect(addr))
        .await
        .map_err(|_| dev::Error::Timeout("connecting to device"))??;
    tcp.set_nodelay(true)?;
    Ok(tcp)
}

async fn through_cloud(id: &str) -> dev::Result<Link> {
    let found = tokio::time::timeout(CLOUD_TIMEOUT, xmcloud::connect(id))
        .await
        .map_err(|_| dev::Error::Timeout("reaching the device through the cloud"))?;
    match found {
        Ok(stream) => {
            log::debug!("cloud: reached the device, {:?}", stream.way());
            Ok(Link::Cloud(stream))
        }
        Err(xmcloud::Error::Offline) => Err(dev::Error::NotInCloud),
        Err(xmcloud::Error::NoAnswer) => Err(dev::Error::Timeout("the cloud does not answer")),
        Err(xmcloud::Error::NoWayThrough | xmcloud::Error::Lost) => {
            Err(dev::Error::Timeout("reaching the device through the cloud"))
        }
        Err(xmcloud::Error::Io(e)) => Err(dev::Error::Io(e)),
    }
}

impl AsyncRead for Link {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Self::Cloud(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Link {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Self::Cloud(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
            Self::Cloud(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Self::Cloud(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}
