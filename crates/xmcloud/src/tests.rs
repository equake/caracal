//! Through a cloud on this machine, with a network that loses and reorders packets.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::fake::{self, Network, SERIAL, Serve};
use crate::find::{Way, find_by};
use crate::{Error, Stream};

/// Sends back what it gets.
fn echo() -> Serve {
    Arc::new(|stream: Stream| {
        tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(stream);
            let _ = tokio::io::copy(&mut r, &mut w).await;
        });
    })
}

async fn connect(cloud: &fake::Cloud) -> crate::Result<Stream> {
    Ok(Stream::start(find_by(&cloud.servers, SERIAL, true).await?))
}

const LOSSY: Network = Network { lose_every: 7, swap_every: 5, relay_only: false };

/// Half a megabyte there and back, written in pieces of all sizes.
async fn round_trip(stream: Stream) {
    let data: Vec<u8> =
        (0..500_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    let (mut r, mut w) = tokio::io::split(stream);
    let sent = data.clone();
    let writer = tokio::spawn(async move {
        let mut at = 0;
        for size in [1, 20, 1388, 1389, 5000, 65_536].iter().cycle() {
            let end = (at + size).min(sent.len());
            w.write_all(&sent[at..end]).await.unwrap();
            at = end;
            if at == sent.len() {
                break;
            }
        }
        w
    });
    let mut back = vec![0; data.len()];
    tokio::time::timeout(Duration::from_secs(30), r.read_exact(&mut back)).await.unwrap().unwrap();
    assert!(back == data, "what came back differs");
    drop(writer.await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn carries_a_stream_through_a_lossy_network() {
    let cloud = fake::start(LOSSY, echo()).await;
    let stream = connect(&cloud).await.unwrap();
    assert_eq!(stream.way(), Way::Internet);
    round_trip(stream).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn goes_through_the_relay_where_no_way_opens() {
    let cloud = fake::start(Network { relay_only: true, ..LOSSY }, echo()).await;
    let stream = connect(&cloud).await.unwrap();
    assert_eq!(stream.way(), Way::Relay);
    round_trip(stream).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn carries_several_connections_at_once() {
    let cloud = fake::start(LOSSY, echo()).await;
    let (a, b, c) = tokio::join!(connect(&cloud), connect(&cloud), connect(&cloud));
    tokio::join!(round_trip(a.unwrap()), round_trip(b.unwrap()), round_trip(c.unwrap()));
}

#[tokio::test]
async fn tells_of_a_device_the_cloud_does_not_know() {
    let cloud = fake::start(LOSSY, echo()).await;
    let found = find_by(&cloud.servers, "fedcba9876543210", true).await;
    assert!(matches!(found, Err(Error::Offline)), "{found:?}");
    // Nor what cannot be a serial number.
    assert!(matches!(find_by(&cloud.servers, "../../x", true).await, Err(Error::Offline)));
}

#[tokio::test(flavor = "multi_thread")]
async fn ends_the_stream_when_the_network_is_cut() {
    let cloud = fake::start(Network::default(), echo()).await;
    let mut stream = connect(&cloud).await.unwrap();
    stream.write_all(b"hello").await.unwrap();
    let mut back = [0; 5];
    stream.read_exact(&mut back).await.unwrap();
    cloud.cut.store(true, Ordering::Relaxed);
    stream.write_all(b"again").await.unwrap();
    // Each slice is sent a dozen times, 300 ms apart.
    let read = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut back)).await;
    assert!(matches!(read, Ok(Ok(0)) | Ok(Err(_))), "{read:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn speaks_dvrip_to_a_device_through_it() {
    use nvr_dvrip::{Frame, StreamType};
    // The simulator, as the device: each connection through the cloud is one to it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let clip = Arc::new(
        nvr_dvrip_sim::Clip::parse(include_bytes!("../../media/tests/data/red.h265"), 10).unwrap(),
    );
    let sim = nvr_dvrip_sim::Sim {
        channels: 4,
        password_hash: "tlJwpbo6".into(),
        main: clip.clone(),
        sub: clip,
        motor: false,
        ptz: None,
        events: vec![],
        event_interval: Duration::from_secs(1),
        settings: Default::default(),
    };
    tokio::spawn(sim.serve(listener));
    let bridge: Serve = Arc::new(move |stream: Stream| {
        tokio::spawn(async move {
            let Ok(mut tcp) = tokio::net::TcpStream::connect(addr).await else { return };
            let mut stream = stream;
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
        });
    });
    let cloud = fake::start(LOSSY, bridge).await;
    let mut conn =
        nvr_dvrip::Connection::login(connect(&cloud).await.unwrap(), "admin", "").await.unwrap();
    assert_eq!(conn.info().channels, 4);
    assert_eq!(conn.channel_titles().await.unwrap().len(), 4);
    let mut live = conn.monitor(1, StreamType::Main).await.unwrap();
    let mut frames = 0;
    while frames < 20 {
        if let Some(Frame::Video { .. }) = live.next_frame().await.unwrap() {
            frames += 1;
        }
    }
}
