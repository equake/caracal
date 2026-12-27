use std::sync::{Arc, Mutex};
use std::time::Duration;

use nvr_dahua::binary::DhipConnection;
use nvr_dahua::discovery::{self, Found};
use nvr_dahua_sim::{
    PtzCommand, Sim, SimAuth, SimClip, SimCodec, SimEvent, Stats, answer_discovery,
    discovery_socket, listener, serve_http, serve_rpc2, serve_rtsp,
};
use nvr_device::{
    AudioCodec, ChannelId, Credentials, Driver, Endpoint, Error, EventKind, EventStream, Move,
    PtzAction, StreamKind, VideoCodec,
};
use nvr_driver_dahua::DahuaDriver;
use tokio::net::UdpSocket;
use tokio::time::timeout;

fn endpoint(host: &str, port: u16, password: &str) -> Endpoint {
    Endpoint {
        host: host.into(),
        port: Some(port),
        credentials: Credentials { username: "admin".into(), password: password.into() },
        cloud: None,
        cloud_via: None,
        account: None,
    }
}

fn test_clip(codec: SimCodec) -> Arc<SimClip> {
    let data: &[u8] = match codec {
        SimCodec::H264 => include_bytes!("../../media/tests/data/red.h264"),
        SimCodec::H265 => include_bytes!("../../media/tests/data/red.h265"),
    };
    Arc::new(SimClip::parse(data, 15).expect("test clip"))
}

fn with_test_clips(mut sim: Sim) -> Sim {
    if sim.video.frames.is_empty() {
        sim.video = test_clip(sim.video.codec);
    }
    if sim.sub_video.frames.is_empty() {
        sim.sub_video = test_clip(sim.sub_video.codec);
    }
    sim
}

async fn start_http_rtsp(sim: Sim) -> (u16, u16, Sim) {
    let (http_addr, http_listener) = listener().await.unwrap();
    let (rtsp_addr, rtsp_listener) = listener().await.unwrap();
    let mut sim = with_test_clips(sim);
    sim.rtsp_port = Some(rtsp_addr.port());
    let same = sim.clone();
    tokio::spawn(serve_http(sim.clone(), http_listener));
    tokio::spawn(serve_rtsp(sim, rtsp_listener));
    (http_addr.port(), rtsp_addr.port(), same)
}

async fn wait_ptz(stats: &Arc<Stats>, count: usize) -> Vec<PtzCommand> {
    for _ in 0..200 {
        let commands = stats.ptz_commands.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if commands.len() >= count {
            return commands;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("waited too long for PTZ commands");
}

async fn next_event(events: &mut Box<dyn EventStream>) -> nvr_device::Event {
    timeout(Duration::from_secs(3), events.next()).await.unwrap().unwrap().unwrap()
}

#[tokio::test]
async fn modern_dahua_connects_and_streams() {
    let mut sim = Sim::modern();
    sim.ptz_motor = Some(true);
    sim.presets = vec![4, 1];
    let (http_port, _, sim) = start_http_rtsp(sim).await;
    let driver = DahuaDriver::default();
    let device = driver.connect(&endpoint("127.0.0.1", http_port, "secret")).await.unwrap();
    assert_eq!(device.info().model, "IPC-HFW5442");
    assert_eq!(device.info().channels.len(), 1);
    let channel = &device.info().channels[0];
    assert_eq!(channel.name, "Driveway");
    assert_eq!(channel.moves, Some(true));
    assert_eq!(channel.presets, [1, 4]);

    let mut stream = device.live().unwrap().open(ChannelId(0), StreamKind::Main).await.unwrap();
    let mut got_video = false;
    let mut got_audio = false;
    for _ in 0..30 {
        let packet = timeout(Duration::from_secs(3), stream.next())
            .await
            .expect("media timeout")
            .unwrap()
            .unwrap();
        match packet {
            nvr_device::MediaPacket::Video(v) => {
                if !got_video {
                    assert_eq!(v.codec, VideoCodec::H265);
                    assert!(v.keyframe, "first synthetic frame is IDR");
                    assert!(v.data.windows(4).any(|w| w == [0, 0, 0, 1]));
                }
                got_video = true;
            }
            nvr_device::MediaPacket::Audio(a) => {
                assert_eq!(a.codec, AudioCodec::PcmAlaw);
                assert_eq!(a.sample_rate, 8000);
                assert!(!a.data.is_empty());
                got_audio = true;
            }
        }
        if got_video && got_audio {
            break;
        }
    }
    assert!(got_video && got_audio, "video={got_video} audio={got_audio}");
    assert_eq!(sim.stats.rtsp_describes.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[tokio::test]
async fn intelbras_legacy_basic_rtsp_and_old_api() {
    let mut sim = Sim::intelbras_legacy();
    sim.channels = vec!["Portão|Rua".into(), "Fundos".into()];
    let (http_port, _, sim) = start_http_rtsp(sim).await;
    let driver = DahuaDriver::default();
    let device = driver.connect(&endpoint("127.0.0.1", http_port, "secret")).await.unwrap();
    assert_eq!(device.info().model, "MHDX 1316");
    assert_eq!(device.info().channels.len(), 2);
    assert_eq!(device.info().channels[0].name, "Portão Rua");
    assert_eq!(device.info().channels[1].name, "Fundos");
    // Recorders cannot tell about motors.
    assert_eq!(device.info().channels[0].moves, None);

    let mut stream = device.live().unwrap().open(ChannelId(0), StreamKind::Sub).await.unwrap();
    let packet = timeout(Duration::from_secs(3), stream.next()).await.unwrap().unwrap().unwrap();
    match packet {
        nvr_device::MediaPacket::Video(v) => {
            assert_eq!(v.codec, VideoCodec::H264);
            assert!(v.keyframe);
        }
        other => panic!("expected video, got {other:?}"),
    }
    assert_eq!(sim.stats.rtsp_describes.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[tokio::test]
async fn basic_http_authentication_fallback() {
    let mut sim = Sim::modern();
    sim.http_auth = SimAuth::Basic;
    let (http_port, _, sim) = start_http_rtsp(sim).await;
    let driver = DahuaDriver::default();
    let device = driver.connect(&endpoint("127.0.0.1", http_port, "secret")).await.unwrap();
    assert_eq!(device.info().channels.len(), 1);
    assert_eq!(sim.stats.http_auth_failures.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[tokio::test]
async fn partial_nvr_reports_missing_capabilities_and_events_unsupported() {
    let mut sim = Sim::partial_nvr();
    sim.rtsp_bad_channels = vec![2];
    let (http_port, _, _) = start_http_rtsp(sim).await;
    let driver = DahuaDriver::default();
    let device = driver.connect(&endpoint("127.0.0.1", http_port, "secret")).await.unwrap();
    assert_eq!(device.info().channels.len(), 4);
    assert_eq!(device.info().channels[0].name, "CH1");
    assert_eq!(device.info().channels[1].name, "CH2");
    assert_eq!(device.info().channels[2].name, "CH3");
    assert_eq!(device.info().channels[3].name, "CH4");

    let events = device.events().unwrap().open().await;
    assert!(matches!(events, Err(Error::Unsupported)));
    let bad = device.live().unwrap().open(ChannelId(1), StreamKind::Main).await;
    assert!(matches!(bad, Err(Error::CameraOffline)));
}

#[tokio::test]
async fn ptz_maps_actions_and_diagonals() {
    let sim = Sim::default();
    let (http_port, _, sim) = start_http_rtsp(sim).await;
    let driver = DahuaDriver::default();
    let device = driver.connect(&endpoint("127.0.0.1", http_port, "secret")).await.unwrap();
    let mut ptz = device.ptz().unwrap().open(ChannelId(2)).await.unwrap();
    ptz.act(PtzAction::Start(Move::Up, 5)).await.unwrap();
    ptz.act(PtzAction::Stop(Move::Up)).await.unwrap();
    ptz.act(PtzAction::GoTo(7)).await.unwrap();
    ptz.act(PtzAction::Start(Move::LeftUp, 99)).await.unwrap();
    ptz.act(PtzAction::Start(Move::ZoomIn, 4)).await.unwrap();
    ptz.act(PtzAction::Start(Move::ZoomOut, 4)).await.unwrap();
    ptz.act(PtzAction::Start(Move::FocusNear, 3)).await.unwrap();
    let commands = wait_ptz(&sim.stats, 7).await;
    assert_eq!(
        commands[0],
        PtzCommand {
            action: "start".into(),
            channel: 3,
            code: "Up".into(),
            arg1: 0,
            arg2: 5,
            arg3: 0
        }
    );
    assert_eq!(
        commands[1],
        PtzCommand {
            action: "stop".into(),
            channel: 3,
            code: "Up".into(),
            arg1: 0,
            arg2: 0,
            arg3: 0
        }
    );
    assert_eq!(commands[2].code, "GotoPreset");
    assert_eq!((commands[2].arg1, commands[2].arg2, commands[2].arg3), (0, 7, 0));
    assert_eq!((commands[3].code.as_str(), commands[3].arg1, commands[3].arg2), ("LeftUp", 8, 8));
    assert_eq!(commands[4].code, "ZoomTele");
    assert_eq!(commands[5].code, "ZoomWide");
    assert_eq!(commands[6].code, "FocusNear");
    assert!(matches!(ptz.act(PtzAction::GoTo(0)).await, Err(Error::Protocol(_))));
}

#[tokio::test]
async fn events_map_start_stop_and_pulse() {
    let sim = Sim {
        channels: vec!["Cam".into()],
        events: vec![
            SimEvent { channel: 0, code: "VideoMotion", action: "Start" },
            SimEvent { channel: 0, code: "VideoMotion", action: "Stop" },
            SimEvent { channel: 0, code: "AlarmLocal", action: "Pulse" },
            SimEvent { channel: 0, code: "FaceRecognition", action: "Start" },
            SimEvent { channel: 0, code: "GuessWhat", action: "Start" },
        ],
        ..Default::default()
    };
    let (http_port, _, _) = start_http_rtsp(sim).await;
    let driver = DahuaDriver::default();
    let device = driver.connect(&endpoint("127.0.0.1", http_port, "secret")).await.unwrap();
    let mut events = device.events().unwrap().open().await.unwrap();
    let first = next_event(&mut events).await;
    assert_eq!(
        (first.channel, first.kind, first.active),
        (Some(ChannelId(0)), EventKind::Motion, true)
    );
    let second = next_event(&mut events).await;
    assert_eq!((second.kind, second.active), (EventKind::Motion, false));
    let pulse_start = next_event(&mut events).await;
    assert_eq!((pulse_start.kind, pulse_start.active), (EventKind::Sensor, true));
    let pulse_stop = next_event(&mut events).await;
    assert_eq!((pulse_stop.kind, pulse_stop.active), (EventKind::Sensor, false));
    let face = next_event(&mut events).await;
    assert_eq!(face.kind, EventKind::Person);
    let other = next_event(&mut events).await;
    assert_eq!(other.kind, EventKind::Other("GuessWhat".into()));
}

#[tokio::test]
async fn events_of_devices_without_the_older_endpoint() {
    let sim = Sim {
        channels: vec!["Cam".into()],
        legacy_events: false,
        events: vec![
            SimEvent { channel: 2, code: "VideoMotion", action: "Start" },
            SimEvent { channel: 2, code: "VideoMotion", action: "Stop" },
        ],
        ..Default::default()
    };
    let (http_port, _, _) = start_http_rtsp(sim).await;
    let driver = DahuaDriver::default();
    let device = driver.connect(&endpoint("127.0.0.1", http_port, "secret")).await.unwrap();
    let mut events = device.events().unwrap().open().await.unwrap();
    for active in [true, false] {
        let event = next_event(&mut events).await;
        assert_eq!(
            (event.channel, event.kind, event.active),
            (Some(ChannelId(2)), EventKind::Motion, active)
        );
    }
}

#[tokio::test]
async fn retries_stale_nonces_once_without_breaking_connection() {
    let mut sim = Sim::modern();
    sim.http_stale_nonce_once = true;
    sim.rtsp_stale_nonce_once = true;
    let (http_port, _, sim) = start_http_rtsp(sim).await;
    let driver = DahuaDriver::default();
    let device = driver.connect(&endpoint("127.0.0.1", http_port, "secret")).await.unwrap();
    let mut stream = device.live().unwrap().open(ChannelId(0), StreamKind::Main).await.unwrap();
    let packet = timeout(Duration::from_secs(3), stream.next()).await.unwrap().unwrap().unwrap();
    assert!(matches!(packet, nvr_device::MediaPacket::Video(_)));
    assert_eq!(sim.stats.http_auth_failures.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(sim.stats.rtsp_auth_failures.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[tokio::test]
async fn permission_denied_after_login_is_forbidden_not_auth() {
    let sim = Sim { forbid_ptz: true, ..Default::default() };
    let (http_port, _, _) = start_http_rtsp(sim).await;
    let driver = DahuaDriver::new();
    let device = driver.connect(&endpoint("127.0.0.1", http_port, "secret")).await.unwrap();
    let mut ptz = device.ptz().unwrap().open(ChannelId(0)).await.unwrap();
    let result = ptz.act(PtzAction::Start(Move::Up, 5)).await;
    assert!(matches!(result, Err(Error::Forbidden)));
}

#[tokio::test]
async fn wrong_password_is_auth_and_does_not_fall_back() {
    let (http_addr, http_listener) = listener().await.unwrap();
    let (rpc_addr, rpc_listener) = listener().await.unwrap();
    let sim = Sim::default();
    tokio::spawn(serve_http(sim.clone(), http_listener));
    tokio::spawn(serve_rpc2(sim.clone(), rpc_listener));
    let driver = DahuaDriver::default();
    let result = driver.connect(&endpoint("127.0.0.1", http_addr.port(), "wrong")).await;
    assert!(matches!(result, Err(Error::Auth)));
    assert_eq!(sim.stats.http_auth_failures.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(sim.stats.rpc2_connections.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(sim.stats.rpc2_logins.load(std::sync::atomic::Ordering::Relaxed), 0);
    let _ = rpc_addr;
}

#[tokio::test]
async fn no_http_falls_back_to_rpc2_and_keeps_rtsp() {
    let (rtsp_addr, rtsp_listener) = listener().await.unwrap();
    let (rpc_addr, rpc_listener) = listener().await.unwrap();
    let sim = with_test_clips(Sim { rtsp_port: Some(rtsp_addr.port()), ..Default::default() });
    tokio::spawn(serve_rtsp(sim.clone(), rtsp_listener));
    tokio::spawn(serve_rpc2(sim.clone(), rpc_listener));

    // The HTTP probe hits the RPC2 port and fails at the framing level, then falls back to
    // RPC2 on the same configured port.
    let driver = DahuaDriver::default();
    let device = driver.connect(&endpoint("127.0.0.1", rpc_addr.port(), "secret")).await.unwrap();
    assert_eq!(device.info().model, "MHDX 1316");
    assert_eq!(device.info().channels.len(), 4);
    assert_eq!(device.info().channels[0].name, "Front");
    assert!(device.ptz().is_none());
    assert!(device.events().is_none());
    let mut stream = device.live().unwrap().open(ChannelId(0), StreamKind::Main).await.unwrap();
    let packet = timeout(Duration::from_secs(3), stream.next()).await.unwrap().unwrap().unwrap();
    assert!(matches!(packet, nvr_device::MediaPacket::Video(_)));

    // Also when it could be looked for on a cloud, where this number is not.
    let mut with_cloud = endpoint("127.0.0.1", rpc_addr.port(), "secret");
    with_cloud.cloud = Some("no-such-number".into());
    let device = driver.connect(&with_cloud).await.unwrap();
    assert_eq!(device.info().channels.len(), 4);
    assert_eq!(device.info().cloud_via, None);

    // Keepalive is part of the RPC2 session layer.
    let mut conn = DhipConnection::connect("127.0.0.1", rpc_addr.port()).await.unwrap();
    conn.login("admin", "secret").await.unwrap();
    conn.keep_alive().await.unwrap();
    assert!(sim.stats.rpc2_keepalives.load(std::sync::atomic::Ordering::Relaxed) >= 1);

    // Wrong password on RPC2 is also an auth error.
    let mut bad = DhipConnection::connect("127.0.0.1", rpc_addr.port()).await.unwrap();
    assert!(matches!(bad.login("admin", "wrong").await, Err(nvr_dahua::Error::Login(_))));
}

#[tokio::test]
async fn rpc2_keeps_working_after_wrong_password_attempt() {
    let (rpc_addr, rpc_listener) = listener().await.unwrap();
    let sim = Sim::default();
    tokio::spawn(serve_rpc2(sim.clone(), rpc_listener));
    let mut conn = DhipConnection::connect("127.0.0.1", rpc_addr.port()).await.unwrap();
    assert!(conn.login("admin", "wrong").await.is_err());
    let mut ok = DhipConnection::connect("127.0.0.1", rpc_addr.port()).await.unwrap();
    ok.login("admin", "secret").await.unwrap();
    let reply = ok.call("magicBox.getDeviceType", serde_json::json!({})).await.unwrap();
    assert_eq!(reply["params"]["type"], "MHDX 1316");
}

#[tokio::test]
async fn recordings_search_days_and_finite_playback() {
    let (http_port, _, sim) = start_http_rtsp(Sim::default()).await;
    let device =
        DahuaDriver::default().connect(&endpoint("127.0.0.1", http_port, "secret")).await.unwrap();
    let recordings = device.recordings().expect("recordings capability");
    let at = |day, hour, minute, second| nvr_device::DateTime {
        year: 2026,
        month: 1,
        day,
        hour,
        minute,
        second,
    };

    assert_eq!(recordings.days(ChannelId(0), 2026, 1).await.unwrap(), [1, 2]);
    assert!(recordings.days(ChannelId(0), 2026, 2).await.unwrap().is_empty());
    assert_eq!(sim.stats.active_finders.load(std::sync::atomic::Ordering::Relaxed), 0);

    let files = recordings.find(ChannelId(0), at(1, 0, 0, 0), at(2, 0, 0, 0)).await.unwrap();
    assert_eq!(files.len(), 5, "{files:?}");
    use nvr_device::RecordingKind::*;
    assert_eq!(
        files.iter().map(|file| file.kind).collect::<Vec<_>>(),
        [Continuous, Motion, Alarm, Manual, Continuous]
    );
    assert_eq!(files[0].from, at(1, 8, 0, 0));
    assert_eq!(files[4].from, at(1, 23, 59, 58));
    assert_eq!(files[4].to, at(2, 0, 0, 2));
    assert!(files.iter().all(|file| file.bytes.is_none()));
    assert_eq!(sim.stats.active_finders.load(std::sync::atomic::Ordering::Relaxed), 0);

    let second_day = recordings.find(ChannelId(0), at(2, 0, 0, 0), at(3, 0, 0, 0)).await.unwrap();
    assert_eq!(second_day.len(), 2, "cross-midnight file belongs to both days");

    let recording = files[0].clone();
    let mut stream = recordings.play(ChannelId(0), &recording, recording.from).await.unwrap();
    let mut video_frames = 0;
    loop {
        let packet = timeout(Duration::from_secs(3), stream.next())
            .await
            .expect("playback timeout")
            .unwrap();
        let Some(packet) = packet else { break };
        if let nvr_device::MediaPacket::Video(video) = packet {
            if video.keyframe {
                assert!(video.at.is_some(), "every keyframe needs an absolute timestamp");
            }
            assert_eq!(video.fps, Some(15));
            if video_frames == 0 {
                assert!(video.keyframe);
                assert_eq!(video.at, Some(recording.from));
            }
            video_frames += 1;
        }
        assert!(video_frames < 100, "VOD did not finish");
    }
    assert!(video_frames > 0);
    drop(stream);
    for _ in 0..100 {
        if sim.stats.active_playbacks.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(sim.stats.active_playbacks.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[tokio::test]
async fn playback_without_absolute_clock_is_unsupported() {
    let sim = Sim { playback_no_clock: true, ..Default::default() };
    let (http_port, _, _) = start_http_rtsp(sim).await;
    let device =
        DahuaDriver::default().connect(&endpoint("127.0.0.1", http_port, "secret")).await.unwrap();
    let recordings = device.recordings().unwrap();
    let from = nvr_device::DateTime { year: 2026, month: 1, day: 1, hour: 0, minute: 0, second: 0 };
    let to = nvr_device::DateTime { day: 2, ..from };
    let files = recordings.find(ChannelId(0), from, to).await.unwrap();
    let mut stream = recordings.play(ChannelId(0), &files[0], files[0].from).await.unwrap();
    let mut unsupported = false;
    for _ in 0..10 {
        match timeout(Duration::from_secs(3), stream.next()).await.unwrap() {
            Err(Error::Unsupported) => {
                unsupported = true;
                break;
            }
            Err(e) => panic!("unexpected playback error: {e}"),
            Ok(None) => break,
            Ok(Some(_)) => {}
        }
    }
    assert!(unsupported, "playback without a clock must not invent timestamps");
}

#[tokio::test]
async fn discovery_reports_http_port_and_ignores_other_probe_destinations() {
    let sim_socket = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
    let sim = Sim {
        discovery_http_port: 8080,
        discovery_private_port: 37777,
        discovery_reported_ip: Some("192.168.0.100".into()),
        ..Default::default()
    };
    let sim_addr = sim_socket.local_addr().unwrap();
    tokio::spawn(answer_discovery(sim, sim_socket));
    let client = discovery_socket().await.unwrap();
    let found = Arc::new(Mutex::new(Vec::<Found>::new()));
    let out = found.clone();
    discovery::search_with(client, &[sim_addr], Duration::from_millis(300), move |device| {
        out.lock().unwrap().push(device)
    })
    .await
    .unwrap();
    let found = found.lock().unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    let device = &found[0];
    assert_eq!(device.name, "Sim NVR");
    assert_eq!(device.host, "192.168.0.100");
    assert_eq!(device.http_port, Some(8080));
    assert_eq!(device.private_port, Some(37777));
    assert_eq!(device.device_type.as_deref(), Some("MHDX 1316"));
}
