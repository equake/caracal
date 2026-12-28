use std::sync::Arc;
use std::time::Duration;

use nvr_device::{ChannelId, Credentials, Driver, Endpoint, Error, MediaPacket, StreamKind};
use nvr_driver_xmeye::XmeyeDriver;
use nvr_dvrip_sim::{Clip, Settings, Sim};
use serde_json::json;

#[tokio::test]
async fn channels_without_a_camera() {
    let clip = [0, 0, 0, 1, 0x46, 1, 0, 0, 0, 1, 0x42].repeat(2);
    let clip = Arc::new(Clip::parse(&clip, 50).unwrap());
    let settings = Settings::default();
    let tell = |status: [&str; 3]| {
        let status: serde_json::Value = status.iter().map(|s| json!({ "Status": s })).collect();
        settings.changed.lock().unwrap().insert("NetWork.ChnStatus".into(), status);
    };
    tell(["Connected", "Offline", "NoConfig"]);
    let sim = Sim {
        channels: 3,
        password_hash: "tlJwpbo6".into(),
        main: clip.clone(),
        sub: clip,
        motor: false,
        ptz: None,
        events: vec![],
        event_interval: Duration::from_secs(1),
        settings: settings.clone(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(sim.serve(listener));
    let endpoint = Endpoint {
        host: "127.0.0.1".into(),
        port: Some(port),
        credentials: Credentials { username: "admin".into(), password: "".into() },
        cloud: None,
        cloud_via: None,
        account: None,
    };
    let device = XmeyeDriver.connect(&endpoint).await.unwrap();
    let live = device.live().unwrap();
    let open = async |i| live.open(ChannelId(i), StreamKind::Sub).await;

    let first = open(0).await.unwrap().next().await;
    assert!(matches!(first, Ok(Some(MediaPacket::Video(_)))));
    assert!(matches!(open(1).await.err(), Some(Error::CameraOffline)));
    assert!(matches!(open(2).await.err(), Some(Error::NoCamera)));
    // Someone connects it.
    tell(["Connected", "Offline", "Connected"]);
    assert!(open(2).await.is_ok());
    // Recorders that do not know that name still work.
    settings.changed.lock().unwrap().insert("NetWork.ChnStatus".into(), json!("?"));
    assert!(open(1).await.is_ok());
}
