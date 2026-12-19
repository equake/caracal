use std::process::Command;

use nvr_device::VideoCodec;
use nvr_dvrip_sim::Clip;
use nvr_media::Mp4;

const CLIPS: [(VideoCodec, &[u8]); 3] = [
    (VideoCodec::H264, include_bytes!("data/red.h264")),
    (VideoCodec::H265, include_bytes!("data/red.h265")),
    (VideoCodec::Mjpeg, include_bytes!("data/red.mjpeg")),
];

/// Ten frames a second for two seconds, with a tone at 8000 samples a second.
fn write(path: &std::path::Path, codec: VideoCodec, data: &[u8], sound: bool) {
    let clip = Clip::parse(data, 10).unwrap();
    let mut mp4 = Mp4::create(path, codec, &clip.frames[0].1, sound.then_some(8000)).unwrap();
    let tone: Vec<i16> = (0..800)
        .map(|i| ((i as f32 / 8000.0 * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16)
        .collect();
    for n in 0..20 {
        let (key, frame) = &clip.frames[n % clip.frames.len()];
        mp4.video(frame, *key, n as i64 * 100_000).unwrap();
        mp4.sound(&tone, n as i64 * 100_000).unwrap();
    }
    mp4.finish().unwrap();
}

/// The index comes first, so that players start at once.
fn boxes(file: &[u8]) -> Vec<String> {
    let mut at = 0;
    let mut names = vec![];
    while at + 8 <= file.len() {
        let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        names.push(String::from_utf8_lossy(&file[at + 4..at + 8]).into_owned());
        if size < 8 {
            break;
        }
        at += size;
    }
    names
}

#[test]
fn keeps_the_video_as_sent() {
    let dir = tempfile::tempdir().unwrap();
    for (codec, data) in CLIPS {
        for sound in [false, true] {
            let path = dir.path().join(format!("{codec:?}-{sound}.mp4"));
            write(&path, codec, data, sound);
            let names = boxes(&std::fs::read(&path).unwrap());
            let (moov, mdat) =
                (names.iter().position(|n| n == "moov"), names.iter().position(|n| n == "mdat"));
            assert_eq!(names[0], "ftyp", "{codec:?}");
            assert!(moov.unwrap() < mdat.unwrap(), "{codec:?}: {names:?}");
            probe(&path, codec, sound);
        }
    }
}

/// With FFmpeg's own tools, where the machine has them.
fn probe(path: &std::path::Path, codec: VideoCodec, sound: bool) {
    let Ok(out) = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-show_entries"])
        .arg("stream=codec_name,width,height,nb_read_frames,duration")
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
    else {
        return;
    };
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = text.lines().collect();
    let name = match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::H265 => "hevc",
        VideoCodec::Mjpeg => "mjpeg",
    };
    assert!(lines[0].starts_with(&format!("{name},320,180,")), "{text}");
    assert!(lines[0].ends_with(",20"), "{text}");
    let seconds: f64 = lines[0].split(',').nth(3).unwrap().parse().unwrap();
    assert!((seconds - 2.0).abs() < 0.15, "{text}");
    assert_eq!(lines.len(), if sound { 2 } else { 1 }, "{text}");
    if sound {
        assert!(lines[1].starts_with("aac,"), "{text}");
    }
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .unwrap();
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Seconds of sound in the file, by FFmpeg's own tools where the machine has them.
fn sound_seconds(path: &std::path::Path) -> Option<f64> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "a", "-show_entries", "stream=duration"])
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Two seconds of pictures, with sound for the tenths `sound` gives as many times.
fn with_sound(path: &std::path::Path, sound: impl Fn(usize) -> usize) {
    let clip = Clip::parse(CLIPS[1].1, 10).unwrap();
    let tone = vec![1000i16; 800];
    let mut mp4 = Mp4::create(path, VideoCodec::H265, &clip.frames[0].1, Some(8000)).unwrap();
    for n in 0..20 {
        let (key, frame) = &clip.frames[n % clip.frames.len()];
        let at = n as i64 * 100_000;
        mp4.video(frame, *key, at).unwrap();
        for _ in 0..sound(n) {
            mp4.sound(&tone, at).unwrap();
        }
    }
    mp4.finish().unwrap();
}

#[test]
fn keeps_the_sound_with_the_pictures() {
    let dir = tempfile::tempdir().unwrap();
    // Missing for a second: silence in its place.
    let path = dir.path().join("missing.mp4");
    with_sound(&path, |n| usize::from(!(5..15).contains(&n)));
    if let Some(seconds) = sound_seconds(&path) {
        assert!((seconds - 2.0).abs() < 0.15, "{seconds}");
    }
    // Twice as much as heard: no more than half a second ahead.
    let path = dir.path().join("more.mp4");
    with_sound(&path, |_| 2);
    if let Some(seconds) = sound_seconds(&path) {
        assert!(seconds > 1.9 && seconds < 2.7, "{seconds}");
    }
}
