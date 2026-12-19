use std::sync::Arc;
use std::time::Duration;

use nvr_dvrip::{Alarm, Codec, Connection, Error, Frame, Move, StreamType};
use nvr_dvrip_sim::{Clip, PtzCommand, Sim};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

fn clip(aud: u8, sps: u8, size: usize) -> Clip {
    let start = |nal: u8| [0, 0, 0, 1, nal];
    let key = [&start(aud)[..], &start(sps), &vec![7; size]].concat();
    let delta = [&start(aud)[..], &vec![8; size]].concat();
    Clip::parse(&[key, delta].concat(), 100).unwrap()
}

async fn start() -> TcpStream {
    start_with(false, None).await
}

async fn start_with(motor: bool, ptz: Option<UnboundedSender<PtzCommand>>) -> TcpStream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let sim = Sim {
        channels: 9,
        password_hash: "tlJwpbo6".into(),
        // Larger than one message, so frames are split across several.
        main: Arc::new(clip(0x46, 0x42, 50_000)),
        sub: Arc::new(clip(0x09, 0x67, 300)),
        motor,
        ptz,
        events: if motor {
            vec![(1, "VideoMotion", true), (1, "VideoMotion", false)]
        } else {
            vec![]
        },
        event_interval: Duration::from_millis(10),
        settings: Default::default(),
    };
    tokio::spawn(sim.serve(listener));
    TcpStream::connect(addr).await.unwrap()
}

#[tokio::test]
async fn wrong_password_is_a_login_error() {
    let r = Connection::login(start().await, "admin", "nope").await;
    assert!(matches!(r, Err(Error::Login(203))));
}

#[tokio::test]
async fn login_titles_and_errors() {
    let mut c = Connection::login(start().await, "admin", "").await.unwrap();
    assert_eq!((c.info().channels, c.info().device_type.as_str()), (9, "HVR"));
    assert_eq!(c.channel_titles().await.unwrap()[8], "Cam 9");
    assert!(matches!(c.request(1020, "Bogus", None).await, Err(Error::Ret(607))));
}

#[tokio::test]
async fn live_video() {
    for (stream, expected, size) in
        [(StreamType::Main, Codec::H265, 50_005), (StreamType::Extra1, Codec::H264, 305)]
    {
        let c = Connection::login(start().await, "admin", "").await.unwrap();
        let mut m = c.monitor(0, stream).await.unwrap();
        let mut keys = vec![];
        while keys.len() < 4 {
            if let Frame::Video { codec, key, data, .. } = m.next_frame().await.unwrap().unwrap() {
                assert_eq!(codec, expected);
                assert_eq!(data.len(), if key { size + 5 } else { size });
                keys.push(key);
            }
        }
        assert_eq!(keys, [true, false, true, false]);
    }
}

#[tokio::test]
async fn search() {
    use nvr_dvrip::{Found, search_with};
    use tokio::net::UdpSocket;

    let device = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = device.local_addr().unwrap();
    tokio::spawn(nvr_dvrip_sim::answer_searches(device, None, "Garage", 8000));

    let mut found = Vec::new();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    // Long enough for a second request, whose answer must not count twice. An
    // unreachable target must not spoil the search either.
    let targets = ["[::1]:9".parse().unwrap(), address];
    search_with(socket, &targets, Duration::from_millis(1500), |d| found.push(d)).await.unwrap();
    assert_eq!(found, [Found { ip: address.ip(), port: 8000, name: "Garage".into() }]);
}

#[tokio::test]
async fn ptz() {
    let mut c = Connection::login(start().await, "admin", "").await.unwrap();
    assert_eq!(c.hardware().await.unwrap().as_deref(), Some("SIM_CAMERA"));
    assert_eq!(c.motor().await.unwrap(), (false, vec![]));

    let (sender, mut commands) = unbounded_channel();
    let mut c = Connection::login(start_with(true, Some(sender)).await, "admin", "").await.unwrap();
    assert_eq!(c.motor().await.unwrap(), (true, vec![1, 3]));
    let mut ptz = c.ptz(4);
    ptz.start(Move::LeftUp, 20).await.unwrap();
    ptz.stop(Move::LeftUp).await.unwrap();
    ptz.go_to(3).await.unwrap();
    for (command, preset, step) in
        [("DirectionLeftUp", 65535, 8), ("DirectionLeftUp", -1, 5), ("GotoPreset", 3, 5)]
    {
        let expected = PtzCommand { channel: 4, command: command.into(), preset, step };
        assert_eq!(commands.recv().await, Some(expected));
    }
}

#[tokio::test]
async fn alarms() {
    let c = Connection::login(start_with(true, None).await, "admin", "").await.unwrap();
    let mut alarms = c.alarms().await.unwrap();
    for active in [true, false, true] {
        let expected = Alarm {
            channel: Some(1),
            event: "VideoMotion".into(),
            active,
            at: Some("2026-01-01 00:00:00".into()),
        };
        assert_eq!(alarms.next_alarm().await.unwrap(), Some(expected));
    }
    let c = Connection::login(start().await, "admin", "").await.unwrap();
    let refused = c.alarms().await.unwrap().next_alarm().await;
    assert!(matches!(refused, Err(Error::Ret(607))), "{refused:?}");
}
