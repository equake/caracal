use std::sync::Mutex as Lock;
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::time::sleep;

use super::*;

/// Of the clock in the pictures, at second 0.
const CLOCK: u32 = u32::MAX - 60_000;
const STEP: i64 = 100;

/// A camera with 100 000 seconds recorded, at 10 pictures a second and a keyframe every 4.
#[derive(Clone)]
struct Fake {
    lasts: Duration,
    /// Pictures come this many times faster than they were recorded.
    speed: u32,
    /// A session ends when another plays.
    one_at_a_time: bool,
    /// Another clock in each session.
    clocks: bool,
    mute: bool,
    sessions: Arc<AtomicU32>,
    closed: Arc<AtomicU32>,
    asked: Arc<Lock<Vec<i64>>>,
}

struct Session {
    camera: Fake,
    number: u32,
    opened: Instant,
    /// In milliseconds, once playing.
    at: Option<i64>,
    due: Instant,
}

impl Fake {
    fn new(lasts: u64, speed: u32) -> Self {
        Self {
            lasts: Duration::from_secs(lasts),
            speed,
            one_at_a_time: false,
            clocks: false,
            mute: false,
            sessions: Arc::default(),
            closed: Arc::default(),
            asked: Arc::default(),
        }
    }

    fn open(&self) -> impl Future<Output = Result<Session, Error>> + Send + 'static {
        let camera = self.clone();
        async move {
            sleep(Duration::from_secs(2)).await;
            let number = camera.sessions.fetch_add(1, Ordering::Relaxed) + 1;
            let now = Instant::now();
            Ok(Session { camera, number, opened: now, at: None, due: now })
        }
    }

    /// The keyframe times, and the times of all, as found in the pictures.
    async fn play(&self, from: i64, to: i64) -> (Vec<i64>, Vec<i64>, Option<dev::Error>) {
        let (out, mut packets) = mpsc::channel(WAITING);
        let camera = self.clone();
        let task = tokio::spawn(async move {
            reel(|| camera.open(), None, (from, to), &out).await;
        });
        let (mut keys, mut all, mut error) = (vec![], vec![], None);
        while let Some(packet) = packets.recv().await {
            match packet {
                Ok(dev::MediaPacket::Video(v)) => {
                    all.push(i64::from_le_bytes(v.data[..8].try_into().unwrap()));
                    keys.extend(v.at.map(dev::seconds));
                }
                Ok(dev::MediaPacket::Audio(_)) => assert!(!all.is_empty()),
                Err(e) => error = Some(e),
            }
        }
        task.await.unwrap();
        // All were told, once those left over are done.
        sleep(Duration::from_secs(60)).await;
        assert_eq!(self.closed.load(Ordering::Relaxed), self.sessions.load(Ordering::Relaxed));
        (keys, all, error)
    }
}

impl Source for Session {
    fn play(&mut self, from: i64) {
        self.camera.asked.lock().unwrap().push(from);
        self.at = Some(from * 1000 / 4000 * 4000);
        self.due = Instant::now() + Duration::from_millis(500);
    }

    async fn next(&mut self, most: Duration) -> Result<Option<Packet>, Error> {
        let later = self.camera.asked.lock().unwrap().len() as u32 > self.number;
        let over = self.opened.elapsed() > self.camera.lasts
            || self.camera.mute
            || later && self.camera.one_at_a_time;
        let Some(at) = self.at.filter(|_| !over) else {
            sleep(most).await;
            return Ok(None);
        };
        sleep_until(self.due).await;
        self.due += Duration::from_millis(STEP as u64) / self.camera.speed;
        self.at = Some(at + STEP);
        let clock = if self.camera.clocks { self.number * 1_000_000 } else { 0 };
        let mut data = at.to_le_bytes().to_vec();
        data.extend(self.number.to_le_bytes());
        Ok(Some(Packet::Video {
            codec: nvr_meari::Codec::H264,
            keyframe: at % 4000 == 0,
            time: CLOCK.wrapping_add(at as u32).wrapping_add(clock),
            data,
        }))
    }

    async fn hold(&mut self, most: Duration) -> Result<(), Error> {
        sleep(most).await;
        Ok(())
    }

    async fn close(self) {
        self.camera.closed.fetch_add(1, Ordering::Relaxed);
    }
}

fn whole(from: i64, to: i64) -> Vec<i64> {
    (from * 1000 / STEP..to * 1000 / STEP).map(|n| n * STEP).collect()
}

#[tokio::test(start_paused = true)]
async fn nothing_is_missing_between_sessions() {
    for speed in [1, 9] {
        let camera = Fake::new(118, speed);
        let to = 400 * i64::from(speed);
        let (keys, all, error) = camera.play(0, to).await;
        assert!(error.is_none());
        assert_eq!(all, whole(0, to), "{speed}");
        assert_eq!(keys, (0..to).step_by(4).collect::<Vec<_>>());
        let sessions = camera.sessions.load(Ordering::Relaxed);
        assert!((4..=6).contains(&sessions), "{sessions}");
    }
}

#[tokio::test(start_paused = true)]
async fn goes_on_after_cuts() {
    // Before the next session is due.
    let camera = Fake::new(50, 1);
    let (_, all, error) = camera.play(0, 200).await;
    assert!(error.is_none());
    assert_eq!(all, whole(0, 200));
    // Or because of it.
    let camera = Fake { one_at_a_time: true, ..Fake::new(118, 1) };
    let (_, all, error) = camera.play(0, 300).await;
    assert!(error.is_none());
    assert_eq!(all, whole(0, 300));
}

#[tokio::test(start_paused = true)]
async fn goes_by_what_was_asked_if_the_clock_changes() {
    let camera = Fake { clocks: true, ..Fake::new(50, 1) };
    let (keys, _, error) = camera.play(100, 200).await;
    assert!(error.is_none());
    assert!(keys.is_sorted() && keys[0] == 100);
    assert!((190..200).contains(keys.last().unwrap()), "{keys:?}");
}

#[tokio::test(start_paused = true)]
async fn gives_up_if_nothing_comes() {
    let camera = Fake { mute: true, ..Fake::new(118, 1) };
    let (_, all, error) = camera.play(0, 100).await;
    assert!(all.is_empty() && matches!(error, Some(dev::Error::Timeout(_))));
    assert_eq!(camera.sessions.load(Ordering::Relaxed), 3);
}

#[tokio::test(start_paused = true)]
async fn waits_for_who_does_not_read() {
    let camera = Fake::new(118, 9);
    let (out, mut packets) = mpsc::channel(WAITING);
    let other = camera.clone();
    let task = tokio::spawn(async move { reel(|| other.open(), None, (0, 300), &out).await });
    let mut all = vec![];
    while let Some(packet) = packets.recv().await {
        let Ok(dev::MediaPacket::Video(v)) = packet else { panic!() };
        all.push(i64::from_le_bytes(v.data[..8].try_into().unwrap()));
        if all.len() == 500 {
            // For longer than a session lasts.
            sleep(Duration::from_secs(600)).await;
        }
    }
    task.await.unwrap();
    assert_eq!(all, whole(0, 300));
}

#[tokio::test(start_paused = true)]
async fn the_camera_is_told_when_nobody_watches() {
    let camera = Fake::new(118, 1);
    let (out, mut packets) = mpsc::channel(WAITING);
    let other = camera.clone();
    let task = tokio::spawn(async move { reel(|| other.open(), None, (0, 300), &out).await });
    packets.recv().await.unwrap().unwrap();
    drop(packets);
    timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
    assert_eq!(camera.closed.load(Ordering::Relaxed), 1);
}

#[test]
fn tells_the_recordings() {
    let day = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    let clip = Clip {
        from: day.and_hms_opt(23, 0, 0).unwrap(),
        to: day.succ_opt().unwrap().and_hms_opt(0, 0, 5).unwrap(),
    };
    let told = recording(&clip);
    assert_eq!(told.id, "20261231230000");
    assert_eq!((told.from.hour, told.to.year, told.to.second), (23, 2027, 5));
    assert_eq!(naive(dev::seconds(told.to)), clip.to);
}
