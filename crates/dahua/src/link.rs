//! Other ways to a device than TCP to its address. A tunnel, such as one through the
//! maker's cloud, gives for each TCP port of the device a connection on which the same
//! protocols are spoken: what the clients know of the device does not change.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::{Error, Result};

/// A connection the clients of this crate can use.
pub trait IoStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> IoStream for T {}

pub type BoxIoStream = Box<dyn IoStream>;

/// What [`Tunnel::apart`] gives, once the device is reached.
pub type Apart<'a> = Pin<Box<dyn Future<Output = Option<Arc<dyn Tunnel>>> + Send + 'a>>;

/// For a tunnel to open a connection. It may have to find the device again, and gives up
/// by itself before this.
const TUNNEL_TIMEOUT: Duration = Duration::from_secs(45);

/// A way to the TCP ports of a device that is not its address on the network.
pub trait Tunnel: Send + Sync {
    /// A connection to one port of the device. Dropping it closes it.
    fn open(&self, port: u16)
    -> Pin<Box<dyn Future<Output = io::Result<BoxIoStream>> + Send + '_>>;

    /// Another tunnel to the same device, for a connection read at its own pace. `None`
    /// when such a connection does not hold back the others of this one.
    fn apart(&self) -> Apart<'_> {
        Box::pin(async { None })
    }
}

/// A connection to `port` of the device at `host`, giving up after `wait`, or through the
/// tunnel, which takes longer.
pub(crate) async fn dial(
    tunnel: Option<&dyn Tunnel>,
    host: &str,
    port: u16,
    wait: Duration,
    what: &'static str,
) -> Result<BoxIoStream> {
    if let Some(tunnel) = tunnel {
        let opened = timeout(TUNNEL_TIMEOUT, tunnel.open(port));
        return Ok(opened.await.map_err(|_| Error::Timeout(what))??);
    }
    let tcp = timeout(wait, TcpStream::connect((host, port)))
        .await
        .map_err(|_| Error::Timeout(what))??;
    tcp.set_nodelay(true)?;
    Ok(Box::new(tcp))
}

/// A tunnel that is only a table of addresses, each standing for a port of the device.
#[cfg(test)]
pub(crate) struct Table(pub Vec<(u16, std::net::SocketAddr)>);

#[cfg(test)]
impl Tunnel for Table {
    fn open(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<BoxIoStream>> + Send + '_>> {
        Box::pin(async move {
            let address =
                self.0.iter().find(|(p, _)| *p == port).map(|(_, a)| *a).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::ConnectionRefused, "no such port")
                })?;
            let tcp = TcpStream::connect(address).await?;
            tcp.set_nodelay(true)?;
            Ok(Box::new(tcp) as BoxIoStream)
        })
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    use super::*;

    const WAIT: Duration = Duration::from_millis(300);

    /// Finds the device again before opening, which takes longer than a connection.
    struct Finding(Table);

    impl Tunnel for Finding {
        fn open(
            &self,
            port: u16,
        ) -> Pin<Box<dyn Future<Output = io::Result<BoxIoStream>> + Send + '_>> {
            Box::pin(async move {
                tokio::time::sleep(WAIT * 2).await;
                self.0.open(port).await
            })
        }
    }

    #[tokio::test]
    async fn a_tunnel_has_time_to_find_the_device_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tunnel = Finding(Table(vec![(80, listener.local_addr().unwrap())]));
        assert!(dial(Some(&tunnel), "", 80, WAIT, "test").await.is_ok());
    }

    #[tokio::test]
    async fn goes_by_the_address_or_by_the_tunnel() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut line = [0; 6];
            tcp.read_exact(&mut line).await.unwrap();
            assert_eq!(&line, b"hello\n");
            tcp.write_all(b"by tunnel\n").await.unwrap();
        });
        let table = Table(vec![(80, address)]);
        let mut tunnel = dial(Some(&table), "", 80, WAIT, "test").await.unwrap();
        tunnel.write_all(b"hello\n").await.unwrap();
        let mut reader = BufReader::new(tunnel);
        let mut answer = String::new();
        reader.read_line(&mut answer).await.unwrap();
        assert_eq!(answer, "by tunnel\n");

        let refused = match dial(Some(&table), "", 554, WAIT, "test").await {
            Err(e) => e.to_string(),
            Ok(_) => String::new(),
        };
        assert_eq!(refused, "no such port");
        let unreachable = Table(vec![(80, "127.0.0.1:9".parse().unwrap())]);
        assert!(dial(Some(&unreachable), "", 80, WAIT, "test").await.is_err());
        assert!(dial(None, "127.0.0.1", 9, WAIT, "test").await.is_err());
        assert!(matches!(
            dial(None, "localhost", 9, WAIT, "connecting to RTSP").await,
            Err(Error::Timeout("connecting to RTSP")) | Err(Error::Io(_))
        ));
    }
}
