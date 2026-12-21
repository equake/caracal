//! The driver over a tunnel that only leads to the simulator on this machine.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use nvr_dahua::{Credentials, IoStream, Tunnel};

struct Table(Vec<(u16, std::net::SocketAddr)>);

impl Tunnel for Table {
    fn open(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<Box<dyn IoStream>>> + Send + '_>> {
        Box::pin(async move {
            let address =
                self.0.iter().find(|(p, _)| *p == port).map(|(_, a)| *a).ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "no such port")
                })?;
            let tcp = tokio::net::TcpStream::connect(address).await?;
            tcp.set_nodelay(true)?;
            Ok(Box::new(tcp) as Box<dyn IoStream>)
        })
    }
}

#[tokio::test]
async fn cgi_answers_through_a_tunnel() {
    let (http, http_listener) = nvr_dahua_sim::listener().await.unwrap();
    let sim = nvr_dahua_sim::Sim::default();
    tokio::spawn(nvr_dahua_sim::serve_http(sim, http_listener));
    let table: Arc<dyn Tunnel> = Arc::new(Table(vec![(80, http)]));
    let cgi = nvr_dahua::cgi::Cgi::through(
        table,
        80,
        Credentials { username: "admin".into(), password: "secret".into() },
    );
    assert_eq!(cgi.device_type().await.unwrap(), "MHDX 1316");
}

#[tokio::test]
async fn requests_through_a_tunnel_name_a_host() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let table: Arc<dyn Tunnel> = Arc::new(Table(vec![(80, listener.local_addr().unwrap())]));
    let asked = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut buf = [0; 4096];
        let n = tcp.read(&mut buf).await.unwrap();
        tcp.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    });
    let credentials = Credentials { username: "admin".into(), password: "secret".into() };
    let http = nvr_dahua::http::HttpClient::through(table, 80, credentials);
    http.get("/").await.unwrap();
    assert!(asked.await.unwrap().contains("\r\nHost: 127.0.0.1:80\r\n"));
}
