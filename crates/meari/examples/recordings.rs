//! Whether what cameras recorded on their cards can be found and played, and how fast it comes.
//! Takes about 4 minutes, all cameras at once. Changes nothing in them.
//!
//! ```sh
//! read -r CARACAL_USER && IFS= read -rs CARACAL_PASSWORD && export CARACAL_USER CARACAL_PASSWORD
//! cargo run -q -p nvr-meari --example recordings -- Garage Door
//! ```
//!
//! Also tells which messages the cloud has from them. `CARACAL_COUNTRY` and `CARACAL_PREFIX`
//! are `BR` and `55` if not set. Prints neither the account nor what identifies the cameras,
//! other than their names.

use std::collections::BTreeMap;
use std::env::{args, var};
use std::error::Error as AnyError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Datelike, Days, Local, NaiveDate, NaiveDateTime, TimeDelta};
use nvr_meari::{Account, Camera, Card, Clip, Error, Live, Login, Packet, Quality, Ways};
use tokio::task::JoinSet;
use tokio::time::timeout;

/// Longer than live sessions last.
const LONG: Duration = Duration::from_secs(150);
const SILENCE: Duration = Duration::from_secs(8);

struct Test {
    account: Arc<Account>,
    camera: Camera,
    start: Instant,
}

/// Of what came in one go.
#[derive(Default)]
struct Came {
    pictures: u32,
    keyframes: u32,
    sounds: u32,
    bytes: usize,
    /// By the clock of the camera, in milliseconds.
    first: Option<u32>,
    last: u32,
    /// Steps of over a second in that clock, or back.
    jumps: Vec<i32>,
}

impl Came {
    fn add(&mut self, packet: &Packet) {
        match packet {
            Packet::Video { keyframe, time, data, .. } => {
                if self.first.is_some() {
                    let step = time.wrapping_sub(self.last) as i32;
                    if !(0..=1000).contains(&step) {
                        self.jumps.push(step);
                    }
                }
                self.first.get_or_insert(*time);
                self.last = *time;
                self.pictures += 1;
                self.keyframes += u32::from(*keyframe);
                self.bytes += data.len();
            }
            Packet::Audio { data } => {
                self.sounds += 1;
                self.bytes += data.len();
            }
        }
    }

    fn seconds(&self) -> f64 {
        f64::from(self.last.wrapping_sub(self.first.unwrap_or(self.last))) / 1000.0
    }

    fn told(&self, took: Duration) -> String {
        let took = took.as_secs_f64();
        format!(
            "{:.1} s of recording in {took:.1} s ({:.1}x), {} pictures, {} keyframes, {} of \
             sound, {:.0} kbit/s, clock from {:?} to {}, jumps {:?}",
            self.seconds(),
            self.seconds() / took,
            self.pictures,
            self.keyframes,
            self.sounds,
            self.bytes as f64 * 8.0 / 1000.0 / took,
            self.first,
            self.last,
            &self.jumps[..self.jumps.len().min(8)],
        )
    }
}

impl Test {
    fn say(&self, what: &str) {
        println!("{:6.1} s  {}: {what}", self.start.elapsed().as_secs_f32(), self.camera.name);
    }

    async fn messages(&self) {
        let today = Local::now().date_naive();
        for day in [today, today - Days::new(1)] {
            match self.account.events(&self.camera, day).await {
                Ok(events) => {
                    let mut kinds = BTreeMap::new();
                    events.iter().for_each(|e| *kinds.entry(e.kind).or_insert(0) += 1);
                    self.say(&format!("{} messages of {day}, by kind: {kinds:?}", events.len()));
                    for event in events.iter().take(3) {
                        let id = event.id.len();
                        self.say(&format!(
                            "  kind {:?} at {:?}, read as {:?}, id of {id} characters",
                            event.kind, event.time, event.at
                        ));
                    }
                }
                Err(e) => self.say(&format!("messages of {day}: {e}")),
            }
        }
        match self.account.told_of_events(&self.camera, today).await {
            Ok(names) => self.say(&format!("  told of each: {}", names.join(" "))),
            Err(e) => self.say(&format!("  {e}")),
        }
    }

    /// The last clip long enough, or else the longest of the last day.
    async fn choose(&self, card: &mut Card) -> Result<Option<Clip>, Error> {
        let today = Local::now().date_naive();
        let mut month = today;
        let mut days = card.days(month.year(), month.month()).await?;
        self.say(&format!("days recorded this month: {days:?}"));
        if days.is_empty() {
            month = today - Days::new(u64::from(today.day()));
            days = card.days(month.year(), month.month()).await?;
            self.say(&format!("days recorded the month before: {days:?}"));
        }
        let Some(day) = days
            .last()
            .and_then(|d| NaiveDate::from_ymd_opt(month.year(), month.month(), u32::from(*d)))
        else {
            return Ok(None);
        };
        let clips = card.clips(day).await?;
        let lengths = clips.iter().map(|c| (c.to - c.from).num_seconds());
        let total: i64 = lengths.clone().sum();
        self.say(&format!(
            "{} clips on {day}, of {:?} to {:?} s, {total} s in all",
            clips.len(),
            lengths.clone().min(),
            lengths.max()
        ));
        for clip in clips.iter().take(2).chain(clips.iter().rev().take(2)) {
            self.say(&format!("  {} to {}", clip.from.time(), clip.to.time()));
        }
        // Not the one being recorded.
        let done = &clips[..clips.len().saturating_sub(1)];
        let long = done.iter().rev().find(|c| (c.to - c.from) >= TimeDelta::minutes(4));
        let longest = clips.iter().max_by_key(|c| c.to - c.from);
        Ok(long.or(longest).copied())
    }

    /// How it goes from there, for that long or until nothing comes.
    async fn play(&self, card: &mut Card, from: NaiveDateTime, most: Duration) -> (Came, bool) {
        let start = Instant::now();
        let mut came = Came::default();
        card.play(from);
        while start.elapsed() < most {
            match card.next(SILENCE).await {
                Ok(Some(packet)) => {
                    if came.pictures == 0
                        && let Packet::Video { codec, .. } = &packet
                    {
                        let route = card.route();
                        self.say(&format!("{codec:?} after {:.1?}, {route:?}", start.elapsed()));
                    }
                    came.add(&packet);
                }
                Ok(None) => {
                    self.say(&format!("nothing more came after {:.1?}", start.elapsed()));
                    return (came, true);
                }
                Err(e) => {
                    self.say(&format!("cut after {:.1?}: {e}", start.elapsed()));
                    return (came, false);
                }
            }
        }
        (came, true)
    }

    async fn all(&self) -> Result<(), Error> {
        self.messages().await;
        let mut card = Card::open(&self.account, &self.camera, Ways::All).await?;
        self.say("the session for the card is open");
        let Some(clip) = self.choose(&mut card).await? else {
            self.say("nothing recorded");
            return Ok(());
        };
        let length = clip.to - clip.from;
        self.say(&format!("playing that of {}, {} s long", clip.from, length.num_seconds()));

        let start = Instant::now();
        let (first, alive) = self.play(&mut card, clip.from, Duration::from_secs(10)).await;
        self.say(&format!("start: {}", first.told(start.elapsed())));
        if first.pictures == 0 || !alive {
            card.close().await;
            return Ok(());
        }
        // Whether the camera waits for who does not read.
        card.hold(Duration::from_secs(10)).await?;
        let (start, mut after) = (Instant::now(), Came::default());
        while start.elapsed() < Duration::from_secs(5) {
            match card.next(Duration::from_secs(5)).await? {
                Some(packet) => after.add(&packet),
                None => break,
            }
        }
        self.say(&format!("after 10 s without reading: {}", after.told(start.elapsed())));
        let gap = after.first.map(|t| t.wrapping_sub(first.last) as i32);
        self.say(&format!("  {gap:?} ms from the last one before, {} losses", card.lost()));

        let start = Instant::now();
        let (middle, _) = self.play(&mut card, clip.from + length / 2, SILENCE).await;
        self.say(&format!("from the middle: {}", middle.told(start.elapsed())));
        let ahead = middle.first.zip(first.first).map(|(m, f)| m.wrapping_sub(f) as i32);
        self.say(&format!(
            "  {ahead:?} ms from the start, of {} asked",
            length.num_milliseconds() / 2
        ));
        card.close().await;

        // With the live pictures at the same time, and for longer than those last.
        let mut live =
            Live::open(&self.account, &self.camera, Quality::Smallest, Ways::All).await?;
        live.next().await?;
        self.say("live too");
        let mut card = Card::open(&self.account, &self.camera, Ways::All).await?;
        let watching = async {
            let (start, mut count) = (Instant::now(), 0);
            while start.elapsed() < Duration::from_secs(30) {
                match timeout(SILENCE, live.next()).await {
                    Ok(Ok(_)) => count += 1,
                    Ok(Err(e)) => return format!("live: {count} packets, then {e}"),
                    Err(_) => return format!("live: {count} packets, then nothing"),
                }
            }
            live.close().await;
            format!("live: {count} packets in 30 s")
        };
        let playing = async {
            let start = Instant::now();
            let (came, _) = self.play(&mut card, clip.from, LONG).await;
            format!("whole: {}, {} losses", came.told(start.elapsed()), card.lost())
        };
        let (live, whole) = tokio::join!(watching, playing);
        self.say(&live);
        self.say(&whole);
        card.close().await;
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn AnyError>> {
    env_logger::init();
    let names: Vec<_> = args().skip(1).collect();
    let login = Login {
        email: var("CARACAL_USER").map_err(|_| "CARACAL_USER is needed: the email")?,
        password: var("CARACAL_PASSWORD").map_err(|_| "CARACAL_PASSWORD is needed")?,
        country: var("CARACAL_COUNTRY").unwrap_or_else(|_| "BR".into()),
        prefix: var("CARACAL_PREFIX").unwrap_or_else(|_| "55".into()),
    };
    let account = Arc::new(Account::open(&login).await?);
    let cameras = account.cameras().await?;
    let start = Instant::now();
    let mut all = JoinSet::new();
    for camera in cameras {
        if !names.is_empty() && !names.iter().any(|n| n.eq_ignore_ascii_case(&camera.name)) {
            continue;
        }
        let test = Test { account: account.clone(), camera, start };
        all.spawn(async move {
            if let Err(e) = test.all().await {
                test.say(&format!("ended: {e}"));
            }
        });
    }
    if all.is_empty() {
        return Err("no such camera in the account".into());
    }
    while let Some(done) = all.join_next().await {
        done?;
    }
    println!("done");
    Ok(())
}
