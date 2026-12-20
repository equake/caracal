use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use nvr_device::{ChannelId, DateTime, Device, Error, Event, EventKind, Result};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::Problem;

const MAX_ALARMS: usize = 200;
/// Motion comes and goes: what starts again this soon is still the same alarm.
const MERGE: Duration = Duration::from_secs(10);
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// A connection that lived this long resets the retry delay.
const STABLE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alarm {
    /// Grows with each new alarm.
    pub id: u64,
    pub channel: Option<ChannelId>,
    pub kind: EventKind,
    pub start: SystemTime,
    /// The start by the clock of the device, if it tells.
    pub at: Option<DateTime>,
    /// `None` while it goes on.
    pub end: Option<SystemTime>,
}

#[derive(Debug, Default)]
struct Log {
    /// Newest first.
    alarms: VecDeque<Alarm>,
    last_id: u64,
    problem: Option<Problem>,
}

impl Log {
    /// Whether anything changed.
    fn add(&mut self, event: Event, now: SystemTime) -> bool {
        let same = |a: &&mut Alarm| a.channel == event.channel && a.kind == event.kind;
        let last = self.alarms.iter_mut().find(same);
        if !event.active {
            return match last {
                Some(alarm) if alarm.end.is_none() => {
                    alarm.end = Some(now);
                    true
                }
                _ => false,
            };
        }
        if let Some(alarm) = last {
            let Some(end) = alarm.end else { return false };
            // The clock may have been set back.
            if now.duration_since(end).unwrap_or_default() < MERGE {
                alarm.end = None;
                return true;
            }
        }
        self.last_id += 1;
        let Event { channel, kind, at, .. } = event;
        let id = self.last_id;
        self.alarms.push_front(Alarm { id, channel, kind, start: now, at, end: None });
        self.alarms.truncate(MAX_ALARMS);
        true
    }

    /// Nobody will tell when the current ones end.
    fn end_all(&mut self, now: SystemTime) {
        for alarm in self.alarms.iter_mut().filter(|a| a.end.is_none()) {
            alarm.end = Some(now);
        }
    }
}

/// Follows the events of a device, and reconnects, until dropped.
pub struct Alarms {
    log: Arc<Mutex<Log>>,
    changed: Arc<dyn Fn() + Send + Sync>,
    device: Arc<dyn Device>,
    task: Option<JoinHandle<()>>,
}

impl Alarms {
    /// `None` if the device has no events. `changed` runs on a worker thread.
    pub fn new(
        device: Arc<dyn Device>,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Option<Self> {
        device.events()?;
        Some(Self { log: Arc::default(), changed: Arc::new(changed), device, task: None })
    }

    /// Connects, unless it already did.
    pub fn resume(&mut self, rt: &Handle) {
        if self.task.is_none() {
            let (device, log, changed) =
                (self.device.clone(), self.log.clone(), self.changed.clone());
            self.task = Some(rt.spawn(async move { follow(&*device, &log, &*changed).await }));
        }
    }

    /// Disconnects, but keeps the alarms so far.
    pub fn pause(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            lock(&self.log).end_all(SystemTime::now());
        }
    }

    /// Newest first.
    pub fn list(&self) -> Vec<Alarm> {
        lock(&self.log).alarms.iter().cloned().collect()
    }

    /// Why no events are coming, if so.
    pub fn problem(&self) -> Option<Problem> {
        lock(&self.log).problem.clone()
    }
}

impl Drop for Alarms {
    fn drop(&mut self) {
        self.pause();
    }
}

fn lock(log: &Mutex<Log>) -> MutexGuard<'_, Log> {
    log.lock().unwrap_or_else(|e| e.into_inner())
}

async fn follow(device: &dyn Device, log: &Mutex<Log>, changed: &(dyn Fn() + Send + Sync)) {
    let mut delay = RETRY_MIN;
    loop {
        let started = Instant::now();
        let reason = match receive(device, log, changed).await {
            Ok(()) => Problem::Ended,
            Err(e) => {
                log::warn!("events: {e}");
                Problem::from(&e)
            }
        };
        {
            let mut log = lock(log);
            log.end_all(SystemTime::now());
            log.problem = Some(reason.clone());
        }
        changed();
        // Insisting cannot help, and could lock the account.
        if matches!(reason, Problem::Auth | Problem::Unsupported | Problem::Forbidden) {
            return;
        }
        if started.elapsed() > STABLE {
            delay = RETRY_MIN;
        }
        tokio::time::sleep(crate::spread(delay)).await;
        delay = (delay * 2).min(RETRY_MAX);
    }
}

async fn receive(
    device: &dyn Device,
    log: &Mutex<Log>,
    changed: &(dyn Fn() + Send + Sync),
) -> Result<()> {
    let mut events = device.events().ok_or(Error::Unsupported)?.open().await?;
    if lock(log).problem.take().is_some() {
        changed();
    }
    while let Some(event) = events.next().await? {
        log::debug!("{event:?}");
        if lock(log).add(event, SystemTime::now()) {
            changed();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use async_trait::async_trait;
    use nvr_device::{DeviceInfo, EventStream, Events};

    use super::*;

    fn event(channel: u16, kind: EventKind, active: bool) -> Event {
        Event { channel: Some(ChannelId(channel)), kind, active, at: None }
    }

    #[test]
    fn merges_what_comes_and_goes() {
        use EventKind::{Motion, Person};
        let at = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        let mut log = Log::default();
        assert!(!log.add(event(1, Motion, false), at(0)), "it never started");
        assert!(log.add(event(1, Motion, true), at(1)));
        assert!(!log.add(event(1, Motion, true), at(2)), "repeated");
        assert!(log.add(event(1, Person, true), at(3)));
        assert!(log.add(event(2, Motion, true), at(3)));
        assert!(log.add(event(1, Motion, false), at(5)));
        assert!(log.add(event(1, Motion, true), at(14)));
        assert_eq!(log.alarms.len(), 3);
        assert_eq!((log.alarms[2].start, log.alarms[2].end), (at(1), None));
        assert!(log.add(event(1, Motion, false), at(20)));
        assert!(log.add(event(1, Motion, true), at(30)));
        assert_eq!(log.alarms.len(), 4);
        assert_eq!((log.alarms[0].id, log.alarms[3].end), (4, Some(at(20))));
        for i in 0..1000 {
            log.add(event(i, Motion, true), at(40));
        }
        assert_eq!(log.alarms.len(), MAX_ALARMS);
    }

    /// Sends one event in each connection, and then closes it.
    struct Fake(DeviceInfo, AtomicU32);
    struct Once(Option<Event>);

    impl Device for Fake {
        fn info(&self) -> &DeviceInfo {
            &self.0
        }
        fn events(&self) -> Option<&dyn Events> {
            Some(self)
        }
    }

    #[async_trait]
    impl Events for Fake {
        async fn open(&self) -> Result<Box<dyn EventStream>> {
            match self.1.fetch_add(1, Ordering::Relaxed) {
                n @ 0..=1 => Ok(Box::new(Once(Some(event(n as u16, EventKind::Motion, true))))),
                _ => Err(Error::Unsupported),
            }
        }
    }

    #[async_trait]
    impl EventStream for Once {
        async fn next(&mut self) -> Result<Option<Event>> {
            Ok(self.0.take())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reconnects_until_it_is_useless() {
        let info = DeviceInfo { model: String::new(), channels: vec![], cloud_id: None };
        let fake = Arc::new(Fake(info, AtomicU32::new(0)));
        let mut alarms = Alarms::new(fake.clone(), || {}).unwrap();
        alarms.resume(&Handle::current());
        tokio::time::sleep(RETRY_MAX * 5).await;
        assert_eq!(fake.1.load(Ordering::Relaxed), 3);
        let list = alarms.list();
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|a| a.end.is_some()), "nobody would end them");
        assert_eq!(alarms.problem(), Some(Problem::Unsupported));
    }
}
