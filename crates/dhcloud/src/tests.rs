//! Through a cloud on this machine, with a network that loses datagrams.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use nvr_dahua::Tunnel as ToDahua;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::fake::{self, Manner, SERIAL};
use crate::{Error, Tunnel};

/// Answers each connection with what it gets, after a greeting of its own.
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
    let device = echo(b"").await;
    let cloud = fake::start(vec![(80, device)], manner).await;
    (cloud, device)
}

#[tokio::test(flavor = "multi_thread")]
async fn finds_the_device_and_carries_a_stream() {
    let (cloud, _) = start(Manner::default()).await;
    let tunnel = Tunnel::at(&cloud.server, SERIAL);
    let mut stream = tunnel.open(80).await.unwrap();
    stream.write_all(b"hello").await.unwrap();
    let mut back = [0; 5];
    stream.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"hello");
    drop(stream);
    // A second connection to the same port is another `Bind`, not a new session.
    let mut again = tunnel.open(80).await.unwrap();
    again.write_all(b"again").await.unwrap();
    let mut back = [0; 5];
    again.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"again");
    assert_eq!(cloud.binds.load(std::sync::atomic::Ordering::Relaxed), 2);
    // The handshake, in order. Then the relay agent is taken, the device is asked to
    // join it, and it is told where to meet the client.
    let reached = cloud.reached.lock().await.clone();
    assert_eq!(
        &reached[..6],
        &[
            "/probe/p2psrv".to_owned(),
            format!("/online/p2psrv/{SERIAL}"),
            "/online/relay".to_owned(),
            format!("/probe/device/{SERIAL}"),
            format!("/device/{SERIAL}/p2p-channel"),
            "/relay/agent".to_owned(),
        ]
        .map(String::from)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tells_what_keeps_it_from_the_device() {
    let (unknown, _) = start(Manner { unknown: true, ..Manner::default() }).await;
    assert!(matches!(Tunnel::at(&unknown.server, SERIAL).open(80).await, Err(Error::Offline)));
    let (silent, _) = start(Manner { no_sync: true, ..Manner::default() }).await;
    assert!(matches!(Tunnel::at(&silent.server, SERIAL).open(80).await, Err(Error::NoWayThrough)));
    let (password, _) = start(Manner { wants_password: true, ..Manner::default() }).await;
    assert!(matches!(Tunnel::at(&password.server, SERIAL).open(80).await, Err(Error::Password)));
    let (cloud, _) = start(Manner::default()).await;
    assert!(matches!(Tunnel::at(&cloud.server, "../../x").open(80).await, Err(Error::Offline)));
    assert!(matches!(Tunnel::at("127.0.0.1:9", SERIAL).open(80).await, Err(Error::NoAnswer)));
}

#[tokio::test(flavor = "multi_thread")]
async fn carries_a_stream_through_a_lossy_network() {
    let (cloud, _) = start(Manner { lose_every: 11, ..Manner::default() }).await;
    let tunnel = Tunnel::at(&cloud.server, SERIAL);
    let stream = tunnel.open(80).await.unwrap();
    let data: Vec<u8> =
        (0..40_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    let sent = data.clone();
    let (mut reader, mut writer) = tokio::io::split(stream);
    let writing = tokio::spawn(async move {
        let mut at = 0;
        for size in [1, 20, 1199, 1200, 5000, 65_536].iter().cycle() {
            let end = (at + size).min(sent.len());
            writer.write_all(&sent[at..end]).await.unwrap();
            at = end;
            if at == sent.len() {
                break;
            }
        }
    });
    let mut back = vec![0; data.len()];
    tokio::time::timeout(Duration::from_secs(120), reader.read_exact(&mut back))
        .await
        .unwrap()
        .unwrap();
    writing.await.unwrap();
    assert!(back == data, "what came back differs");
}

/// The tunnel as `nvr-dahua` sees it.
struct To(Arc<Tunnel>);

impl ToDahua for To {
    fn open(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<Box<dyn nvr_dahua::IoStream>>> + Send + '_>>
    {
        Box::pin(async move {
            Ok(Box::new(self.0.open(port).await.map_err(as_io)?) as Box<dyn nvr_dahua::IoStream>)
        })
    }
}

fn as_io(error: Error) -> std::io::Error {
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
    sim.vendor = "Dahua".into();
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

    let credentials =
        nvr_dahua::Credentials { username: "admin".into(), password: "secret".into() };
    let cgi = Cgi::through(tunnel.clone(), 80, credentials.clone());
    assert_eq!(cgi.device_type().await.unwrap(), "MHDX 1316");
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
    let until = tokio::time::Instant::now() + Duration::from_secs(30);
    while frames < clip.frames.len() {
        assert!(tokio::time::Instant::now() < until, "no more frames after {frames}");
        if let Some(rtsp::Packet::Video { .. }) = session.next_packet().await.unwrap() {
            frames += 1;
        }
    }
}

use std::future::Future;
use std::pin::Pin;
