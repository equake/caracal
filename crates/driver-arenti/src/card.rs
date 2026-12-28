//! What the cameras recorded on their cards, by the account.
//!
//! A session brings recordings for two minutes at most, as a live one does, and a camera plays
//! one recording at a time. What is played for longer comes from several, each opened once the
//! one before is closed, with nothing missing: all tell the same time of each picture. That
//! takes about 2 s, which are only seen if the camera does not send faster than it recorded.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, NaiveDateTime};
use nvr_device as dev;
use nvr_meari::{Account, Camera, Card, Clip, Error, Packet, Ways};
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};

use crate::cloud::{convert, media};

const OPENING: Duration = Duration::from_secs(40);
const CLOSING: Duration = Duration::from_secs(3);
/// At the first keyframe after this, the session is left for another. It ends at about 118 s.
const RENEW: Duration = Duration::from_secs(108);
/// Older than this, another session is better for whoever plays next.
const OLD: Duration = Duration::from_secs(90);
/// Seconds before what was shown last where to go on after a cut: there has to be a keyframe.
const BACK: i64 = 5;
/// For the first picture of a new session.
const SILENCE: Duration = Duration::from_secs(8);
/// The camera sends all the time while there is something to play, with gaps of up to 3 s. It
/// may stop for good when another session searches, and goes on if asked again.
const QUIET: Duration = Duration::from_secs(4);
/// This close to the end, in milliseconds, it may be over already.
const NEAR: i64 = 5_000;
/// More than this between two pictures, in milliseconds, is not the same recording any more.
const JUMP: i32 = 5_000;
/// Between the time asked for and that of the first picture.
const FAR: i64 = 30_000;
/// For another to be done, as a camera plays one at a time.
const TURN: Duration = Duration::from_secs(5);
/// A session is kept after a search, as another or playing usually comes next.
const IDLE: Duration = Duration::from_secs(20);
/// By the clock, how far from what was asked for the first picture of a session that was
/// playing something else may be, in milliseconds. Others are left over, but not for long.
const NEARBY: i64 = 10_000;
const LEFT_OVER: Duration = Duration::from_secs(3);
/// A session that was playing answers sooner than this, if at all.
const STILL_THERE: Duration = Duration::from_secs(3);
const WAITING: usize = 64;

/// What [`reel`] needs of a [`Card`].
trait Source: Send + 'static {
    /// From this second on, by the clock of the camera.
    fn play(&mut self, from: i64);
    /// `None` if nothing came for that long. May be dropped halfway and called again.
    fn next(
        &mut self,
        most: Duration,
    ) -> impl Future<Output = Result<Option<Packet>, Error>> + Send;
    /// Lets the camera wait.
    fn hold(&mut self, most: Duration) -> impl Future<Output = Result<(), Error>> + Send;
    fn close(self) -> impl Future<Output = ()> + Send;
}

impl Source for Card {
    fn play(&mut self, from: i64) {
        Card::play(self, naive(from));
    }

    fn next(
        &mut self,
        most: Duration,
    ) -> impl Future<Output = Result<Option<Packet>, Error>> + Send {
        Card::next(self, most)
    }

    fn hold(&mut self, most: Duration) -> impl Future<Output = Result<(), Error>> + Send {
        Card::hold(self, most)
    }

    fn close(self) -> impl Future<Output = ()> + Send {
        Card::close(self)
    }
}

pub fn naive(seconds: i64) -> NaiveDateTime {
    DateTime::from_timestamp(seconds, 0).unwrap_or_default().naive_utc()
}

pub fn time(at: NaiveDateTime) -> dev::DateTime {
    dev::time_at(at.and_utc().timestamp())
}

/// The card of a camera.
pub struct Reader {
    account: Arc<Account>,
    camera: Camera,
    spare: Arc<Mutex<Option<Spare>>>,
    playing: Arc<Semaphore>,
}

/// The time in a picture, and which millisecond of the camera that is.
type Clock = Option<(u32, i64)>;

/// A session that may play something else, which takes less than another session.
struct Kept<S> {
    card: S,
    opened: Instant,
    /// Whether it was playing. The camera goes on from there as soon as it is read.
    played: bool,
    clock: Clock,
}

/// A session with nothing to do. Ends by itself after a while, or once dropped.
struct Spare {
    ways: Ways,
    opened: Instant,
    played: bool,
    clock: Clock,
    wanted: oneshot::Sender<()>,
    card: JoinHandle<Option<Card>>,
}

impl Spare {
    fn keep(kept: Kept<Card>, ways: Ways) -> Self {
        let Kept { mut card, opened, played, clock } = kept;
        let (wanted, mut taken) = oneshot::channel();
        let end = Instant::now() + IDLE;
        let card = tokio::spawn(async move {
            let left = loop {
                tokio::select! {
                    taken = &mut taken => break taken.is_err(),
                    held = card.hold(Duration::from_secs(1)) => if held.is_err() || Instant::now() > end {
                        break true;
                    }
                }
            };
            if left {
                close(card).await;
                return None;
            }
            Some(card)
        });
        Self { ways, opened, played, clock, wanted, card }
    }
}

async fn close(card: impl Source) {
    let _ = timeout(CLOSING, card.close()).await;
}

async fn open(account: Arc<Account>, camera: Camera, ways: Ways) -> Result<Card, Error> {
    timeout(OPENING, Card::open(&account, &camera, ways))
        .await
        .map_err(|_| Error::Timeout("connecting to the camera"))?
}

/// What is searched for.
#[derive(Clone, Copy)]
enum Search {
    Days(i32, u32),
    Clips(NaiveDate),
}

enum Found {
    Days(Vec<u8>),
    Clips(Vec<Clip>),
}

async fn search(card: &mut Card, what: Search) -> Result<Found, Error> {
    Ok(match what {
        Search::Days(year, month) => Found::Days(card.days(year, month).await?),
        Search::Clips(day) => Found::Clips(card.clips(day).await?),
    })
}

impl Reader {
    pub fn new(account: Arc<Account>, camera: Camera) -> Self {
        Self { account, camera, spare: Arc::default(), playing: Arc::new(Semaphore::new(1)) }
    }

    async fn take(spare: &mut Option<Spare>, ways: Ways) -> Option<Kept<Card>> {
        let spare = spare.take()?;
        if spare.ways != ways || spare.opened.elapsed() > OLD {
            return None;
        }
        spare.wanted.send(()).ok()?;
        let Spare { opened, played, clock, .. } = spare;
        Some(Kept { card: spare.card.await.ok()??, opened, played, clock })
    }

    async fn search(&self, what: Search, ways: Ways) -> dev::Result<Found> {
        // One at a time.
        let mut spare = self.spare.lock().await;
        // The answer would come after what is left to play.
        let idle = spare.as_ref().is_some_and(|s| !s.played);
        let mut known = if idle { Self::take(&mut spare, ways).await } else { None };
        let mut again = true;
        loop {
            let (mut card, opened) = match known.take() {
                Some(known) => (known.card, known.opened),
                None => {
                    let card = open(self.account.clone(), self.camera.clone(), ways).await;
                    (card.map_err(convert)?, Instant::now())
                }
            };
            match search(&mut card, what).await {
                Ok(found) => {
                    *spare =
                        Some(Spare::keep(Kept { card, opened, played: false, clock: None }, ways));
                    return Ok(found);
                }
                Err(e) => {
                    tokio::spawn(close(card));
                    if !again || !matches!(e, Error::Timeout(_) | Error::Io(_)) {
                        return Err(convert(e));
                    }
                    log::debug!("no answer about the recordings: {e}");
                    again = false;
                }
            }
        }
    }

    pub async fn days(&self, year: u16, month: u8, ways: Ways) -> dev::Result<Vec<u8>> {
        match self.search(Search::Days(year.into(), month.into()), ways).await? {
            Found::Days(days) => Ok(days),
            Found::Clips(_) => Ok(vec![]),
        }
    }

    pub async fn find(
        &self,
        from: dev::DateTime,
        to: dev::DateTime,
        ways: Ways,
    ) -> dev::Result<Vec<dev::Recording>> {
        let (from, to) = (naive(dev::seconds(from)), naive(dev::seconds(to)));
        let mut found = vec![];
        for day in from.date().iter_days().take_while(|d| d.and_time(Default::default()) < to) {
            if let Found::Clips(clips) = self.search(Search::Clips(day), ways).await? {
                found.extend(clips.into_iter().filter(|c| c.from < to && c.to > from));
            }
        }
        found.sort_by_key(|c| c.from);
        Ok(found.iter().map(recording).collect())
    }

    pub async fn play(
        &self,
        recording: &dev::Recording,
        from: dev::DateTime,
        ways: Ways,
    ) -> dev::Result<Box<dyn dev::MediaStream>> {
        let turn = timeout(TURN, self.playing.clone().acquire_owned()).await;
        let turn =
            turn.map_err(|_| dev::Error::Busy)?.map_err(|e| dev::Error::Protocol(e.to_string()))?;
        let spare = self.spare.clone();
        let first = Self::take(&mut *spare.lock().await, ways).await;
        let (account, camera) = (self.account.clone(), self.camera.clone());
        let open = move || open(account.clone(), camera.clone(), ways);
        let (out, packets) = mpsc::channel(WAITING);
        let span = (dev::seconds(from.max(recording.from)), dev::seconds(recording.to));
        tokio::spawn(async move {
            if let Some(kept) = reel(open, first, span, &out).await {
                match spare.try_lock() {
                    Ok(mut spare) => *spare = Some(Spare::keep(kept, ways)),
                    Err(_) => close(kept.card).await,
                }
            }
            // Only now, for who jumps in a recording to go on with the same session.
            drop(turn);
        });
        Ok(Box::new(Stream(packets)))
    }
}

fn recording(clip: &Clip) -> dev::Recording {
    dev::Recording {
        id: clip.from.format("%Y%m%d%H%M%S").to_string(),
        from: time(clip.from),
        to: time(clip.to),
        // It does not tell.
        kind: dev::RecordingKind::Other,
        bytes: None,
    }
}

struct Stream(mpsc::Receiver<dev::Result<dev::MediaPacket>>);

#[async_trait]
impl dev::MediaStream for Stream {
    async fn next(&mut self) -> dev::Result<Option<dev::MediaPacket>> {
        self.0.recv().await.transpose()
    }

    fn by_cloud(&self) -> bool {
        true
    }
}

/// A session being played on its own, so that it goes on whatever happens to the others. It
/// waits while nobody reads, and ends once dropped.
struct Playing<S> {
    packets: mpsc::Receiver<Packet>,
    /// Gives the session back if it still serves or went quiet, or why it ended.
    task: Option<JoinHandle<Result<Option<S>, Error>>>,
    /// The second it was asked to start from.
    from: i64,
    opened: Instant,
}

impl<S: Source> Playing<S> {
    /// The first packet has to come sooner than `patience`.
    fn start(mut card: S, opened: Instant, from: i64, patience: Duration) -> Self {
        let (to, packets) = mpsc::channel(WAITING);
        let task = tokio::spawn(async move {
            card.play(from);
            let why = pump(&mut card, &to, patience).await;
            let Some(why) = why else { return Ok(Some(card)) };
            close(card).await;
            Err(why)
        });
        Self { packets, task: Some(task), from, opened }
    }

    /// The session, if it still serves.
    async fn stop(mut self) -> Option<S> {
        self.packets.close();
        self.task.take()?.await.ok()?.ok()?
    }

    /// Until the camera was told.
    async fn end(self) {
        if let Some(card) = self.stop().await {
            close(card).await;
        }
    }
}

/// Why it ended, if by itself. `None` too if nothing more came.
async fn pump(
    card: &mut impl Source,
    to: &mpsc::Sender<Packet>,
    mut patience: Duration,
) -> Option<Error> {
    loop {
        let room = loop {
            tokio::select! {
                biased;
                room = to.reserve() => match room {
                    Ok(room) => break room,
                    Err(_) => return None,
                },
                held = card.hold(Duration::from_millis(50)) => if let Err(e) = held {
                    return Some(e);
                },
            }
        };
        let packet = tokio::select! {
            packet = card.next(patience) => packet,
            () = to.closed() => return None,
        };
        patience = QUIET;
        match packet {
            Ok(Some(packet)) => room.send(packet),
            Ok(None) => return None,
            Err(e) => return Some(e),
        }
    }
}

/// What was given so far, by the clock of the camera.
struct Position {
    known: Clock,
    last: Option<u32>,
    /// What comes was already given, up to the last.
    repeats: bool,
    end: i64,
    /// When the last keyframe was, and how many pictures were given from it on.
    keyframe: Option<(u32, u32)>,
}

enum Step {
    Give(dev::MediaPacket),
    Skip,
    End,
    /// Something else came: to go on from there.
    Lost(i64),
}

impl Position {
    fn at(&self, time: u32) -> Option<i64> {
        self.known.map(|(known, at)| at + i64::from(time.wrapping_sub(known) as i32))
    }

    fn last_at(&self) -> Option<i64> {
        self.at(self.last?)
    }

    /// The first picture of a session that was to start from this second.
    fn meet(&mut self, time: u32, from: i64) {
        let from = from * 1000;
        // If its clock is another by now, what was asked for is all there is.
        if self.at(time).is_none_or(|at| (at - from).abs() > FAR) {
            let last = self.last_at().map(|last| time.wrapping_add((last - from) as u32));
            (self.known, self.last) = (Some((time, from)), last);
        }
        self.repeats = self.last.is_some();
    }

    /// Pictures a second since the last keyframe, which the camera does not tell.
    fn rate(&self, now: u32) -> Option<u8> {
        let (from, count) = self.keyframe?;
        let took = now.wrapping_sub(from);
        let rate = (count * 1000 + took / 2).checked_div(took)?;
        u8::try_from(rate).ok().filter(|r| (1..=60).contains(r))
    }

    fn step(&mut self, packet: Packet) -> Step {
        let Packet::Video { keyframe, time, .. } = &packet else {
            return if self.repeats || self.last.is_none() {
                Step::Skip
            } else {
                Step::Give(media(packet, None))
            };
        };
        let (keyframe, time) = (*keyframe, *time);
        let Some(at) = self.at(time) else { return Step::Skip };
        if let Some(last) = self.last {
            let step = time.wrapping_sub(last) as i32;
            if self.repeats && step <= 0 {
                return Step::Skip;
            }
            if !(0..=JUMP).contains(&step) {
                let last = self.at(last).unwrap_or(at);
                return if self.end - last < NEAR {
                    Step::End
                } else {
                    Step::Lost(last / 1000 + 1)
                };
            }
        }
        if at >= self.end {
            return Step::End;
        }
        (self.last, self.repeats) = (Some(time), false);
        let told = keyframe.then(|| dev::time_at(at.div_euclid(1000)));
        let mut packet = media(packet, told);
        if keyframe {
            if let dev::MediaPacket::Video(video) = &mut packet {
                video.fps = self.rate(time);
            }
            self.keyframe = Some((time, 0));
        }
        if let Some((_, count)) = &mut self.keyframe {
            *count += 1;
        }
        Step::Give(packet)
    }
}

/// The session, for whoever plays next, if it still serves.
async fn leave<S: Source>(playing: Playing<S>, clock: Clock) -> Option<Kept<S>> {
    let opened = playing.opened;
    if opened.elapsed() > OLD {
        playing.end().await;
        return None;
    }
    Some(Kept { card: playing.stop().await?, opened, played: true, clock })
}

/// Plays from a second to another into `out`, by as many sessions as it takes. Gives back the
/// last one, if it still serves.
async fn reel<S, F>(
    open: impl Fn() -> F,
    mut first: Option<Kept<S>>,
    (from, to): (i64, i64),
    out: &mpsc::Sender<dev::Result<dev::MediaPacket>>,
) -> Option<Kept<S>>
where
    S: Source,
    F: Future<Output = Result<S, Error>> + Send + 'static,
{
    let asked = Instant::now();
    let mut shown = false;
    let mut position =
        Position { known: None, last: None, repeats: false, end: to * 1000, keyframe: None };
    let mut start = from;
    // Sessions in a row that brought nothing.
    let mut useless = 0;
    let error = 'sessions: loop {
        // Until when what comes may be left over from what it was playing.
        let mut doubt = None;
        let (card, opened) = match first.take() {
            Some(kept) => {
                doubt = kept.played.then(|| Instant::now() + LEFT_OVER);
                position.known = kept.clock;
                (kept.card, kept.opened)
            }
            None => {
                // Not dropped halfway, for the camera to be told.
                let opening = tokio::spawn(open());
                let opened = Instant::now();
                match opening.await {
                    Ok(Ok(card)) => (card, opened),
                    Ok(Err(e)) => break Some(e),
                    Err(_) => break Some(Error::Protocol("the session broke")),
                }
            }
        };
        let patience = if doubt.is_some() { STILL_THERE } else { SILENCE };
        let mut now = Playing::start(card, opened, start, patience);
        let mut met = false;
        // Why this one ended, and the session if it only went quiet.
        let (why, quiet) = loop {
            // While nobody reads, nothing goes on.
            let Ok(room) = out.reserve().await else {
                return leave(now, position.known).await;
            };
            let packet = tokio::select! {
                () = out.closed() => return leave(now, position.known).await,
                packet = now.packets.recv() => packet,
            };
            let Some(packet) = packet else {
                break match now.task.take() {
                    Some(task) => match task.await {
                        Ok(Ok(card)) => (None, card),
                        Ok(Err(e)) => (Some(e), None),
                        Err(_) => (None, None),
                    },
                    None => (None, None),
                };
            };
            if !met {
                let Packet::Video { time, .. } = &packet else { continue };
                let far = |at: i64| (at - now.from * 1000).abs() > NEARBY;
                if doubt.is_some_and(|until| Instant::now() < until)
                    && position.at(*time).is_some_and(far)
                {
                    continue;
                }
                position.meet(*time, now.from);
                met = true;
            }
            // Only once it showed something new, or it would never go on.
            if let Packet::Video { keyframe: true, time, .. } = &packet
                && now.opened.elapsed() > RENEW
                && !position.repeats
                && position.last.is_some_and(|last| time.wrapping_sub(last) as i32 <= JUMP)
                && let Some(at) = position.at(*time).filter(|at| *at < position.end)
            {
                log::debug!("another session goes on with the recording");
                now.end().await;
                start = at.div_euclid(1000);
                continue 'sessions;
            }
            match position.step(packet) {
                Step::Give(packet) => {
                    if !std::mem::replace(&mut shown, true) {
                        let took = asked.elapsed();
                        let how = if doubt.is_some() { "same" } else { "new" };
                        log::debug!("the recording came after {took:.1?}, by the {how} session");
                    }
                    useless = 0;
                    room.send(Ok(packet));
                }
                Step::Skip => {}
                Step::End => return leave(now, position.known).await,
                Step::Lost(at) => {
                    log::debug!("the recording jumped");
                    position.last = None;
                    position.known = None;
                    position.keyframe = None;
                    // What came first was left over.
                    let early = doubt.is_some_and(|until| Instant::now() < until);
                    start = if early { now.from } else { at };
                    now.end().await;
                    useless += 1;
                    if useless > 2 {
                        break 'sessions Some(Error::Protocol("the recording jumps"));
                    }
                    continue 'sessions;
                }
            }
        };
        let (opened, age) = (now.opened, now.opened.elapsed());
        let last = position.last_at();
        let over = why.is_none() && last.is_some_and(|last| position.end - last < NEAR);
        if let Some(last) = last {
            start = (last / 1000 - BACK).max(from);
        }
        if let Some(card) = quiet {
            // Asked again only once, unless it brings something new.
            if !over && met && useless == 0 && age < RENEW {
                log::debug!("the camera went quiet after {age:.0?}: asking again");
                useless += 1;
                first = Some(Kept { card, opened, played: true, clock: position.known });
                continue;
            }
            close(card).await;
        }
        if over {
            break None;
        }
        useless += 1;
        log::debug!("the recording was cut after {age:.0?}: {why:?}");
        if useless > 2 {
            // There may be less than it told.
            let none = position.last.is_none();
            break why.or(none.then_some(Error::Timeout("waiting for the recording")));
        }
    };
    if let Some(error) = error {
        let _ = out.send(Err(convert(error))).await;
    }
    None
}

#[cfg(test)]
mod tests;
