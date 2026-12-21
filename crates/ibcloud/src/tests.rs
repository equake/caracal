//! Through a cloud on this machine.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use nvr_dahua::{Credentials, IoStream, Tunnel as ToDahua};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::fake::{self, Manner, SERIAL};
use crate::{Error, Tunnel};

/// Answers each connection with what it got, after a greeting of its own.
async fn echo(greeting: &'static [u8]) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = tcp.write_all(greeting).await;
                let mut buf = [0u8; 4096];
                loop {
                    let Ok(n) = tcp.read(&mut buf).await else { return };
                    if n == 0 || tcp.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    address
}

async fn start(manner: Manner) -> (fake::Cloud, SocketAddr) {
    start_with(echo(b"").await, manner).await
}

async fn start_with(device: SocketAddr, manner: Manner) -> (fake::Cloud, SocketAddr) {
    let cloud = fake::start(vec![(80, device)], manner).await;
    (cloud, device)
}

#[tokio::test(flavor = "multi_thread")]
async fn carries_a_stream_through_the_cloud() {
    let (cloud, _) = start(Manner::default()).await;
    let tunnel = Tunnel::at(&cloud.server, SERIAL);
    let mut stream = tunnel.open(80).await.unwrap();
    stream.write_all(b"hello").await.unwrap();
    let mut back = [0; 5];
    stream.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"hello");
    // A second connection to the same port, and the device is not asked for again.
    let mut again = tunnel.open(80).await.unwrap();
    again.write_all(b"again").await.unwrap();
    let mut back = [0; 5];
    again.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"again");
}

#[tokio::test(flavor = "multi_thread")]
async fn keeps_what_came_with_the_answer() {
    let (cloud, _) =
        start_with(echo(b"from the device").await, Manner { split: true, ..Manner::default() })
            .await;
    let tunnel = Tunnel::at(&cloud.server, SERIAL);
    let mut stream = tunnel.open(80).await.unwrap();
    let mut back = [0; 15];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut back))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&back, b"from the device");
}

#[tokio::test(flavor = "multi_thread")]
async fn tells_what_keeps_it_from_the_device() {
    let (cloud, _) = start(Manner::default()).await;
    // A serial number the cloud does not know gets no answer, as a cloud that is
    // not there: the two cannot be told apart. Both mean the device cannot be reached.
    let unknown = Tunnel::at(&cloud.server, "0000000000000000");
    assert!(matches!(unknown.open(80).await, Err(Error::NoAnswer)));
    let damaged = Tunnel::at(&cloud.server, "../../x");
    assert!(matches!(damaged.open(80).await, Err(Error::Offline)));

    let (silent, _) = start(Manner { silent: true, ..Manner::default() }).await;
    let tunnel = Tunnel::at(&silent.server, SERIAL);
    assert!(matches!(tunnel.open(80).await, Err(Error::NoAnswer)));
    assert!(matches!(Tunnel::at("127.0.0.1:9", SERIAL).open(80).await, Err(Error::NoAnswer)));

    let (no_way, _) = start(Manner { no_way: true, ..Manner::default() }).await;
    let tunnel = Tunnel::at(&no_way.server, SERIAL);
    assert!(matches!(tunnel.open(80).await, Err(Error::NoWayThrough)));

    let (refusing, _) = start(Manner { refuse: true, ..Manner::default() }).await;
    let tunnel = Tunnel::at(&refusing.server, SERIAL);
    assert!(matches!(tunnel.open(80).await, Err(Error::NoWayThrough)));
    // Once more, after asking for the device again: then it is given up.
    assert_eq!(refusing.asked_to_connect.load(std::sync::atomic::Ordering::Relaxed), 2);

    // A way to a port the device does not have.
    let (cloud, _) = start(Manner::default()).await;
    let tunnel = Tunnel::at(&cloud.server, SERIAL);
    assert!(matches!(tunnel.open(554).await, Err(Error::NoWayThrough)));
}

/// The tunnel as `nvr-dahua` sees it.
struct To(Arc<Tunnel>);

impl ToDahua for To {
    fn open(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<Box<dyn IoStream>>> + Send + '_>> {
        Box::pin(async move {
            Ok(Box::new(self.0.open(port).await.map_err(not_reached)?) as Box<dyn IoStream>)
        })
    }
}

fn not_reached(error: Error) -> std::io::Error {
    match error {
        Error::Io(e) => e,
        e => std::io::Error::new(std::io::ErrorKind::TimedOut, e.to_string()),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn speaks_dahua_to_a_device_through_it() {
    use nvr_dahua::{cgi::Cgi, rtsp};
    let (http, http_listener) = nvr_dahua_sim::listener().await.unwrap();
    let (rtsp, rtsp_listener) = nvr_dahua_sim::listener().await.unwrap();
    let mut sim = nvr_dahua_sim::Sim::default();
    sim.serial = SERIAL.into();
    sim.rtsp_port = Some(554);
    sim.video = Arc::new(
        nvr_dahua_sim::SimClip::parse(include_bytes!("../../media/tests/data/red.h264"), 10)
            .unwrap(),
    );
    sim.sub_video = sim.video.clone();
    let clip = sim.video.clone();
    tokio::spawn(nvr_dahua_sim::serve_http(sim.clone(), http_listener));
    tokio::spawn(nvr_dahua_sim::serve_rtsp(sim.clone(), rtsp_listener));
    let cloud = fake::start(vec![(80, http), (554, rtsp)], Manner::default()).await;
    let tunnel: Arc<dyn ToDahua> = Arc::new(To(Arc::new(Tunnel::at(&cloud.server, SERIAL))));

    let credentials = Credentials { username: "admin".into(), password: "secret".into() };
    let cgi = Cgi::through(tunnel.clone(), 80, credentials.clone());
    assert_eq!(cgi.device_type().await.unwrap(), "MHDX 1316");
    assert_eq!(cgi.channel_titles().await.unwrap(), ["Front", "Gate", "Garage", "Back"]);

    let session = rtsp::connect_through(
        tunnel.as_ref(),
        "127.0.0.1",
        554,
        "/cam/realmonitor?channel=1&subtype=0",
        credentials,
    )
    .await
    .unwrap();
    let mut session = session;
    let mut frames = 0;
    let until = tokio::time::Instant::now() + Duration::from_secs(20);
    while frames < clip.frames.len() {
        assert!(tokio::time::Instant::now() < until, "no more frames after {frames}");
        if let Some(rtsp::Packet::Video { .. }) = session.next_packet().await.unwrap() {
            frames += 1;
        }
    }
    assert_eq!(sim.stats.http_auth_failures.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(sim.stats.rtsp_auth_failures.load(std::sync::atomic::Ordering::Relaxed), 0);
}
