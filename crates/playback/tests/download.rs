use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use nvr_core::Problem;
use nvr_device::{
    ChannelId, Credentials, DateTime, Device, Driver, Endpoint, Recording, RecordingKind,
};
use nvr_driver_xmeye::XmeyeDriver;
use nvr_dvrip_sim::{Clip as Video, Settings, Sim};
use nvr_playback::{Clip, Download, Progress};

const H264: &[u8] = include_bytes!("../../media/tests/data/red.h264");
const H265: &[u8] = include_bytes!("../../media/tests/data/red.h265");

async fn start(settings: Settings, data: &[u8]) -> Arc<dyn Device> {
    let clip = Arc::new(Video::parse(data, 10).unwrap());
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
        cloud: None,
        cloud_via: None,
        account: None,
    };
    XmeyeDriver.connect(&endpoint).await.unwrap()
}

/// Of 20 seconds.
fn recording() -> Recording {
    recording_of(20)
}

fn recording_of(seconds: u32) -> Recording {
    let at = |s: u32| DateTime {
        year: 2025,
        month: 12,
        day: 31,
        hour: 10,
        minute: (s / 60) as u8,
        second: (s % 60) as u8,
    };
    let to = at(seconds);
    Recording {
        id: format!(
            "/idea0/2025-12-31/001/10.00.00-10.{:02}.{:02}[R][@1][0].h264",
            to.minute, to.second
        ),
        from: at(0),
        to,
        kind: RecordingKind::Continuous,
        bytes: None,
    }
}

fn begin(device: Arc<dyn Device>, path: &Path, kept: &Path) -> Download {
    begin_of(device, recording(), path, kept)
}

fn begin_of(device: Arc<dyn Device>, recording: Recording, path: &Path, kept: &Path) -> Download {
    begin_clip(device, Clip::whole(recording), path, kept)
}

fn begin_clip(device: Arc<dyn Device>, clip: Clip, path: &Path, kept: &Path) -> Download {
    let rt = tokio::runtime::Handle::current();
    let kept = kept.to_owned();
    let keep =
        move |from: &Path| std::fs::rename(from, &kept).map(|()| kept).map_err(|e| e.to_string());
    Download::start(&rt, device, ChannelId(0), clip, path.to_owned(), keep, || {})
}

async fn download(device: Arc<dyn Device>, path: &Path, kept: &Path) -> Progress {
    wait(begin(device, path, kept)).await
}

async fn wait(download: Download) -> Progress {
    for _ in 0..600 {
        match download.progress() {
            Progress::Running(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            done => return done,
        }
    }
    panic!("still running");
}

/// Codec, seconds and frames of each stream, with FFmpeg's own tools where the machine
/// has them.
fn probe(path: &Path) -> Streams {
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

#[tokio::test(flavor = "multi_thread")]
async fn tells_at_once_if_it_cannot_write() {
    let settings = Settings::default();
    let played = settings.played.clone();
    let device = start(settings, H265).await;
    let dir = tempfile::tempdir().unwrap();
    let nowhere = dir.path().join("missing/part.mp4");
    let done = download(device, &nowhere, &dir.path().join("kept.mp4")).await;
    assert!(matches!(done, Progress::Failed(Problem::Other(_))), "{done:?}");
    assert_eq!(starts(&played), 1, "asking the device again does not help");
}

/// Four minutes, in parts.
async fn download_long(settings: Settings) -> (tempfile::TempDir, PathBuf, Progress) {
    let device = start(settings, H265).await;
    let dir = tempfile::tempdir().unwrap();
    let (path, kept) = paths(&dir);
    let done = wait(begin_of(device, recording_of(240), &path, &kept)).await;
    // Nothing is left beside it.
    let names: Vec<_> =
        std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(names, ["kept.mp4"]);
    (dir, kept, done)
}

fn starts(played: &std::sync::Mutex<Vec<String>>) -> usize {
    played.lock().unwrap().iter().filter(|a| a.ends_with("Start")).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn takes_long_recordings_in_parts_at_once() {
    let settings = Settings::default();
    let played = settings.played.clone();
    let (_dir, kept, done) = download_long(settings).await;
    assert_eq!(done, Progress::Done(kept.clone()));
    assert_eq!(starts(&played), 4);
    if let Some(streams) = probe(&kept) {
        let (codec, seconds, frames) = &streams[0];
        assert_eq!((codec.as_str(), *frames), ("hevc", 2400), "{streams:?}");
        assert!((seconds - 240.0).abs() < 0.2, "{streams:?}");
        let (codec, seconds, _) = &streams[1];
        assert!(codec == "aac" && (seconds - 240.0).abs() < 0.3, "{streams:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn takes_fewer_parts_where_the_device_plays_fewer() {
    let settings = Settings { max_replays: Some(2), ..Default::default() };
    let (_dir, kept, done) = download_long(settings).await;
    assert_eq!(done, Progress::Done(kept.clone()));
    if let Some(streams) = probe(&kept) {
        let (_, seconds, frames) = &streams[0];
        assert_eq!(*frames, 2400, "{streams:?}");
        assert!((seconds - 240.0).abs() < 0.2, "{streams:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn goes_on_where_the_device_hung_up_on_a_part() {
    let settings = Settings::default();
    // The first part, and then another.
    settings.cut_replays.lock().unwrap().extend([300, 0, 0, 450]);
    let played = settings.played.clone();
    let (_dir, kept, done) = download_long(settings).await;
    assert_eq!(done, Progress::Done(kept.clone()));
    assert!(starts(&played) >= 5, "{played:?}");
    if let Some(streams) = probe(&kept) {
        let (_, seconds, frames) = &streams[0];
        assert!((2340..=2400).contains(frames), "{streams:?}");
        assert!((seconds - 240.0).abs() < 1.0, "{streams:?}");
    }
}

/// The codec, seconds and frames of each, if there is `ffprobe`.
type Streams = Option<Vec<(String, f64, u32)>>;

/// On the simulator, files of 15 minutes, without those from 12:00 to 13:00.
async fn cut(from: (u8, u8, u8), to: (u8, u8, u8)) -> (Progress, Streams) {
    let device = start(Settings::default(), H265).await;
    let at =
        |(hour, minute, second)| DateTime { year: 2025, month: 12, day: 31, hour, minute, second };
    let files = device
        .recordings()
        .unwrap()
        .find(ChannelId(0), at((11, 0, 0)), at((14, 0, 0)))
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (path, kept) = paths(&dir);
    let clip = Clip::cut(&files, at(from), at(to)).unwrap();
    let done = wait(begin_clip(device, clip, &path, &kept)).await;
    let streams = kept.exists().then(|| probe(&kept)).flatten();
    (if matches!(done, Progress::Done(_)) { Progress::Running(1.0) } else { done }, streams)
}

fn check_cut((done, streams): (Progress, Streams), expected: f64) {
    assert_eq!(done, Progress::Running(1.0), "kept");
    let Some(streams) = streams else { return };
    let (_, seconds, frames) = &streams[0];
    assert!((seconds - expected).abs() < 1.1, "{streams:?}");
    assert!((f64::from(*frames) / 10.0 - expected).abs() < 1.1, "{streams:?}");
    assert!((streams[1].1 - expected).abs() < 1.3, "{streams:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cuts_a_clip_of_a_recording() {
    check_cut(cut((11, 3, 10), (11, 3, 40)).await, 30.0);
    // In parts.
    check_cut(cut((11, 3, 10), (11, 6, 10)).await, 180.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn cuts_a_clip_across_recordings() {
    check_cut(cut((11, 14, 40), (11, 15, 20)).await, 40.0);
    // Without the hour with nothing recorded.
    check_cut(cut((11, 59, 50), (13, 0, 15)).await, 25.0);
}

#[test]
fn clips_have_nothing_twice() {
    let at = |s: u8| DateTime { year: 2025, month: 12, day: 31, hour: 10, minute: 0, second: s };
    let file = |from, to| Recording { from: at(from), to: at(to), ..recording() };
    let files = [file(0, 20), file(10, 30), file(12, 15), file(40, 50)];
    assert_eq!(Clip::cut(&files, at(5), at(45)).unwrap().times(), (at(5), at(45)));
    assert_eq!(Clip::cut(&files, at(32), at(59)).unwrap().times(), (at(40), at(50)));
    assert_eq!(Clip::cut(&files, at(31), at(39)), None);
    assert_eq!(Clip::cut(&files, at(9), at(9)), None);
}

/// What a real device recorded today, or `CARACAL_DAYS_AGO`.
async fn real_day() -> (Arc<dyn Device>, ChannelId, Vec<Recording>) {
    use chrono::Datelike;
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let endpoint = Endpoint {
        host: var("CARACAL_CHANGE_HOST"),
        port: None,
        credentials: Credentials {
            username: var("CARACAL_USER"),
            password: var("CARACAL_PASSWORD"),
        },
        // To reach it through the cloud, with or without the address.
        cloud: std::env::var("CARACAL_SERIAL").ok(),
        cloud_via: None,
        account: None,
    };
    let device = XmeyeDriver.connect(&endpoint).await.unwrap();
    let channel = ChannelId(var("CARACAL_CHANNEL").parse().unwrap_or(0));
    let ago = var("CARACAL_DAYS_AGO").parse().unwrap_or(0);
    let now = chrono::Local::now() - chrono::Duration::days(ago);
    let at = |hour: u32| DateTime {
        year: now.year() as u16,
        month: now.month() as u8,
        day: now.day() as u8,
        hour: hour as u8,
        minute: 0,
        second: 0,
    };
    let end = DateTime { minute: 59, second: 59, ..at(23) };
    let found = device.recordings().unwrap().find(channel, at(0), end).await.unwrap();
    (device, channel, found)
}

/// On a real device, only reads: keeps the longest recording of today on channel
/// `CARACAL_CHANNEL` (0 if not set), finished, in the temporary folder, and tells how
/// long it took.
///
/// `CARACAL_CHANGE_HOST=... CARACAL_USER=... CARACAL_PASSWORD=... cargo test -p nvr-core --test download -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a real device"]
async fn keeps_a_recording_of_a_real_device() {
    let (device, channel, found) = real_day().await;
    let length = |r: &Recording| {
        let s =
            |t: DateTime| i64::from(t.hour) * 3600 + i64::from(t.minute) * 60 + i64::from(t.second);
        s(r.to) - s(r.from)
    };
    let file = found.iter().max_by_key(|r| length(r)).expect("no recordings today").clone();
    println!("{:?}-{:?}, {:?} bytes", file.from, file.to, file.bytes);
    let dir = tempfile::tempdir().unwrap();
    let (path, kept) = paths(&dir);
    let rt = tokio::runtime::Handle::current();
    let keep = {
        let kept = kept.clone();
        move |from: &Path| std::fs::rename(from, &kept).map(|()| kept).map_err(|e| e.to_string())
    };
    let started = std::time::Instant::now();
    let download =
        Download::start(&rt, device, channel, Clip::whole(file.clone()), path, keep, || {});
    let done = loop {
        match download.progress() {
            Progress::Running(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            done => break done,
        }
    };
    let took = started.elapsed();
    let size = std::fs::metadata(&kept).map_or(0, |m| m.len());
    println!(
        "{done:?} in {took:?}: {} MB, {:.0} KB/s, {:.1}x real time",
        size >> 20,
        size as f64 / 1024.0 / took.as_secs_f64(),
        length(&file) as f64 / took.as_secs_f64()
    );
    // Without counting the frames, which takes long on a long recording.
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_name,duration,nb_frames"])
        .args(["-of", "csv=p=0"])
        .arg(&kept)
        .output();
    println!("{}", out.map_or(String::new(), |o| String::from_utf8_lossy(&o.stdout).into_owned()));
}

/// On a real device, only reads: keeps 40 seconds around where two recordings meet.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a real device"]
async fn cuts_a_clip_of_a_real_device() {
    let (device, channel, found) = real_day().await;
    let near = |by: i64, t: DateTime| nvr_device::time_at(nvr_device::seconds(t) + by);
    let length = |r: &Recording| nvr_device::seconds(r.to) - nvr_device::seconds(r.from);
    let pair = found.windows(2).find(|w| w.iter().all(|r| length(r) > 30));
    let meet = pair.expect("no two recordings in a row").last().unwrap().from;
    let clip = Clip::cut(&found, near(-20, meet), near(20, meet)).unwrap();
    println!("{:?}", clip.times());
    let dir = tempfile::tempdir().unwrap();
    let (path, kept) = paths(&dir);
    let started = std::time::Instant::now();
    let rt = tokio::runtime::Handle::current();
    let to = kept.clone();
    let keep =
        move |from: &Path| std::fs::rename(from, &to).map(|()| to).map_err(|e| e.to_string());
    let done = wait(Download::start(&rt, device, channel, clip, path, keep, || {})).await;
    println!("{done:?} in {:?}", started.elapsed());
    println!("{:?}", probe(&kept));
}
