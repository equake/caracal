use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nvr_arenti_sim::{Clip, Login, Sim, listener, serve_onvif, serve_rtsp};
use nvr_device::{
    AudioCodec, ChannelId, Credentials, Device, Driver as _, Endpoint, Error, MediaPacket,
    StreamKind, VideoCodec,
};
use nvr_driver_arenti::ArentiDriver;

fn sim() -> Sim {
    let clip = Clip::parse(include_bytes!("../../media/tests/data/red.h264"), 15).unwrap();
    Sim::new("secret", Arc::new(clip))
}

/// The ports of both sides. ONVIF is refused if it is off.
async fn start(mut sim: Sim, onvif: bool) -> (u16, u16) {
    let (rtsp_port, rtsp) = listener().await.unwrap();
    let (onvif_port, listener) = listener().await.unwrap();
    sim.rtsp_port = rtsp_port;
    if onvif {
        tokio::spawn(serve_onvif(sim.clone(), listener));
    }
    tokio::spawn(serve_rtsp(sim, rtsp));
    (onvif_port, rtsp_port)
}

async fn connect(ports: (u16, u16), password: &str) -> Result<Arc<dyn Device>, Error> {
    let endpoint = Endpoint {
        host: "127.0.0.1".into(),
        credentials: Credentials { username: String::new(), password: password.into() },
        ..Endpoint::default()
    };
    ArentiDriver::on_ports(vec![ports.0], ports.1).connect(&endpoint).await
}

/// Waits for a picture and for sound.
async fn watch(device: &dyn Device, kind: StreamKind) {
    let mut stream = device.live().unwrap().open(ChannelId(0), kind).await.unwrap();
    let (mut picture, mut sound) = (false, false);
    let both = async {
        while !(picture && sound) {
            match stream.next().await.unwrap().expect("still on") {
                MediaPacket::Video(v) => {
                    assert_eq!(v.codec, VideoCodec::H264);
                    picture |= v.keyframe;
                }
                MediaPacket::Audio(a) => {
                    assert_eq!((a.codec, a.sample_rate), (AudioCodec::PcmMulaw, 8000));
                    sound = true;
                }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), both).await.unwrap();
}

#[tokio::test]
async fn shows_both_streams_with_sound() {
    // The clock of a camera is often wrong.
    let sim = Sim { clock: -40_000, ..sim() };
    let device = connect(start(sim.clone(), true).await, "secret").await.unwrap();
    assert_eq!(device.info().model, "Speed 12T");
    assert_eq!(device.info().channels.len(), 1);
    assert_eq!(device.info().channels[0].moves, None);
    assert!(device.ptz().is_none() && device.events().is_none());
    assert!(device.recordings().is_none() && device.details().is_none());
    watch(&*device, StreamKind::Main).await;
    watch(&*device, StreamKind::Sub).await;
    let other = device.live().unwrap().open(ChannelId(1), StreamKind::Main).await;
    assert!(matches!(other, Err(Error::NoCamera)));
    assert_eq!(sim.stats.refused.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn logs_in_over_http_if_asked() {
    let sim = Sim { login: Login::Http, ..sim() };
    let device = connect(start(sim.clone(), true).await, "secret").await.unwrap();
    watch(&*device, StreamKind::Main).await;
    assert_eq!(sim.stats.refused.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn sends_a_wrong_password_only_once() {
    for (login, onvif) in [(Login::Message, true), (Login::Http, true), (Login::Http, false)] {
        let sim = Sim { login, ..sim() };
        let refused = connect(start(sim.clone(), onvif).await, "wrong").await;
        assert!(matches!(refused, Err(Error::Auth)), "{login:?}");
        assert_eq!(sim.stats.refused.load(Ordering::Relaxed), 1, "{login:?} {onvif}");
    }
}

#[tokio::test]
async fn one_stream_serves_for_both() {
    let mut sim = sim();
    sim.profiles.truncate(1);
    let device = connect(start(sim, true).await, "secret").await.unwrap();
    watch(&*device, StreamKind::Sub).await;
}

#[tokio::test]
async fn takes_the_usual_stream_without_onvif() {
    let sim = sim();
    let device = connect(start(sim.clone(), false).await, "secret").await.unwrap();
    assert_eq!(device.info().model, "Arenti / Laxihub");
    watch(&*device, StreamKind::Main).await;
    assert_eq!(sim.stats.onvif.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn tells_when_onvif_is_off() {
    let (closed, _) = listener().await.unwrap();
    let error = connect((closed, closed), "secret").await.err().unwrap();
    assert!(error.to_string().contains("turn it on"), "{error}");
    assert!(!error.is_final());
}
