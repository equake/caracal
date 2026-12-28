use std::sync::Mutex as Lock;
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::time::{sleep, sleep_until};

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
    /// Which session plays, as the others are ignored.
    playing: Arc<AtomicU32>,
    /// Another clock in each session.
    clocks: bool,
    mute: bool,
    /// How many pictures still come from where it was, after another place is asked for.
    leftovers: usize,
    /// Where it stops sending until asked again, once each.
    stops: Arc<Lock<Vec<i64>>>,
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
    left: usize,
    then: i64,
}

impl Fake {
    fn new(lasts: u64, speed: u32) -> Self {
        Self {
            lasts: Duration::from_secs(lasts),
            speed,
            playing: Arc::default(),
            clocks: false,
            mute: false,
            leftovers: 0,
            stops: Arc::default(),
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
            Ok(Session { camera, number, opened: now, at: None, due: now, left: 0, then: 0 })
        }
    }

    /// The keyframe times, and the times of all, as found in the pictures.
    async fn play(&self, from: i64, to: i64) -> (Vec<i64>, Vec<i64>, Option<dev::Error>) {
        let (out, mut packets) = mpsc::channel(WAITING);
        let camera = self.clone();
        let task = tokio::spawn(async move {
            if let Some(kept) = reel(|| camera.open(), None, (from, to), &out).await {
                close(kept.card).await;
            }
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
        let playing = self.camera.playing.load(Ordering::Relaxed);
        if playing != 0 && playing != self.number {
            return;
        }
        self.camera.playing.store(self.number, Ordering::Relaxed);
        self.then = from * 1000 / 4000 * 4000;
        self.left = if self.at.is_some() { self.camera.leftovers } else { 0 };
        if self.left == 0 {
            self.at = Some(self.then);
        }
        self.due = Instant::now() + Duration::from_millis(500);
    }

    async fn next(&mut self, most: Duration) -> Result<Option<Packet>, Error> {
        let over = self.opened.elapsed() > self.camera.lasts || self.camera.mute;
        let Some(at) = self.at.filter(|_| !over) else {
            sleep(most).await;
            return Ok(None);
        };
        let stops = {
            let mut stops = self.camera.stops.lock().unwrap();
            stops.first().is_some_and(|stop| at >= *stop).then(|| stops.remove(0)).is_some()
        };
        if stops {
            self.at = None;
            sleep(most).await;
            return Ok(None);
        }
        sleep_until(self.due).await;
        self.due += Duration::from_millis(STEP as u64) / self.camera.speed;
        self.at = Some(at + STEP);
        if self.left > 0 {
            self.left -= 1;
            if self.left == 0 {
                self.at = Some(self.then);
            }
        }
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
        let (playing, none) = (&self.camera.playing, 0);
        let _ = playing.compare_exchange(self.number, none, Ordering::Relaxed, Ordering::Relaxed);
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
    // It gives the session back, for another place.
    let kept = timeout(Duration::from_secs(1), task).await.unwrap().unwrap().unwrap();
    assert_eq!(camera.closed.load(Ordering::Relaxed), 0);
    assert!(kept.played && kept.clock.is_some());
}

/// Plays from second 1000, and after some seconds from there. How long the first picture took, and those
/// that came.
async fn jump(camera: &Fake, to: i64, after: u64) -> (Duration, Vec<i64>) {
    let (out, mut packets) = mpsc::channel(WAITING);
    let other = camera.clone();
    let task = tokio::spawn(async move { reel(|| other.open(), None, (1000, 9000), &out).await });
    for _ in 0..20 {
        packets.recv().await.unwrap().unwrap();
    }
    drop(packets);
    let kept = task.await.unwrap();
    assert!(kept.is_some());
    sleep(Duration::from_secs(after)).await;
    let start = Instant::now();
    let (out, mut packets) = mpsc::channel(WAITING);
    let other = camera.clone();
    let task = tokio::spawn(async move { reel(|| other.open(), kept, (to, to + 40), &out).await });
    let (mut took, mut all) = (None, vec![]);
    while let Some(packet) = packets.recv().await {
        let Ok(dev::MediaPacket::Video(v)) = packet else { panic!() };
        took.get_or_insert(start.elapsed());
        all.push(i64::from_le_bytes(v.data[..8].try_into().unwrap()));
    }
    if let Some(kept) = task.await.unwrap() {
        close(kept.card).await;
    }
    (took.unwrap(), all)
}

#[tokio::test(start_paused = true)]
async fn jumps_in_the_same_session() {
    for leftovers in [0, 15] {
        let camera = Fake { leftovers, ..Fake::new(118, 9) };
        for to in [5000, 200] {
            let (took, all) = jump(&camera, to, 0).await;
            assert!(took < Duration::from_secs(1), "{took:?}");
            assert_eq!(all, whole(to, to + 40));
        }
        assert_eq!(camera.sessions.load(Ordering::Relaxed), 2, "one for each time");
    }
    // Close by, what is left over looks right, and then it starts again from there.
    let camera = Fake { leftovers: 15, ..Fake::new(118, 9) };
    let (_, all) = jump(&camera, 992, 0).await;
    let right = all.iter().position(|at| *at == 992_000).unwrap();
    assert!(right <= 15);
    assert_eq!(all[right..], whole(992, 1032));
}

#[tokio::test(start_paused = true)]
async fn opens_another_if_the_session_is_gone() {
    let camera = Fake::new(118, 1);
    let (took, all) = jump(&camera, 5000, 120).await;
    assert!(took < Duration::from_secs(8), "{took:?}");
    assert_eq!(all, whole(5000, 5040));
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

#[tokio::test(start_paused = true)]
async fn one_after_the_other() {
    // Another one that plays would be ignored, so the first has to be told before.
    let camera = Fake::new(118, 9);
    let (_, all, error) = camera.play(0, 2000).await;
    assert!(error.is_none());
    assert_eq!(all, whole(0, 2000));
    let asked = camera.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), camera.sessions.load(Ordering::Relaxed) as usize, "none ignored");
    assert!(asked.len() >= 2 && asked.is_sorted());
}

#[tokio::test(start_paused = true)]
async fn tells_the_rate_from_the_second_keyframe_on() {
    let camera = Fake::new(50, 1);
    let (out, mut packets) = mpsc::channel(WAITING);
    let source = camera.clone();
    tokio::spawn(async move { reel(|| source.open(), None, (0, 200), &out).await.is_some() });
    let mut rates = vec![];
    while let Some(packet) = packets.recv().await {
        if let dev::MediaPacket::Video(v) = packet.unwrap() {
            assert!(v.keyframe || v.fps.is_none());
            rates.extend(v.keyframe.then_some(v.fps));
        }
    }
    // By other sessions too.
    assert!(camera.sessions.load(Ordering::Relaxed) > 1);
    assert_eq!((rates.len(), rates[0]), (50, None));
    assert!(rates[1..].iter().all(|r| *r == Some(10)), "{rates:?}");
}

#[tokio::test(start_paused = true)]
async fn asks_again_if_the_camera_goes_quiet() {
    let camera = Fake::new(118, 9);
    camera.stops.lock().unwrap().extend([90_300, 250_000]);
    let (_, all, error) = camera.play(0, 400).await;
    assert!(error.is_none());
    assert_eq!(all, whole(0, 400));
    assert_eq!(camera.sessions.load(Ordering::Relaxed), 1, "the same goes on");
    assert_eq!(*camera.asked.lock().unwrap(), [0, 85, 244]);
}
