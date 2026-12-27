use std::sync::atomic::{AtomicUsize, Ordering};

use nvr_arenti_sim::{Clip, Sim, serve_onvif, serve_rtsp};
use nvr_device::{Live as _, MediaPacket, MediaStream, StreamKind};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;

use super::*;
use crate::Ports;

const FAST: Pace = Pace {
    look: Duration::from_millis(100),
    look_at_other: Duration::from_secs(300),
    still_away: Duration::from_millis(150),
};

/// Its ports are the same each time it is on.
struct Place {
    onvif: u16,
    rtsp: u16,
    sim: Sim,
    on: Option<Runtime>,
}

impl Place {
    async fn new() -> Self {
        let clip = include_bytes!("../../../media/tests/data/red.h264");
        let mut sim = Sim::new("secret", Arc::new(Clip::parse(clip, 15).unwrap()));
        let ports = [nvr_arenti_sim::listener().await, nvr_arenti_sim::listener().await];
        let [onvif, rtsp] = ports.map(|p| p.unwrap().0);
        sim.rtsp_port = rtsp;
        Self { onvif, rtsp, sim, on: None }
    }

    async fn turn_on(&mut self) {
        let rt = Runtime::new().unwrap();
        let (sim, onvif, rtsp) = (self.sim.clone(), self.onvif, self.rtsp);
        let started = rt.spawn(async move {
            let bind = async |port| TcpListener::bind(("127.0.0.1", port)).await.unwrap();
            tokio::spawn(serve_onvif(sim.clone(), bind(onvif).await));
            tokio::spawn(serve_rtsp(sim, bind(rtsp).await));
        });
        started.await.unwrap();
        self.on = Some(rt);
    }

    /// Along with its connections.
    fn turn_off(&mut self) {
        self.on.take().unwrap().shutdown_background();
    }

    fn home(&self, password: &str) -> Home {
        let ports = Ports { onvif: vec![self.onvif], rtsp: self.rtsp };
        let endpoint = dev::Endpoint {
            host: "127.0.0.1".into(),
            credentials: dev::Credentials { username: "".into(), password: password.into() },
            ..dev::Endpoint::default()
        };
        Home { ports, endpoint }
    }

    async fn camera(&self, password: &str, far: &Far) -> dev::Result<Camera<Far>> {
        Camera::at_pace(FAST, self.home(password), far.clone(), "Garage").await
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some(rt) = self.on.take() {
            rt.shutdown_background();
        }
    }
}

/// The cloud, which counts what it is asked.
#[derive(Clone, Default)]
struct Far(Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<std::sync::Mutex<Vec<Reach>>>);

impl Far {
    fn asked(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

    /// Who watches by it.
    fn watched(&self) -> usize {
        self.1.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl Away for Far {
    async fn check(&self) -> dev::Result<()> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn open(&self, _: StreamKind) -> dev::Result<Box<dyn MediaStream>> {
        self.0.fetch_add(1, Ordering::Relaxed);
        self.1.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(FarStream(self.1.clone())))
    }

    async fn events(&self) -> dev::Result<Box<dyn dev::EventStream>> {
        Ok(Box::new(Only(Box::new(OneEvent))))
    }

    async fn days(&self, _: u16, _: u8, reach: Reach) -> dev::Result<Vec<u8>> {
        self.2.lock().unwrap().push(reach);
        Ok(vec![1])
    }

    async fn find(
        &self,
        _: dev::DateTime,
        _: dev::DateTime,
        reach: Reach,
    ) -> dev::Result<Vec<dev::Recording>> {
        self.2.lock().unwrap().push(reach);
        Ok(vec![])
    }

    async fn play(
        &self,
        _: &dev::Recording,
        _: dev::DateTime,
        reach: Reach,
    ) -> dev::Result<Box<dyn MediaStream>> {
        self.2.lock().unwrap().push(reach);
        Ok(Box::new(FarStream(self.1.clone())))
    }

    async fn noticed(&self, _: dev::DateTime, _: dev::DateTime) -> dev::Result<Vec<dev::Moment>> {
        Ok(vec![])
    }
}

/// Of the third camera of an account.
struct OneEvent;

#[async_trait]
impl dev::EventStream for OneEvent {
    async fn next(&mut self) -> dev::Result<Option<dev::Event>> {
        let channel = Some(dev::ChannelId(2));
        Ok(Some(dev::Event { channel, kind: dev::EventKind::Motion, active: true, at: None }))
    }
}

struct FarStream(Arc<AtomicUsize>);

impl Drop for FarStream {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[async_trait]
impl MediaStream for FarStream {
    async fn next(&mut self) -> dev::Result<Option<MediaPacket>> {
        sleep(Duration::from_millis(20)).await;
        Ok(Some(MediaPacket::Video(dev::VideoPacket {
            codec: dev::VideoCodec::H264,
            keyframe: false,
            data: Default::default(),
            fps: None,
            at: None,
        })))
    }

    fn by_cloud(&self) -> bool {
        true
    }
}

/// Whether the next picture is by the cloud, and whether it is a keyframe.
async fn next(stream: &mut dyn MediaStream) -> dev::Result<(bool, bool)> {
    loop {
        let packet = timeout(Duration::from_secs(20), stream.next()).await.expect("in time")?;
        if let MediaPacket::Video(video) = packet.expect("still on") {
            return Ok((stream.by_cloud(), video.keyframe));
        }
    }
}

async fn open(camera: &Camera<Far>) -> Box<dyn MediaStream> {
    camera.open(dev::ChannelId(0), StreamKind::Main).await.unwrap()
}

#[tokio::test]
async fn at_home_the_cloud_is_never_asked() {
    let (mut place, far) = (Place::new().await, Far::default());
    place.turn_on().await;
    let camera = place.camera("secret", &far).await.unwrap();
    assert_eq!(dev::Device::info(&camera).channels[0].name, "Garage");
    for kind in [StreamKind::Main, StreamKind::Sub] {
        let mut stream = camera.open(dev::ChannelId(0), kind).await.unwrap();
        // For longer than it takes to look around.
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(500) {
            assert!(!next(&mut *stream).await.unwrap().0);
        }
    }
    assert!(matches!(
        camera.open(dev::ChannelId(1), StreamKind::Main).await,
        Err(dev::Error::NoCamera)
    ));
    assert_eq!(far.asked(), 0);
}

#[tokio::test]
async fn recordings_do_not_leave_home() {
    let (mut place, far) = (Place::new().await, Far::default());
    place.turn_on().await;
    let camera = place.camera("secret", &far).await.unwrap();
    let recordings = dev::Device::recordings(&camera).unwrap();
    let (channel, at) = (dev::ChannelId(0), dev::time_at(1_800_000_000));
    let recording = dev::Recording {
        id: String::new(),
        from: at,
        to: at,
        kind: dev::RecordingKind::Other,
        bytes: None,
    };
    recordings.days(channel, 2026, 1).await.unwrap();
    recordings.find(channel, at, at).await.unwrap();
    drop(recordings.play(channel, &recording, at).await.unwrap());
    let asked = || std::mem::take(&mut *far.2.lock().unwrap());
    assert_eq!(asked(), [Reach::OnlyLocal; 3]);
    place.turn_off();
    recordings.days(channel, 2026, 1).await.unwrap();
    assert_eq!(asked(), [Reach::All]);
    assert!(recordings.days(dev::ChannelId(1), 2026, 1).await.is_err());
}

#[tokio::test]
async fn events_are_of_the_only_channel() {
    let (mut place, far) = (Place::new().await, Far::default());
    place.turn_on().await;
    let camera = place.camera("secret", &far).await.unwrap();
    let mut events = dev::Device::events(&camera).unwrap().open().await.unwrap();
    assert_eq!(events.next().await.unwrap().unwrap().channel, Some(dev::ChannelId(0)));
}

#[tokio::test]
async fn a_refused_password_does_not_lead_to_the_cloud() {
    let (mut place, far) = (Place::new().await, Far::default());
    place.turn_on().await;
    assert!(matches!(place.camera("wrong", &far).await, Err(dev::Error::Auth)));
    assert_eq!(place.sim.stats.refused.load(Ordering::Relaxed), 1);
    assert_eq!(far.asked(), 0);
}

#[tokio::test]
async fn returns_home_without_a_cut() {
    let (mut place, far) = (Place::new().await, Far::default());
    let camera = place.camera("secret", &far).await.unwrap();
    let mut stream = open(&camera).await;
    let mut other = open(&camera).await;
    for _ in 0..20 {
        assert!(next(&mut *stream).await.unwrap().0);
    }
    assert_eq!(far.watched(), 2);
    place.turn_on().await;
    // No error on the way, and it starts with a picture that needs no other.
    let first = loop {
        let (by_cloud, keyframe) = next(&mut *stream).await.unwrap();
        if !by_cloud {
            break keyframe;
        }
    };
    assert!(first);
    while next(&mut *other).await.unwrap().0 {}
    assert_eq!(far.watched(), 0);
    let asked = far.asked();
    assert!(!next(&mut *open(&camera).await).await.unwrap().0);
    assert_eq!(far.asked(), asked);
}

#[tokio::test]
async fn leaves_home_and_comes_back() {
    let (mut place, far) = (Place::new().await, Far::default());
    place.turn_on().await;
    let camera = place.camera("secret", &far).await.unwrap();
    let mut stream = open(&camera).await;
    assert!(!next(&mut *stream).await.unwrap().0);
    place.turn_off();
    // The one who watches then opens it again.
    while let Ok(Some(_)) = stream.next().await {}
    let mut stream = open(&camera).await;
    assert!(next(&mut *stream).await.unwrap().0);
    place.turn_on().await;
    while next(&mut *stream).await.unwrap().0 {}
    assert_eq!(far.watched(), 0);
}

#[tokio::test]
async fn a_stranger_at_the_address_gets_one_login() {
    let (mut place, far) = (Place::new().await, Far::default());
    let camera = place.camera("secret", &far).await.unwrap();
    let mut stream = open(&camera).await;
    // Another camera, with another password.
    place.sim.password = "other".into();
    place.turn_on().await;
    for _ in 0..50 {
        assert!(next(&mut *stream).await.unwrap().0);
    }
    assert_eq!(place.sim.stats.refused.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn stops_looking_when_nobody_watches() {
    let (place, far) = (Place::new().await, Far::default());
    let camera = place.camera("secret", &far).await.unwrap();
    drop(open(&camera).await);
    sleep(Duration::from_millis(50)).await;
    assert_eq!(far.watched(), 0);
    assert_eq!(Arc::strong_count(&camera.ways), 1);
}
