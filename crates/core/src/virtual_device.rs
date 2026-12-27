//! Channels of several devices as if they were of one, so that all that works with a
//! device also works with them.

use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use nvr_device::{
    Change, Changed, Channel, ChannelId, DateTime, Details, Device, DeviceInfo, Error, Event,
    EventKind, EventStream, Events, Group, Keep, Live, MediaStream, Moment, Ptz, PtzSession,
    Recording, Recordings, Result, StreamKind,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::Link;
use crate::retry::Retry;

/// One of the devices, connected when first needed.
pub struct Member {
    /// Of the saved device.
    pub id: String,
    pub name: String,
    /// How to connect, or why that is not possible, such as without its password.
    link: Result<Link>,
    device: OnceLock<Arc<dyn Device>>,
    /// Held while connecting, so that many channels connect once. How it last failed.
    failed: tokio::sync::Mutex<Option<(Instant, Error)>>,
    connected: Box<dyn Fn() + Send + Sync>,
}

impl Member {
    /// `connected` runs on a worker thread, once.
    pub fn new(
        id: String,
        name: String,
        link: Result<Link>,
        connected: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (device, failed) = (OnceLock::new(), tokio::sync::Mutex::new(None));
        Self { id, name, link, device, failed, connected: Box::new(connected) }
    }

    /// Itself, if it was needed and answered.
    pub fn connected(&self) -> Option<&Arc<dyn Device>> {
        self.device.get()
    }

    async fn device(&self) -> Result<&Arc<dyn Device>> {
        if let Some(device) = self.device.get() {
            return Ok(device);
        }
        let asked = Instant::now();
        let mut failed = self.failed.lock().await;
        if let Some(device) = self.device.get() {
            return Ok(device);
        }
        // Someone else just tried, or trying again could lock the account.
        if let Some((at, e)) = &*failed
            && (*at >= asked || matches!(e, Error::Auth))
        {
            return Err(again(e));
        }
        let (driver, endpoint) = self.link.as_ref().map_err(again)?;
        match driver.connect(endpoint).await {
            Ok(device) => {
                let device = self.device.get_or_init(|| device);
                (self.connected)();
                Ok(device)
            }
            Err(e) => {
                *failed = Some((Instant::now(), again(&e)));
                Err(e)
            }
        }
    }
}

/// Those of connecting, as errors cannot be cloned.
fn again(e: &Error) -> Error {
    match e {
        Error::Auth => Error::Auth,
        Error::Timeout(what) => Error::Timeout(what),
        Error::Unsupported => Error::Unsupported,
        Error::Forbidden => Error::Forbidden,
        Error::NotInCloud => Error::NotInCloud,
        Error::Io(e) => Error::Io(std::io::Error::new(e.kind(), e.to_string())),
        other => Error::Protocol(other.to_string()),
    }
}

/// A channel of the virtual device.
#[derive(Debug, Clone)]
pub struct Place {
    pub id: ChannelId,
    /// Until the device tells its own.
    pub name: String,
    /// Position of the member, and the channel there. `None` if vacant.
    pub from: Option<(usize, ChannelId)>,
}

pub struct VirtualDevice {
    info: DeviceInfo,
    places: Vec<Place>,
    members: Vec<Arc<Member>>,
}

impl VirtualDevice {
    pub fn new(places: Vec<Place>, members: Vec<Arc<Member>>) -> Self {
        let told = |place: &Place| {
            let (member, id) = place.from?;
            let info = members.get(member)?.connected()?.info();
            info.channels.iter().find(|c| c.id == id).cloned()
        };
        let channels = places
            .iter()
            .map(|place| match told(place) {
                Some(channel) => Channel { id: place.id, ..channel },
                None => Channel {
                    id: place.id,
                    name: place.name.clone(),
                    model: None,
                    moves: None,
                    presets: vec![],
                },
            })
            .collect();
        let info = DeviceInfo { model: String::new(), channels, cloud_id: None, cloud_via: None };
        Self { info, places, members }
    }

    /// The same, with what the members told since.
    pub fn refreshed(&self) -> Self {
        Self::new(self.places.clone(), self.members.clone())
    }

    pub fn members(&self) -> &[Arc<Member>] {
        &self.members
    }

    async fn find(&self, id: ChannelId) -> Result<(&Arc<dyn Device>, ChannelId)> {
        let place = self.places.iter().find(|p| p.id == id).ok_or(Error::NoCamera)?;
        let (member, channel) = place.from.ok_or(Error::Vacant)?;
        Ok((self.members[member].device().await?, channel))
    }
}

impl Device for VirtualDevice {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn owner(&self, channel: ChannelId) -> Option<&str> {
        let place = self.places.iter().find(|p| p.id == channel)?;
        Some(&self.members.get(place.from?.0)?.name)
    }

    fn live(&self) -> Option<&dyn Live> {
        Some(self)
    }

    fn ptz(&self) -> Option<&dyn Ptz> {
        Some(self)
    }

    fn events(&self) -> Option<&dyn Events> {
        Some(self)
    }

    fn details(&self) -> Option<&dyn Details> {
        Some(self)
    }

    fn recordings(&self) -> Option<&dyn Recordings> {
        Some(self)
    }
}

#[async_trait]
impl Live for VirtualDevice {
    async fn open(&self, channel: ChannelId, stream: StreamKind) -> Result<Box<dyn MediaStream>> {
        let (device, channel) = self.find(channel).await?;
        device.live().ok_or(Error::Unsupported)?.open(channel, stream).await
    }
}

#[async_trait]
impl Ptz for VirtualDevice {
    async fn open(&self, channel: ChannelId) -> Result<Box<dyn PtzSession>> {
        let (device, channel) = self.find(channel).await?;
        device.ptz().ok_or(Error::Unsupported)?.open(channel).await
    }
}

#[async_trait]
impl Recordings for VirtualDevice {
    async fn days(&self, channel: ChannelId, year: u16, month: u8) -> Result<Vec<u8>> {
        let (device, channel) = self.find(channel).await?;
        device.recordings().ok_or(Error::Unsupported)?.days(channel, year, month).await
    }

    async fn find(
        &self,
        channel: ChannelId,
        from: DateTime,
        to: DateTime,
    ) -> Result<Vec<Recording>> {
        let (device, channel) = VirtualDevice::find(self, channel).await?;
        device.recordings().ok_or(Error::Unsupported)?.find(channel, from, to).await
    }

    async fn play(
        &self,
        channel: ChannelId,
        recording: &Recording,
        from: DateTime,
    ) -> Result<Box<dyn MediaStream>> {
        let (device, channel) = VirtualDevice::find(self, channel).await?;
        device.recordings().ok_or(Error::Unsupported)?.play(channel, recording, from).await
    }

    async fn noticed(
        &self,
        channel: ChannelId,
        from: DateTime,
        to: DateTime,
    ) -> Result<Vec<Moment>> {
        let (device, channel) = VirtualDevice::find(self, channel).await?;
        device.recordings().ok_or(Error::Unsupported)?.noticed(channel, from, to).await
    }

    fn one_at_a_time(&self, channel: ChannelId) -> bool {
        let place = self.places.iter().find(|p| p.id == channel).and_then(|p| p.from);
        place.is_some_and(|(member, channel)| {
            let device = self.members.get(member).and_then(|m| m.connected());
            device.and_then(|d| d.recordings()).is_some_and(|r| r.one_at_a_time(channel))
        })
    }
}

/// Only of its channels: what is about a whole device is in that device.
#[async_trait]
impl Details for VirtualDevice {
    async fn device(&self) -> Result<Vec<Group>> {
        Err(Error::Unsupported)
    }

    async fn channel(&self, channel: ChannelId) -> Result<Vec<Group>> {
        let (device, channel) = self.find(channel).await?;
        device.details().ok_or(Error::Unsupported)?.channel(channel).await
    }

    async fn change(&self, change: &Change, keep: &Keep<'_>) -> Result<Changed> {
        let channel = change.channel.ok_or(Error::Unsupported)?;
        let (device, channel) = self.find(channel).await?;
        let change = Change { channel: Some(channel), ..change.clone() };
        device.details().ok_or(Error::Unsupported)?.change(&change, keep).await
    }
}

#[async_trait]
impl Events for VirtualDevice {
    /// Each member reconnects by itself, so that one that is away does not stop the others.
    async fn open(&self) -> Result<Box<dyn EventStream>> {
        let (sender, events) = unbounded_channel();
        let problem = Arc::new(Mutex::new(None));
        let mut tasks = JoinSet::new();
        for (i, member) in self.members.iter().enumerate() {
            let places = self.places.iter().filter_map(|p| match p.from {
                Some((m, channel)) if m == i => Some((channel, p.id)),
                _ => None,
            });
            let relay = Relay { places: places.collect(), sender: sender.clone(), active: vec![] };
            let (member, problem) = (member.clone(), problem.clone());
            tasks.spawn(async move {
                let e = follow(&member, relay).await;
                *problem.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
            });
        }
        Ok(Box::new(Merged { events, problem, _tasks: tasks }))
    }
}

struct Merged {
    events: UnboundedReceiver<Event>,
    /// Why the last member to give up did.
    problem: Arc<Mutex<Option<Error>>>,
    _tasks: JoinSet<()>,
}

#[async_trait]
impl EventStream for Merged {
    async fn next(&mut self) -> Result<Option<Event>> {
        match self.events.recv().await {
            Some(event) => Ok(Some(event)),
            // Nobody is left.
            None => {
                let problem = self.problem.lock().unwrap_or_else(|e| e.into_inner()).take();
                Err(problem.unwrap_or(Error::Unsupported))
            }
        }
    }
}

/// Passes on the events of the channels that are here.
struct Relay {
    /// The channel in the device, and here.
    places: Vec<(ChannelId, ChannelId)>,
    sender: UnboundedSender<Event>,
    active: Vec<(ChannelId, EventKind)>,
}

impl Relay {
    fn pass(&mut self, event: &Event) {
        for (_, id) in self.places.iter().filter(|(there, _)| event.channel == Some(*there)) {
            let this = (*id, event.kind.clone());
            self.active.retain(|a| *a != this);
            if event.active {
                self.active.push(this);
            }
            let _ = self.sender.send(Event { channel: Some(*id), ..event.clone() });
        }
    }

    /// Nobody will tell when they end.
    fn end_all(&mut self) {
        for (channel, kind) in self.active.drain(..) {
            let event = Event { channel: Some(channel), kind, active: false, at: None };
            let _ = self.sender.send(event);
        }
    }
}

/// Until insisting cannot help.
async fn follow(member: &Member, mut relay: Relay) -> Error {
    let mut retry = Retry::new();
    loop {
        retry.start();
        let result = receive(member, &mut relay).await;
        relay.end_all();
        match result {
            Ok(()) => {}
            Err(e) if e.is_final() => return e,
            Err(e) => log::warn!("events: {e}"),
        }
        retry.wait().await;
    }
}

async fn receive(member: &Member, relay: &mut Relay) -> Result<()> {
    let device = member.device().await?;
    let mut events = device.events().ok_or(Error::Unsupported)?.open().await?;
    while let Some(event) = events.next().await? {
        relay.pass(&event);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use nvr_device::{Driver, Endpoint};

    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    use std::time::Duration;

    use super::*;

    /// With two cameras of the same name in each device. Away at first, if so told, and
    /// refuses any password but "right".
    struct Fake {
        tries: AtomicU32,
        away: u32,
    }
    struct FakeDevice(DeviceInfo);
    struct Script(Vec<Event>);

    #[async_trait]
    impl Driver for Fake {
        fn id(&self) -> &'static str {
            "fake"
        }

        fn name(&self) -> &'static str {
            "fake"
        }

        async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<dyn Device>> {
            let tries = self.tries.fetch_add(1, Relaxed);
            tokio::time::sleep(Duration::from_millis(10)).await;
            if endpoint.credentials.password != "right" {
                return Err(Error::Auth);
            }
            if tries < self.away {
                return Err(Error::Timeout("connecting"));
            }
            let channel = |i| Channel {
                id: ChannelId(i),
                name: format!("CH{i}"),
                model: None,
                moves: None,
                presets: vec![i as u8],
            };
            let channels = vec![channel(0), channel(1)];
            Ok(Arc::new(FakeDevice(DeviceInfo {
                model: "".into(),
                channels,
                cloud_id: None,
                cloud_via: None,
            })))
        }
    }

    impl Device for FakeDevice {
        fn info(&self) -> &DeviceInfo {
            &self.0
        }
        fn events(&self) -> Option<&dyn Events> {
            Some(self)
        }
        fn recordings(&self) -> Option<&dyn Recordings> {
            Some(self)
        }
    }

    #[async_trait]
    impl Events for FakeDevice {
        async fn open(&self) -> Result<Box<dyn EventStream>> {
            let event = |channel: Option<u16>, active| Event {
                channel: channel.map(ChannelId),
                kind: EventKind::Motion,
                active,
                at: None,
            };
            Ok(Box::new(Script(vec![
                event(Some(1), true),
                event(Some(0), true),
                event(None, true),
            ])))
        }
    }

    #[async_trait]
    impl EventStream for Script {
        async fn next(&mut self) -> Result<Option<Event>> {
            Ok(self.0.pop())
        }
    }

    #[async_trait]
    impl Recordings for FakeDevice {
        async fn days(&self, channel: ChannelId, _: u16, _: u8) -> Result<Vec<u8>> {
            Ok(vec![channel.0 as u8 + 10])
        }
        async fn find(&self, _: ChannelId, _: DateTime, _: DateTime) -> Result<Vec<Recording>> {
            Ok(vec![])
        }
        async fn play(
            &self,
            _: ChannelId,
            _: &Recording,
            _: DateTime,
        ) -> Result<Box<dyn MediaStream>> {
            Err(Error::Unsupported)
        }
    }

    fn member(name: &str, password: Option<&str>, away: u32) -> (Arc<Member>, Arc<Fake>) {
        let driver = Arc::new(Fake { tries: AtomicU32::new(0), away });
        let link = match password {
            Some(password) => Ok((
                driver.clone() as Arc<dyn Driver>,
                Endpoint {
                    credentials: nvr_device::Credentials {
                        password: password.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )),
            None => Err(Error::Auth),
        };
        (Arc::new(Member::new(name.into(), name.into(), link, || {})), driver)
    }

    fn place(id: u16, from: Option<(usize, u16)>) -> Place {
        let from = from.map(|(member, channel)| (member, ChannelId(channel)));
        Place { id: ChannelId(id), name: format!("Saved {id}"), from }
    }

    #[tokio::test(start_paused = true)]
    async fn passes_on_to_each_device() {
        let ((home, driver), (shop, _)) =
            (member("Home", Some("right"), 0), member("Shop", Some("right"), 0));
        let places = vec![
            place(5, Some((1, 1))),
            place(2, Some((0, 1))),
            place(3, Some((0, 0))),
            place(4, None),
        ];
        let view = VirtualDevice::new(places, vec![home, shop]);
        assert_eq!(view.info().channels[0].name, "Saved 5");
        let days = |id| view.recordings().unwrap().days(ChannelId(id), 2026, 1);
        // Both at once, over one connection.
        let (a, b) = tokio::join!(days(2), days(3));
        assert_eq!((a.unwrap(), b.unwrap()), (vec![11], vec![10]));
        assert_eq!(driver.tries.load(Relaxed), 1);
        assert_eq!(days(5).await.unwrap(), [11]);
        assert!(matches!(days(4).await, Err(Error::Vacant)));
        let names = |v: &VirtualDevice| {
            v.info().channels.iter().map(|c| (c.id.0, c.name.clone())).collect::<Vec<_>>()
        };
        let expected = [(5, "CH1"), (2, "CH1"), (3, "CH0"), (4, "Saved 4")];
        let owners = [5, 2, 3, 4].map(|id| view.owner(ChannelId(id)));
        assert_eq!(owners, [Some("Shop"), Some("Home"), Some("Home"), None]);
        assert_eq!(names(&view.refreshed()), expected.map(|(i, n)| (i, n.to_owned())));
    }

    #[tokio::test(start_paused = true)]
    async fn insists_unless_the_password_is_wrong() {
        let ((wrong, refused), (none, untried), (late, _)) =
            (member("a", Some("x"), 0), member("b", None, 0), member("c", Some("right"), 1));
        let places = vec![place(0, Some((0, 0))), place(1, Some((1, 0))), place(2, Some((2, 0)))];
        let view = VirtualDevice::new(places, vec![wrong, none, late]);
        for id in [0, 0, 1] {
            let found = view.recordings().unwrap().days(ChannelId(id), 2026, 1).await;
            assert!(matches!(found, Err(Error::Auth)));
        }
        assert_eq!((refused.tries.load(Relaxed), untried.tries.load(Relaxed)), (1, 0));
        // Those of the other device still come, only of the channel that is here, and end
        // when the connection does.
        let mut events = view.events().unwrap().open().await.unwrap();
        for active in [true, false, true, false] {
            let event = events.next().await.unwrap().unwrap();
            assert_eq!((event.channel, event.active), (Some(ChannelId(2)), active));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_when_everyone_does() {
        let view = VirtualDevice::new(vec![place(0, Some((0, 0)))], vec![member("a", None, 0).0]);
        let mut events = view.events().unwrap().open().await.unwrap();
        assert!(matches!(events.next().await, Err(Error::Auth)));
    }
}
