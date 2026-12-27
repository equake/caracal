use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use nvr_dahua_sim::{Sim, SimClip, SimCodec, listener, serve_http, serve_rtsp};
use nvr_device::{ChannelId, Credentials, Device, Driver, Endpoint};
use nvr_driver_dahua::DahuaDriver;
use nvr_playback::{Clip, Download, Progress};

fn clip(codec: SimCodec) -> Arc<SimClip> {
    let data: &[u8] = match codec {
        SimCodec::H264 => include_bytes!("../../media/tests/data/red.h264"),
        SimCodec::H265 => include_bytes!("../../media/tests/data/red.h265"),
    };
    Arc::new(SimClip::parse(data, 15).unwrap())
}

async fn device() -> Arc<dyn Device> {
    let (http, http_listener) = listener().await.unwrap();
    let (rtsp, rtsp_listener) = listener().await.unwrap();
    let sim = Sim {
        video: clip(SimCodec::H264),
        sub_video: clip(SimCodec::H264),
        rtsp_port: Some(rtsp.port()),
        ..Default::default()
    };
    tokio::spawn(serve_http(sim.clone(), http_listener));
    tokio::spawn(serve_rtsp(sim, rtsp_listener));
    let endpoint = Endpoint {
        host: "127.0.0.1".into(),
        port: Some(http.port()),
        credentials: Credentials { username: "admin".into(), password: "secret".into() },
        cloud: None,
        cloud_via: None,
        account: None,
    };
    DahuaDriver::default().connect(&endpoint).await.unwrap()
}

async fn wait(download: Download) -> Progress {
    for _ in 0..400 {
        match download.progress() {
            Progress::Running(_) => tokio::time::sleep(Duration::from_millis(25)).await,
            done => return done,
        }
    }
    panic!("Dahua download did not finish");
}

fn probe(path: &Path) -> Vec<(String, f64, u64)> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-show_entries"])
        .arg("stream=codec_name,duration,nb_read_frames")
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| {
            let fields: Vec<_> = line.split(',').collect();
            (fields[0].to_owned(), fields[1].parse().unwrap(), fields[2].parse().unwrap())
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn dahua_playback_becomes_a_complete_mp4() {
    let device = device().await;
    let recordings = device.recordings().unwrap();
    let from = nvr_device::DateTime { year: 2026, month: 1, day: 1, hour: 0, minute: 0, second: 0 };
    let to = nvr_device::DateTime { day: 2, ..from };
    let files = recordings.find(ChannelId(0), from, to).await.unwrap();
    let recording = files[0].clone();
    assert_eq!(recording.to.second, 4);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("part.mp4");
    let kept = dir.path().join("kept.mp4");
    let keep = {
        let kept = kept.clone();
        move |from: &Path| std::fs::rename(from, &kept).map(|()| kept).map_err(|e| e.to_string())
    };
    let download = Download::start(
        &tokio::runtime::Handle::current(),
        device,
        ChannelId(0),
        Clip::whole(recording),
        path.clone(),
        keep,
        || {},
    );
    assert_eq!(wait(download).await, Progress::Done(kept.clone()));
    assert!(!path.exists());

    let streams = probe(&kept);
    assert_eq!(streams[0].0, "h264", "{streams:?}");
    assert_eq!(streams[0].2, 60, "{streams:?}");
    assert!((streams[0].1 - 4.0).abs() < 0.2, "{streams:?}");
    assert!(streams.iter().any(|stream| stream.0 == "aac"), "{streams:?}");
}
