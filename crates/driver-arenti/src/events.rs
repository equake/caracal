//! What the cameras noticed, asked of the cloud again and again. It would also tell by itself,
//! but only to one program for each account: see `docs/decisions/README.md`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{Days, Local, NaiveDate, NaiveDateTime, Timelike};
use nvr_device as dev;
use nvr_meari::{Account, Camera, Error, Event};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};

use crate::card::{naive, time};
use crate::cloud::{Accounts, convert};

const EVERY: Duration = Duration::from_secs(15);
/// Before a new login, if something else has the account now: it would be the one to go then.
const YIELD: Duration = Duration::from_secs(300);
/// Minutes after midnight when the day before still matters.
const LATE: u32 = 10;
/// Requests to the cloud.
const AT_ONCE: usize = 4;

/// Who has the events.
pub trait Source: Send + 'static {
    fn events(
        &self,
        camera: Camera,
        day: NaiveDate,
    ) -> impl Future<Output = Result<Vec<Event>, Error>> + Send + 'static;
    /// Finds a session that may work, after one ended. `true` if there is one to try.
    fn renew(&mut self, since: Instant) -> impl Future<Output = dev::Result<bool>> + Send;
}

/// Runs several at once, and the answers come in any order. Fails with the first that does.
async fn together<T: Send + 'static>(
    all: impl IntoIterator<Item = impl Future<Output = Result<T, Error>> + Send + 'static>,
) -> Result<Vec<T>, Error> {
    let mut all = all.into_iter();
    let mut running = JoinSet::new();
    for one in all.by_ref().take(AT_ONCE) {
        running.spawn(one);
    }
    let mut answers = vec![];
    while let Some(done) = running.join_next().await {
        answers.push(done.map_err(|_| Error::Protocol("a request broke"))??);
        if let Some(one) = all.next() {
            running.spawn(one);
        }
    }
    Ok(answers)
}

async fn ask(account: Arc<Account>, camera: Camera, day: NaiveDate) -> Result<Vec<Event>, Error> {
    account.events(&camera, day).await
}

/// What a camera noticed from one time to another.
pub async fn between(
    account: &Arc<Account>,
    camera: &Camera,
    from: dev::DateTime,
    to: dev::DateTime,
) -> dev::Result<Vec<dev::Moment>> {
    let (first, last) = (naive(dev::seconds(from)), naive(dev::seconds(to)));
    let days = first.date().iter_days().take_while(|d| *d <= last.date());
    let found = together(days.map(|day| ask(account.clone(), camera.clone(), day))).await;
    Ok(moments(found.map_err(convert)?.into_iter().flatten(), first, last))
}

fn moments(
    events: impl Iterator<Item = Event>,
    from: NaiveDateTime,
    to: NaiveDateTime,
) -> Vec<dev::Moment> {
    let mut all: Vec<_> = events
        .filter_map(|e| Some((e.at.filter(|at| (from..=to).contains(at))?, kind(e.kind))))
        .collect();
    all.sort_by_key(|(at, _)| *at);
    all.into_iter().map(|(at, kind)| dev::Moment { at: time(at), kind }).collect()
}

pub struct Cloud {
    accounts: Arc<Accounts>,
    login: dev::Account,
    account: Arc<Account>,
}

impl Cloud {
    pub fn new(accounts: Arc<Accounts>, login: dev::Account, account: Arc<Account>) -> Self {
        Self { accounts, login, account }
    }
}

impl Source for Cloud {
    fn events(
        &self,
        camera: Camera,
        day: NaiveDate,
    ) -> impl Future<Output = Result<Vec<Event>, Error>> + Send + 'static {
        ask(self.account.clone(), camera, day)
    }

    async fn renew(&mut self, since: Instant) -> dev::Result<bool> {
        // Who opens a camera logs in at once, and that session serves here too.
        let current = self.accounts.current(&self.login).await;
        if let Some(current) = current.filter(|c| !Arc::ptr_eq(c, &self.account)) {
            self.account = current;
            return Ok(true);
        }
        if since.elapsed() < YIELD {
            return Ok(false);
        }
        self.accounts.connect(&self.login).await?;
        if let Some(current) = self.accounts.current(&self.login).await {
            self.account = current;
        }
        Ok(true)
    }
}

pub struct Stream<S> {
    source: S,
    cameras: Vec<(dev::ChannelId, Camera)>,
    /// Those already told, or there before, and of which day.
    seen: HashMap<(dev::ChannelId, String), NaiveDate>,
    ready: VecDeque<dev::Event>,
    due: Instant,
    /// Since when something else has the account.
    evicted: Option<Instant>,
}

impl<S: Source> Stream<S> {
    /// What there is by now is not news.
    pub async fn open(source: S, cameras: Vec<(dev::ChannelId, Camera)>) -> dev::Result<Self> {
        let mut stream = Self {
            source,
            cameras,
            seen: HashMap::new(),
            ready: VecDeque::new(),
            due: Instant::now() + EVERY,
            evicted: None,
        };
        stream.look(Local::now().naive_local()).await.map_err(convert)?;
        stream.ready.clear();
        Ok(stream)
    }

    async fn look(&mut self, now: NaiveDateTime) -> Result<(), Error> {
        let today = now.date();
        let before = today - Days::new(1);
        let late = now.hour() == 0 && now.minute() < LATE;
        let days: &[_] = if late { &[today, before] } else { &[today] };
        let mut asks = vec![];
        for (channel, camera) in &self.cameras {
            for day in days {
                let events = self.source.events(camera.clone(), *day);
                let (channel, day) = (*channel, *day);
                asks.push(async move { Ok((channel, day, events.await?)) });
            }
        }
        // If one fails, the others are told the next time.
        let mut new = vec![];
        for (channel, day, events) in together(asks).await? {
            for event in events {
                if self.seen.insert((channel, event.id.clone()), day).is_none() {
                    log::debug!("channel {}: event {event:?}", channel.0);
                    new.push((channel, event));
                }
            }
        }
        self.seen.retain(|_, day| *day >= before);
        new.sort_by_key(|(_, event)| event.at);
        for (channel, event) in new {
            // Only the start is told.
            for active in [true, false] {
                self.ready.push_back(dev::Event {
                    channel: Some(channel),
                    kind: kind(event.kind),
                    active,
                    at: event.at.map(time),
                });
            }
        }
        Ok(())
    }

    async fn look_again(&mut self) -> dev::Result<()> {
        if let Some(since) = self.evicted {
            match self.source.renew(since).await {
                Ok(true) => self.evicted = None,
                Ok(false) => return Ok(()),
                Err(e) if e.is_final() => return Err(e),
                Err(e) => {
                    log::debug!("no new session for the events: {e}");
                    return Ok(());
                }
            }
        }
        match self.look(Local::now().naive_local()).await {
            Ok(()) => Ok(()),
            Err(Error::Evicted) => {
                log::info!("something else logged in with the account: no events for now");
                self.evicted = Some(Instant::now());
                Ok(())
            }
            // What happens meanwhile is told later.
            Err(e @ (Error::Io(_) | Error::Timeout(_))) => {
                log::debug!("no events this time: {e}");
                Ok(())
            }
            Err(e) => Err(convert(e)),
        }
    }
}

#[async_trait]
impl<S: Source> dev::EventStream for Stream<S> {
    async fn next(&mut self) -> dev::Result<Option<dev::Event>> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return Ok(Some(event));
            }
            let now = Instant::now();
            if now < self.due {
                sleep(self.due - now).await;
            }
            self.due = Instant::now() + EVERY;
            self.look_again().await?;
        }
    }
}

/// The names of the others are as in <https://github.com/ajeanney/Ha-CloudEdge-Meari>.
fn kind(kind: Option<u32>) -> dev::EventKind {
    use dev::EventKind::{Motion, Other, Person, Storage};
    let name = match kind {
        // The first is told of cameras with no sensor other than the picture.
        Some(1 | 2) => return Motion,
        Some(11 | 20) => return Person,
        Some(21) => return Storage,
        Some(3) => "Visitor",
        Some(6) => "Noise",
        Some(7) => "Baby cry",
        Some(8 | 12) => "Face",
        Some(9) => "Call",
        Some(10) => "Tamper",
        Some(14) => "Dog bark",
        Some(17) => "Cat",
        Some(18) => "Pet",
        Some(19) => "Package",
        Some(39) => "Fire",
        Some(41) => "Cat meow",
        Some(other) => return Other(format!("Arenti {other}")),
        None => "Arenti",
    };
    Other(name.into())
}

#[cfg(test)]
mod tests;
