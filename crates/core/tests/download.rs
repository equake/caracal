use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use nvr_core::{Download, Problem, Progress};
use nvr_device::{
    ChannelId, Credentials, DateTime, Device, Driver, Endpoint, Recording, RecordingKind,
};
use nvr_driver_xmeye::XmeyeDriver;
use nvr_dvrip_sim::{Clip, Settings, Sim};

const H264: &[u8] = include_bytes!("../../media/tests/data/red.h264");
const H265: &[u8] = include_bytes!("../../media/tests/data/red.h265");

async fn start(settings: Settings, data: &[u8]) -> Arc<dyn Device> {
    let clip = Arc::new(Clip::parse(data, 10).unwrap());
    let sim = Sim {
        channels: 2,
        password_hash: "tlJwpbo6".into(),
        main: clip.clone(),
        sub: clip,
        motor: false,
        ptz: None,
        events: vec![],
        event_interval: Duration::from_secs(1),
        settings,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(sim.serve(listener));
    let endpoint = Endpoint {
        host: "127.0.0.1".into(),
        port: Some(port),
        credentials: Credentials { username: "admin".into(), password: "".into() },
    };
    XmeyeDriver.connect(&endpoint).await.unwrap()
}

/// Of 20 seconds.
fn recording() -> Recording {
    let at = |second| DateTime { year: 2025, month: 12, day: 31, hour: 10, minute: 0, second };
    Recording {
        id: "/idea0/2025-12-31/001/10.00.00-10.00.20[R][@1][0].h264".into(),
        from: at(0),
        to: at(20),
        kind: RecordingKind::Continuous,
        bytes: None,
    }
}

fn begin(device: Arc<dyn Device>, path: &Path, kept: &Path) -> Download {
    let rt = tokio::runtime::Handle::current();
    let kept = kept.to_owned();
    let keep =
        move |from: &Path| std::fs::rename(from, &kept).map(|()| kept).map_err(|e| e.to_string());
    Download::start(&rt, device, ChannelId(0), recording(), path.to_owned(), keep, || {})
}

async fn download(device: Arc<dyn Device>, path: &Path, kept: &Path) -> Progress {
    let download = begin(device, path, kept);
    for _ in 0..200 {
        match download.progress() {
            Progress::Running(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            done => return done,
        }
    }
    panic!("still running");
}

/// Codec, seconds and frames of each stream, with FFmpeg's own tools where the machine
/// has them.
fn probe(path: &Path) -> Option<Vec<(String, f64, u32)>> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-show_entries"])
        .arg("stream=codec_name,duration,nb_read_frames")
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .ok()?;
    let errors = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && errors.is_empty(), "{errors}");
    let text = String::from_utf8_lossy(&out.stdout);
    let streams = text.lines().map(|line| {
        let parts: Vec<&str> = line.split(',').collect();
        (parts[0].to_owned(), parts[1].parse().unwrap(), parts[2].parse().unwrap())
    });
    Some(streams.collect())
}

fn paths(dir: &tempfile::TempDir) -> (PathBuf, PathBuf) {
    (dir.path().join("part.mp4"), dir.path().join("kept.mp4"))
}

#[tokio::test(flavor = "multi_thread")]
async fn keeps_a_recording_as_mp4() {
    let device = start(Settings::default(), H265).await;
    let dir = tempfile::tempdir().unwrap();
    let (path, kept) = paths(&dir);
    assert_eq!(download(device, &path, &kept).await, Progress::Done(kept.clone()));
    assert!(!path.exists());
    if let Some(streams) = probe(&kept) {
        let (codec, seconds, frames) = &streams[0];
        assert_eq!((codec.as_str(), *frames), ("hevc", 200), "{streams:?}");
        assert!((seconds - 20.0).abs() < 0.2, "{streams:?}");
        let (codec, seconds, _) = &streams[1];
        assert!(codec == "aac" && (seconds - 20.0).abs() < 0.3, "{streams:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn goes_on_where_the_device_hung_up() {
    let settings = Settings::default();
    settings.cut_replays.lock().unwrap().extend([55, 30]);
    let played = settings.played.clone();
    let device = start(settings, H264).await;
    let dir = tempfile::tempdir().unwrap();
    let (path, kept) = paths(&dir);
    assert_eq!(download(device, &path, &kept).await, Progress::Done(kept.clone()));
    let starts = played.lock().unwrap().iter().filter(|a| a.ends_with("Start")).count();
    assert_eq!(starts, 3);
    if let Some(streams) = probe(&kept) {
        // Without what came again, and a little lost each time.
        let (codec, seconds, frames) = &streams[0];
        assert!(codec == "h264" && (180..=200).contains(frames), "{streams:?}");
        assert!((seconds - 20.0).abs() < 1.0, "{streams:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn removes_what_it_did_not_finish() {
    // Hangs up before the first picture, so there is nothing to go on from.
    let settings = Settings::default();
    settings.cut_replays.lock().unwrap().push(0);
    let device = start(settings, H264).await;
    let dir = tempfile::tempdir().unwrap();
    let (path, kept) = paths(&dir);
    assert_eq!(download(device, &path, &kept).await, Progress::Failed(Problem::NoRecording));
    assert!(!path.exists() && !kept.exists());

    // Stopped in the middle: in real time, it takes 20 seconds.
    let settings = Settings { real_time_only: true, ..Default::default() };
    let device = start(settings, H264).await;
    let download = begin(device, &path, &kept);
    let mut wrote = false;
    for _ in 0..100 {
        if matches!(download.progress(), Progress::Running(p) if p > 0.0) {
            wrote = path.exists();
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(download);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(wrote && !path.exists() && !kept.exists());
}
