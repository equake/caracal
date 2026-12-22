use std::sync::{Arc, OnceLock};
use std::time::Duration;

use nvr_device::{ChannelId, Credentials, Driver as _, Endpoint, StreamKind};
use nvr_driver_yoosee::YooseeDriver;
use nvr_yoosee_sim::{Clip, Sim};
use tokio::net::TcpListener;
use tokio::sync::OnceCell;

const PASSWORD: &str = "secret";

fn clip() -> Arc<Clip> {
    static CLIP: OnceLock<Arc<Clip>> = OnceLock::new();
    CLIP.get_or_init(|| {
        Arc::new(Clip::parse(include_bytes!("../../media/tests/data/red.h264"), 15).unwrap())
    })
    .clone()
}

fn camera() -> Sim {
    Sim { main: clip(), sub_video: clip(), ..Sim::default() }
}

/// Starts the RTSP side on an ephemeral port.
async fn start(sim: Sim) -> (Sim, Endpoint) {
    let (address, listener) = nvr_yoosee_sim::listener().await.unwrap();
    tokio::spawn(nvr_yoosee_sim::serve_rtsp(sim.clone(), listener));
    let endpoint = Endpoint {
        host: "127.0.0.1".into(),
        port: Some(address.port()),
        credentials: Credentials { username: "admin".into(), password: PASSWORD.into() },
        cloud: None,
        cloud_via: None,
    };
    (sim, endpoint)
}

/// One ONVIF service on the fixed port the cameras use, shared by the tests.
async fn onvif_service() {
    static ONVIF: OnceCell<()> = OnceCell::const_new();
    ONVIF
        .get_or_init(|| async {
            let listener = TcpListener::bind(("127.0.0.1", 5000)).await.unwrap();
            tokio::spawn(nvr_yoosee_sim::serve_onvif(Sim::default(), listener));
        })
        .await;
}

async fn next_until<F>(stream: &mut Box<dyn nvr_device::MediaStream>, mut done: F) -> Duration
where
    F: FnMut(&nvr_device::MediaPacket) -> bool,
{
    let start = tokio::time::Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        match stream.next().await.unwrap() {
            Some(packet) => {
                if done(&packet) {
                    return start.elapsed();
                }
            }
            None => panic!("the camera ended the stream"),
        }
    }
    panic!("no expected media packet arrived");
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_the_model_from_onvif_and_exposes_only_live() {
    onvif_service().await;
    let (_sim, endpoint) = start(camera()).await;
    let device = YooseeDriver.connect(&endpoint).await.unwrap();
    assert_eq!(device.info().model, "IPC");
    assert_eq!(device.info().channels.len(), 1);
    let channel = &device.info().channels[0];
    assert_eq!((channel.id, channel.name.as_str()), (ChannelId(0), "CH1"));
    assert_eq!(channel.model.as_deref(), Some("IPC"));
    assert_eq!(channel.moves, None);
    assert!(channel.presets.is_empty());
    assert_eq!(device.info().cloud_id, None);
    assert_eq!(device.info().cloud_via, None);
    assert!(device.live().is_some());
    assert!(device.ptz().is_none());
    assert!(device.events().is_none());
    assert!(device.recordings().is_none());
    assert!(device.details().is_none());
    assert!(device.raw().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_video_and_audio_from_both_streams() {
    let (sim, endpoint) = start(camera()).await;
    let device = YooseeDriver.connect(&endpoint).await.unwrap();

    let mut live = device.live().unwrap().open(ChannelId(0), StreamKind::Main).await.unwrap();
    let mut keyframe = false;
    let mut audio = false;
    next_until(&mut live, |packet| match packet {
        nvr_device::MediaPacket::Video(video) => {
            assert_eq!(video.codec, nvr_device::VideoCodec::H264);
            if video.keyframe {
                assert!(video.data.starts_with(&[0, 0, 0, 1]));
                keyframe = true;
            }
            keyframe && audio
        }
        nvr_device::MediaPacket::Audio(audio_packet) => {
            assert_eq!(audio_packet.codec, nvr_device::AudioCodec::PcmAlaw);
            assert_eq!(audio_packet.sample_rate, 8000);
            assert!(!audio_packet.data.is_empty());
            audio = true;
            keyframe
        }
    })
    .await;

    let mut sub = device.live().unwrap().open(ChannelId(0), StreamKind::Sub).await.unwrap();
    let mut sub_keyframe = false;
    next_until(&mut sub, |packet| {
        if let nvr_device::MediaPacket::Video(video) = packet
            && video.keyframe
        {
            sub_keyframe = true;
        }
        sub_keyframe
    })
    .await;

    assert!(sim.stats.describes.load(std::sync::atomic::Ordering::Relaxed) >= 3);
    assert!(
        matches!(
            device.live().unwrap().open(ChannelId(1), StreamKind::Main).await,
            Err(nvr_device::Error::NoCamera)
        ),
        "only channel 0 exists"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn udp_only_camera_streams_over_udp() {
    let mut sim = camera();
    sim.udp_only = true;
    let (sim, endpoint) = start(sim).await;
    let device = YooseeDriver.connect(&endpoint).await.unwrap();
    let mut live = device.live().unwrap().open(ChannelId(0), StreamKind::Main).await.unwrap();
    let mut keyframe = false;
    let mut audio = false;
    next_until(&mut live, |packet| {
        match packet {
            nvr_device::MediaPacket::Video(video) if video.keyframe => keyframe = true,
            nvr_device::MediaPacket::Audio(_) => audio = true,
            _ => {}
        }
        keyframe && audio
    })
    .await;
    assert!(sim.stats.udp_packets.load(std::sync::atomic::Ordering::Relaxed) > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_when_the_transport_header_omits_tcp() {
    let mut sim = camera();
    sim.odd_transport = true;
    let (_sim, endpoint) = start(sim).await;
    let device = YooseeDriver.connect(&endpoint).await.unwrap();
    let mut live = device.live().unwrap().open(ChannelId(0), StreamKind::Main).await.unwrap();
    let mut keyframe = false;
    next_until(&mut live, |packet| {
        if let nvr_device::MediaPacket::Video(video) = packet {
            keyframe = video.keyframe;
        }
        keyframe
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_password_is_rejected_once() {
    let (sim, mut endpoint) = start(camera()).await;
    endpoint.credentials.password = "wrong".into();
    let result = YooseeDriver.connect(&endpoint).await;
    assert!(matches!(result, Err(nvr_device::Error::Auth)));
    assert_eq!(sim.stats.rtsp_auth_failures.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn locked_camera_reports_that_it_wants_its_cloud() {
    let mut sim = camera();
    sim.locked = true;
    let (_sim, endpoint) = start(sim).await;
    let result = YooseeDriver.connect(&endpoint).await;
    let Err(nvr_device::Error::Protocol(message)) = result else {
        panic!("a locked camera has to give a clear protocol error");
    };
    assert!(message.contains("405"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn refuses_an_empty_address() {
    let endpoint = Endpoint {
        host: " ".into(),
        port: None,
        credentials: Credentials::default(),
        cloud: None,
        cloud_via: None,
    };
    assert!(matches!(YooseeDriver.connect(&endpoint).await, Err(nvr_device::Error::Protocol(_))));
}

#[test]
fn driver_names_are_stable() {
    let driver = YooseeDriver;
    assert_eq!(driver.id(), "yoosee");
    assert_eq!(driver.name(), "Yoosee");
    assert_eq!(driver.cloud(), None);
    assert!(driver.parse_qr("anything").is_none());
}
