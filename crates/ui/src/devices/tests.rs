//! The whole interface, with made up devices and no window system.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nvr_core::{CodeCamera, Secrets, Seen};
use nvr_device::{
    Change, Channel, ChannelId, Credentials, Details, DeviceInfo, Edit, Event, EventKind,
    EventStream, Events, Field, Group, Item, Keep, Move, Ptz, PtzAction, PtzSession, Span, Topic,
    Value,
};
use slint::Model;

use crate::{Copies, Setup};

use super::*;

/// A recorder at any address, with the password "right".
struct FakeDriver;
struct FakeDevice(DeviceInfo);

/// What the cameras were told to do.
static MOVES: Mutex<Vec<(u16, PtzAction)>> = Mutex::new(vec![]);

/// Of camera 4.
static RESTARTS: AtomicUsize = AtomicUsize::new(0);
static NAME: Mutex<String> = Mutex::new(String::new());

struct FakePtz(u16);

/// Allowed a while after asking. Sees what `SEEN` gets, which is there while open.
struct FakeCamera;
/// How many more times it says no. Nothing before asking.
static ASKED: Mutex<Option<u8>> = Mutex::new(None);
type Watcher = Arc<dyn Fn(Seen) + Send + Sync>;
static SEEN: Mutex<Option<Watcher>> = Mutex::new(None);

struct OpenCamera;

impl Drop for OpenCamera {
    fn drop(&mut self) {
        *SEEN.lock().unwrap() = None;
    }
}

impl CodeCamera for FakeCamera {
    fn allowed(&self) -> bool {
        match &mut *ASKED.lock().unwrap() {
            Some(0) => true,
            Some(left) => {
                *left -= 1;
                false
            }
            None => false,
        }
    }

    fn ask(&self) {
        *ASKED.lock().unwrap() = Some(1);
    }

    fn open(
        &self,
        seen: Box<dyn Fn(Seen) + Send + Sync>,
    ) -> Result<Box<dyn std::any::Any + Send>, String> {
        *SEEN.lock().unwrap() = Some(seen.into());
        Ok(Box::new(OpenCamera))
    }
}

fn see(seen: Seen) {
    let watcher = SEEN.lock().unwrap().clone();
    watcher.expect("the camera is closed")(seen);
}

#[async_trait::async_trait]
impl PtzSession for FakePtz {
    async fn act(&mut self, action: PtzAction) -> Result<(), Error> {
        MOVES.lock().unwrap().push((self.0, action));
        Ok(())
    }
}

#[async_trait::async_trait]
impl Ptz for FakeDevice {
    async fn open(&self, channel: ChannelId) -> Result<Box<dyn PtzSession>, Error> {
        Ok(Box::new(FakePtz(channel.0)))
    }
}

impl Device for FakeDevice {
    fn info(&self) -> &DeviceInfo {
        &self.0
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

    fn raw(&self) -> Option<&dyn nvr_device::Raw> {
        Some(self)
    }

    fn recordings(&self) -> Option<&dyn nvr_device::Recordings> {
        Some(self)
    }
}

/// Camera 4 recorded on the 2nd of every month, twice.
#[async_trait::async_trait]
impl nvr_device::Recordings for FakeDevice {
    async fn days(&self, _: ChannelId, _: u16, _: u8) -> Result<Vec<u8>, Error> {
        Ok(vec![2])
    }

    async fn find(
        &self,
        channel: ChannelId,
        from: nvr_device::DateTime,
        _: nvr_device::DateTime,
    ) -> Result<Vec<nvr_device::Recording>, Error> {
        if channel.0 != 4 || from.day != 2 {
            return Ok(vec![]);
        }
        let at = |hour| nvr_device::DateTime { hour, ..from };
        let file = |hour, kind| nvr_device::Recording {
            id: format!("{hour}"),
            from: at(hour),
            to: at(hour + 6),
            kind,
            bytes: Some(10 << 20),
        };
        use nvr_device::RecordingKind::*;
        Ok(vec![file(0, Continuous), file(12, Motion)])
    }

    /// Tests have no window to show it in.
    async fn play(
        &self,
        _: ChannelId,
        _: &nvr_device::Recording,
        _: nvr_device::DateTime,
    ) -> Result<Box<dyn nvr_device::MediaStream>, Error> {
        Err(Error::Unsupported)
    }
}

/// The name of camera 4 as a JSON text.
#[async_trait::async_trait]
impl nvr_device::Raw for FakeDevice {
    async fn names(&self) -> Result<Vec<String>, Error> {
        Ok(vec!["Names".into()])
    }

    async fn read(&self, name: &str) -> Result<String, Error> {
        assert_eq!(name, "Names");
        Ok(format!("{:?}", NAME.lock().unwrap()))
    }

    fn compare(&self, from: &str, to: &str) -> Result<Vec<nvr_device::RawChange>, Error> {
        let quoted = |s: &str| s.starts_with('"') && s.ends_with('"') && s.len() > 1;
        if !quoted(to) {
            return Err(Error::BadText(nvr_device::Fault::Kind(".".into())));
        }
        let (from, to) = (from.to_owned(), to.to_owned());
        Ok(if from == to {
            vec![]
        } else {
            vec![nvr_device::RawChange { at: ".".into(), from, to }]
        })
    }

    async fn write(
        &self,
        _: &str,
        from: &str,
        to: &str,
        keep: &Keep<'_>,
    ) -> Result<Changed, Error> {
        assert_eq!(from, format!("{:?}", NAME.lock().unwrap()));
        keep("Names", from.as_bytes()).map_err(Error::NotKept)?;
        *NAME.lock().unwrap() = to.trim_matches('"').into();
        Ok(Changed::Now)
    }
}

#[async_trait::async_trait]
impl Details for FakeDevice {
    async fn device(&self) -> Result<Vec<Group>, Error> {
        let items = vec![(Field::Running, Value::Minutes(1500)).into()];
        Ok(vec![Group { topic: Topic::Device, items }])
    }

    async fn channel(&self, channel: ChannelId) -> Result<Vec<Group>, Error> {
        let span = |from, always| Span { from, to: 1440, always, motion: true, sensor: false };
        let mut week: [Vec<Span>; 7] = std::array::from_fn(|_| vec![span(0, true)]);
        week[6] = vec![span(600, false)];
        match channel.0 {
            0 => std::future::pending().await,
            5 => Err(Error::Timeout("test")),
            4 => {
                let value = Value::Text(NAME.lock().unwrap().clone());
                let edit = Some(Edit::Text(8));
                let items = vec![Item { field: Field::Name, value, edit }];
                Ok(vec![Group { topic: Topic::Camera, items }])
            }
            _ => Ok(vec![Group {
                topic: Topic::Recordings,
                items: vec![(Field::Schedule, Value::Week(Box::new(week))).into()],
            }]),
        }
    }

    async fn change(&self, change: &Change, keep: &Keep<'_>) -> Result<Changed, Error> {
        let Value::Text(name) = &change.to else { panic!() };
        assert_eq!((change.channel, change.topic), (Some(ChannelId(4)), Topic::Camera));
        if name == "bad" {
            return Err(Error::Ignored);
        }
        keep("Names", b"old").map_err(Error::NotKept)?;
        *NAME.lock().unwrap() = name.clone();
        Ok(Changed::Now)
    }

    fn restarts(&self) -> bool {
        true
    }

    async fn restart(&self) -> Result<(), Error> {
        RESTARTS.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn copies(&self) -> bool {
        true
    }

    /// Only of the name of camera 4.
    async fn copy(&self) -> Result<Vec<u8>, Error> {
        Ok(NAME.lock().unwrap().clone().into_bytes())
    }

    async fn compare(&self, copy: &[u8]) -> Result<Vec<nvr_device::Part>, Error> {
        let copy = String::from_utf8(copy.to_vec()).map_err(|_| Error::WrongCopy)?;
        if copy == *NAME.lock().unwrap() {
            return Ok(vec![]);
        }
        let (topic, channel) = (Some(Topic::Camera), Some(ChannelId(3)));
        Ok(vec![nvr_device::Part { id: "Names".into(), topic, channel, differences: 1 }])
    }

    async fn put_back(
        &self,
        copy: &[u8],
        parts: &[String],
        keep: &Keep<'_>,
    ) -> Result<Vec<(String, Result<Changed, Error>)>, Error> {
        assert_eq!(parts, ["Names"]);
        keep("Names", NAME.lock().unwrap().as_bytes()).map_err(Error::NotKept)?;
        *NAME.lock().unwrap() = String::from_utf8(copy.to_vec()).unwrap();
        Ok(vec![("Names".into(), Ok(Changed::Now))])
    }
}

/// Motion in camera 4, and no video in 1.
struct FakeEvents(Vec<(u16, EventKind)>);

#[async_trait::async_trait]
impl Events for FakeDevice {
    async fn open(&self) -> Result<Box<dyn EventStream>, Error> {
        Ok(Box::new(FakeEvents(vec![(1, EventKind::VideoLost), (4, EventKind::Motion)])))
    }
}

#[async_trait::async_trait]
impl EventStream for FakeEvents {
    async fn next(&mut self) -> Result<Option<Event>, Error> {
        match self.0.pop() {
            Some((i, kind)) => {
                let at = nvr_device::DateTime {
                    year: 2026,
                    month: 1,
                    day: 2,
                    hour: 12,
                    minute: 30,
                    second: 0,
                };
                let (channel, at) = (Some(ChannelId(i)), Some(at));
                Ok(Some(Event { channel, kind, active: true, at }))
            }
            None => std::future::pending().await,
        }
    }
}

#[async_trait::async_trait]
impl Driver for FakeDriver {
    fn id(&self) -> &'static str {
        "fake"
    }

    fn name(&self) -> &'static str {
        "Fake brand"
    }

    fn cloud(&self) -> Option<&'static str> {
        Some("Fake")
    }

    fn parse_qr(&self, text: &str) -> Option<nvr_device::QrDevice> {
        let (serial, password) = text.strip_prefix("fake:")?.split_once(':')?;
        let credentials = Credentials { username: "operator".into(), password: password.into() };
        let credentials = (password != "none").then_some(credentials);
        Some(nvr_device::QrDevice { serial: serial.into(), credentials })
    }

    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<dyn Device>, Error> {
        match endpoint.credentials.password.as_str() {
            "slow" => std::future::pending().await,
            "right" => {
                // Only the last one tells that it moves, and the others nothing.
                let channel = |i| Channel {
                    id: ChannelId(i),
                    name: format!("Cam {i}"),
                    model: (i == 5).then(|| "Dome".into()),
                    moves: (i == 5).then_some(true),
                    presets: if i == 5 { vec![1, 4] } else { vec![] },
                };
                let channels = (0..6).map(channel).collect();
                Ok(Arc::new(FakeDevice(DeviceInfo {
                    model: "".into(),
                    channels,
                    cloud_id: None,
                    cloud_via: None,
                })))
            }
            _ => Err(Error::Auth),
        }
    }

    async fn discover(&self, found: &(dyn Fn(Found) + Send + Sync)) -> Result<(), Error> {
        found(Found { name: "Garage".into(), host: "10.0.0.1".into(), port: Some(8000) });
        found(Found { name: "".into(), host: "10.0.0.3".into(), port: None });
        tokio::time::sleep(Duration::from_millis(100)).await;
        Err(Error::Timeout("the end"))
    }
}

/// One whose cloud wants an account.
struct AccountDriver;

#[async_trait::async_trait]
impl Driver for AccountDriver {
    fn id(&self) -> &'static str {
        "account"
    }

    fn name(&self) -> &'static str {
        "Account brand"
    }

    fn cloud(&self) -> Option<&'static str> {
        Some("Account")
    }

    fn cloud_by_account(&self) -> bool {
        true
    }

    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<dyn Device>, Error> {
        assert!(endpoint.cloud.is_none());
        let account = endpoint.account.clone().expect("only used with one");
        assert_eq!(account.credentials.username, "me@example.com");
        assert_eq!(account.credentials.password, "right");
        if endpoint.host.is_empty() {
            assert_eq!(endpoint.credentials.password, "", "not for anyone");
            return FakeDriver
                .connect(&Endpoint { credentials: account.credentials, ..endpoint.clone() })
                .await;
        }
        assert_eq!((&*account.country, &*account.camera), ("BR", "Garage"));
        FakeDriver.connect(endpoint).await
    }
}

/// A second protocol, to test choosing one for manually entered devices.
struct OtherDriver;

#[async_trait::async_trait]
impl Driver for OtherDriver {
    fn id(&self) -> &'static str {
        "other"
    }

    fn name(&self) -> &'static str {
        "Other brand"
    }

    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<dyn Device>, Error> {
        Driver::connect(&FakeDriver, endpoint).await
    }
}

#[derive(Default)]
struct FakeVault {
    broken: bool,
    entries: Mutex<HashMap<String, String>>,
}

impl FakeVault {
    fn open(&self) -> Result<std::sync::MutexGuard<'_, HashMap<String, String>>, String> {
        if self.broken { Err("locked".into()) } else { Ok(self.entries.lock().unwrap()) }
    }
}

impl Secrets for FakeVault {
    fn get(&self, id: &str) -> Result<Option<String>, String> {
        Ok(self.open()?.get(id).cloned())
    }
    fn set(&self, id: &str, secret: &str) -> Result<(), String> {
        self.open()?.insert(id.into(), secret.into());
        Ok(())
    }
    fn delete(&self, id: &str) -> Result<(), String> {
        self.open()?.remove(id);
        Ok(())
    }
}

fn start(rt: &tokio::runtime::Runtime, file: &Path, vault: &Arc<FakeVault>) -> Main {
    start_with_drivers(rt, file, vault, vec![Arc::new(FakeDriver)])
}

fn start_with_drivers(
    rt: &tokio::runtime::Runtime,
    file: &Path,
    vault: &Arc<FakeVault>,
    drivers: Vec<Arc<dyn Driver>>,
) -> Main {
    let window = Main::new().unwrap();
    window.window().set_size(slint::LogicalSize::new(1280.0, 720.0));
    let dirty = Arc::new(AtomicBool::new(false));
    let player = Player::new(rt.handle().clone(), dirty, &window);
    let platform = Platform {
        runtime: rt.handle().clone(),
        drivers,
        registry: file.into(),
        secrets: vault.clone(),
        search_permit: None,
        save_picture: Arc::new(|_, _| Err("no pictures here".into())),
        videos: nvr_core::Videos {
            folder: std::env::temp_dir(),
            keep: Arc::new(|_, _| Err("no videos here".into())),
        },
        camera: Some(Arc::new(FakeCamera)),
        full_screen: None,
        keep_awake: None,
    };
    let player = Rc::new(RefCell::new(player));
    crate::connect_viewer(&window, &player, platform.save_picture.clone());
    Devices::new(platform, &window, player);
    window
}

async fn until(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..200 {
        if condition() {
            return;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        slint::Timer::single_shot(Duration::from_millis(10), move || {
            let _ = tx.send(());
        });
        let _ = rx.await;
    }
    panic!("waited too long for: {what}");
}

fn type_password(window: &Main, password: &str) {
    let form = window.get_form();
    window.set_form(Form { password: password.into(), password_edited: true, ..form });
}

fn zoom(w: &Main) {
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
    use slint::platform::{PointerEventButton, WindowEvent};
    let view = ElementQuery::from_root(w)
        .match_accessible_role(AccessibleRole::Image)
        .find_all()
        .into_iter()
        .find(|e| e.accessible_value().is_some())
        .unwrap();
    let level = |v: &ElementHandle| v.accessible_value().unwrap().parse::<f32>().unwrap();
    let (at, size) = (view.absolute_position(), view.size());
    let position = slint::LogicalPosition::new(at.x + size.width / 4.0, at.y + size.height / 4.0);
    let send = |event| w.window().dispatch_event(event);
    assert_eq!(level(&view), 1.0);
    send(WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: 120.0 });
    assert!(level(&view) > 1.5, "{}", level(&view));
    let double_click = || {
        for _ in 0..2 {
            let button = PointerEventButton::Left;
            send(WindowEvent::PointerPressed { position, button });
            send(WindowEvent::PointerReleased { position, button });
        }
    };
    double_click();
    assert_eq!(level(&view), 1.0);
    double_click();
    assert_eq!(level(&view), 3.0);
}

/// The same sections with a lot of room and with little, from the size of the window.
async fn sections(w: &Main) {
    use i_slint_backend_testing::ElementHandle;
    // Not the words in them.
    let count = |label: &str| {
        let button = |e: &ElementHandle| {
            e.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button)
        };
        ElementHandle::find_by_accessible_label(w, label).filter(button).count()
    };
    let press = |label: &str| {
        let found = ElementHandle::find_by_accessible_label(w, label).next();
        found.unwrap().invoke_accessible_default_action();
    };
    let size = |width: f32, height: f32| {
        w.window().set_size(slint::LogicalSize::new(width, height));
    };
    for (width, height, wide) in
        [(1280., 720., true), (1024., 768., true), (400., 850., false), (850., 400., false)]
    {
        size(width, height);
        // Only the rail goes to the devices.
        until("the layout", || (count("Devices") == 1) == wide).await;
        for label in ["Live", "Recordings", "Channels", "Settings", "Full screen"] {
            assert_eq!(count(label), 1, "{label} at {width}x{height}");
        }
        press("Channels");
        assert!(w.get_section() == Section::Channels);
        press("Recordings");
        assert!(w.get_section() == Section::Recordings && w.get_enlarged() < 0);
        until("the cameras to choose", || count("Recordings of Cam 2") == 1).await;
        press("Recordings of Cam 2");
        assert_eq!(w.get_focused().name, "Cam 2");
        until("its recordings", || count("Previous month") == 1).await;
        // The settings of the app, and back to where it was.
        press("Settings");
        assert!(w.get_page() == Page::Settings);
        assert!(w.invoke_back_key() && w.get_page() == Page::Viewer);
        assert!(w.get_section() == Section::Recordings);
        until("the section", || count("Live") == 1).await;
        press("Live");
        assert!(w.get_section() == Section::Live && w.get_enlarged() >= 0);
        until("what acts on the camera", || count("Take a picture") == 1).await;
        // Once more, for all the cameras.
        until("the section again", || count("Live") == 1).await;
        press("Live");
        assert!(w.get_enlarged() < 0);
    }
    size(1280., 720.);
    until("the layout", || count("Devices") == 1).await;
}

/// Reorders the cameras with the mouse, and puts them back.
async fn drags(w: &Main) {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    let names = || w.get_tiles().iter().map(|t| t.name.to_string()).collect::<Vec<_>>();
    let order = || w.get_channels().iter().map(|c| c.name.to_string()).collect::<Vec<_>>();
    let button = PointerEventButton::Left;
    let send = |event| w.window().dispatch_event(event);
    let drag = |from: slint::LogicalPosition, to: slint::LogicalPosition| {
        send(WindowEvent::PointerMoved { position: from });
        send(WindowEvent::PointerPressed { position: from, button });
        for part in [0.3, 0.7, 1.0] {
            let x = from.x + (to.x - from.x) * part;
            let y = from.y + (to.y - from.y) * part;
            send(WindowEvent::PointerMoved { position: slint::LogicalPosition::new(x, y) });
        }
        send(WindowEvent::PointerReleased { position: to, button });
    };
    let middle = |label: &str| {
        let found = ElementHandle::find_by_accessible_label(w, label).next().unwrap();
        let (at, size) = (found.absolute_position(), found.size());
        slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0)
    };
    // In the list, by the handle at the left of the row.
    let start = order();
    let section = w.get_section();
    w.set_section(Section::Channels);
    until("the list", || {
        ElementHandle::find_by_accessible_label(w, "Settings of Cam 0").next().is_some()
    })
    .await;
    let panel = w.window().size().width as f32 - 360.0;
    let handle = |name: &str, down: f32| {
        let y = middle(&format!("Settings of {name}")).y + down;
        slint::LogicalPosition::new(panel + 24.0, y)
    };
    drag(handle(&start[0], 0.0), handle(&start[2], 12.0));
    let moved = [&start[1], &start[2], &start[0]];
    assert_eq!(order().iter().take(3).collect::<Vec<_>>(), moved);
    until("the new order", || {
        middle(&format!("Settings of {}", start[0])).y
            > middle(&format!("Settings of {}", start[2])).y
    })
    .await;
    drag(handle(&start[0], 0.0), handle(&start[1], -12.0));
    assert_eq!(order(), start);
    w.set_section(Section::Live);
    // On screen, the picture itself. It is not enlarged by that.
    let start = names();
    until("the pictures", || middle(&start[0]).x < middle(&start[1]).x).await;
    drag(middle(&start[0]), middle(&start[1]));
    assert_eq!(names()[..2], [start[1].clone(), start[0].clone()]);
    assert!(w.get_enlarged() < 0);
    until("the new places", || middle(&start[1]).x < middle(&start[0]).x).await;
    drag(middle(&start[0]), middle(&start[1]));
    assert_eq!(names(), start);
    w.set_section(section);
}

/// The keys work with the panel open, and after closing it.
async fn keys(w: &Main) {
    use slint::platform::{Key, WindowEvent};
    let send = |event| w.window().dispatch_event(event);
    let press = |key: Key| {
        let text = slint::SharedString::from(key);
        send(WindowEvent::KeyPressed { text: text.clone() });
        send(WindowEvent::KeyReleased { text });
    };
    send(WindowEvent::WindowActiveChanged(true));
    for closing in [Key::F11, Key::Escape] {
        w.set_section(Section::Channels);
        // Moves the focus into the panel.
        press(Key::Tab);
        press(closing);
        assert!(w.get_section() == Section::Live);
        // Lets the change handlers run.
        tokio::task::yield_now().await;
        until("keys", || {
            let page = w.get_page_number();
            press(if page == 0 { Key::RightArrow } else { Key::LeftArrow });
            w.get_page_number() != page
        })
        .await;
        if w.get_immersive() {
            press(Key::F11);
        }
        assert!(!w.get_immersive());
    }
    w.set_section(Section::Channels);
    press(Key::F11);
    assert!(w.get_immersive() && w.get_section() == Section::Live);
    // The arrow goes back to all the cameras, still in full screen.
    let arrow = || {
        i_slint_backend_testing::ElementHandle::find_by_accessible_label(w, "Back to all cameras")
            .next()
    };
    assert!(arrow().is_none());
    w.invoke_select(0);
    until("arrow", || arrow().is_some()).await;
    arrow().unwrap().invoke_accessible_default_action();
    assert!(w.get_enlarged() < 0 && w.get_immersive());
    press(Key::F11);
    assert!(!w.get_immersive());
}

/// With "Cam 5" enlarged. Leaves it so.
async fn motors(w: &Main) {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    let find = |label: &str| ElementHandle::find_by_accessible_label(w, label).next();
    let press = |label: &str| find(label).unwrap().invoke_accessible_default_action();
    let done = || MOVES.lock().unwrap().clone();

    assert!(w.get_can_move() && !w.get_moving());
    assert!(find("Move camera up").is_none());
    press("Move the camera");
    until("buttons", || find("Move camera up").is_some()).await;
    assert!(find("Focus nearer").is_none(), "nobody said it has one");
    press("Go to position 4");
    until("position", || done() == [(5, PtzAction::GoTo(4))]).await;

    // Moves while the button is held.
    let up = find("Move camera up").unwrap();
    let (at, size) = (up.absolute_position(), up.size());
    let position = slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
    let button = PointerEventButton::Left;
    let hold = || w.window().dispatch_event(WindowEvent::PointerPressed { position, button });
    let release = || w.window().dispatch_event(WindowEvent::PointerReleased { position, button });
    hold();
    until("start", || done().last() == Some(&(5, PtzAction::Start(Move::Up, 5)))).await;
    release();
    until("stop", || done().last() == Some(&(5, PtzAction::Stop(Move::Up)))).await;
    assert_eq!(done().len(), 3);

    // Another camera takes the place of the one moving.
    hold();
    until("start", || done().len() == 4).await;
    w.invoke_step(false);
    until("stop", || done().last() == Some(&(5, PtzAction::Stop(Move::Up)))).await;
    release();
    assert!(!w.get_can_move(), "nobody knows, so there are no buttons");
    until("no buttons", || find("Move camera up").is_none()).await;
    assert!(find("Move the camera").is_none());
    // Until the user says so.
    w.invoke_configure(3);
    assert!(w.get_configuring() && w.get_setup().model.is_empty() && !w.get_setup().moves);
    w.invoke_change_setup(Setup { moves: true, ..w.get_setup() });
    assert!(w.get_can_move() && !w.get_has_focus());
    assert!(w.get_moving(), "the controls open at once");
    w.invoke_change_setup(Setup { focus: true, ..w.get_setup() });
    until("focus button", || find("Focus nearer").is_some()).await;
    press("Focus nearer");
    until("focus", || done().last() == Some(&(3, PtzAction::Stop(Move::FocusNear)))).await;
    assert!(find("Move up and left").is_none());
    w.invoke_change_setup(Setup { diagonals: 2, ..w.get_setup() });
    until("diagonals", || find("Move up and left").is_some()).await;
    press("Move up and left");
    until("turns", || done().last() == Some(&(3, PtzAction::Stop(Move::Up)))).await;
    assert_eq!(done()[7], (3, PtzAction::Start(Move::Left, 5)));

    // The settings of a model are for all its cameras.
    w.invoke_set_model("Dome".into());
    assert!(!w.get_setup().own && w.get_has_focus(), "a new model starts like the camera");
    w.invoke_change_setup(Setup { zoom: true, ..w.get_setup() });
    w.invoke_configure(5);
    assert!(w.get_setup().model == "Dome" && w.get_setup().zoom && w.get_setup().focus);
    assert_eq!(w.get_models().iter().collect::<Vec<_>>(), ["No model", "Dome"]);
    assert_eq!(w.get_setup().model_index, 1);
    w.invoke_set_own(true);
    w.invoke_change_setup(Setup { zoom: false, ..w.get_setup() });
    w.invoke_configure(3);
    assert!(w.get_setup().zoom, "the other was told to be different");
    assert!(w.invoke_back_key() && !w.get_configuring());
    w.invoke_step(true);
    assert_eq!((w.get_focused().name.as_str(), done().len()), ("Cam 5", 10));
    assert!(w.get_moving(), "each camera remembers whether its controls are open");
}

async fn details(w: &Main) {
    let value = || w.get_details().row_data(0)?.rows.row_data(0).map(|r| r.value);
    assert!(!w.get_weak_password());
    w.set_section(Section::Channels);
    w.invoke_open_details();
    until("device", || !w.get_reading_details()).await;
    assert_eq!(value().unwrap(), "1 d 1 h");
    assert!(
        w.invoke_back_key() && !w.get_showing_details() && w.get_section() == Section::Channels
    );
    // An answer that comes late must not show up in the place of another.
    w.invoke_configure(0);
    assert!(w.get_reading_details() && value().is_none());
    w.invoke_configure(3);
    until("camera", || !w.get_reading_details()).await;
    assert_eq!(value().unwrap(), "Sun–Fri: 00:00–24:00 always\nSat: 10:00–24:00 on motion");
    w.invoke_configure(5);
    until("problem", || !w.get_reading_details()).await;
    assert!(value().is_none());
    assert_eq!(w.get_details_problem(), "The device takes too long to answer");
    w.set_section(Section::Live);
}

/// Changes the name of a camera in the device.
async fn changes(w: &Main, dir: &Path) {
    use i_slint_backend_testing::ElementHandle;
    let find = |label: &str| ElementHandle::find_by_accessible_label(w, label).next();
    let press = |label: &str| find(label).unwrap().invoke_accessible_default_action();
    let changes = w.global::<Changes>();
    let finished = || !changes.get_saving() && !w.get_reading_details();
    *NAME.lock().unwrap() = "Cam 4".into();
    w.set_section(Section::Channels);
    w.invoke_configure(4);
    until("the pencil", || find("Change Name").is_some()).await;
    press("Change Name");
    until("the editor", || find("Change on the device").is_some()).await;
    let button = || find("Change on the device").unwrap();
    assert_eq!(button().accessible_enabled(), Some(false), "nothing to change yet");
    find("Name").unwrap().set_accessible_value("Too long a name");
    press("Change on the device");
    assert!(!changes.get_saving());
    // Neither does the device get it if the screen lets it through.
    changes.invoke_save(0, 0, "Too long a name".into(), 0);
    changes.invoke_save(0, 1, "x".into(), 0);
    changes.invoke_save(-1, 0, "x".into(), 0);
    assert!(!changes.get_saving());

    changes.invoke_save(0, 0, "bad".into(), 0);
    assert!(changes.get_saving());
    until("the refusal", finished).await;
    assert!(changes.get_problem().contains("now has something else"));
    assert_eq!(w.get_setup().name, "Cam 4");

    changes.invoke_save(0, 0, " Gate ".into(), 0);
    until("the new name", finished).await;
    assert_eq!((changes.get_problem().as_str(), w.get_setup().name.as_str()), ("", "Gate"));
    assert_eq!(w.get_details().row_data(0).unwrap().rows.row_data(0).unwrap().value, "Gate");
    assert!(w.get_channels().iter().any(|c| c.name == "Gate"));
    let copies: Vec<_> = walk(&dir.join("backups"));
    assert_eq!(copies.len(), 1);
    assert_eq!(std::fs::read(&copies[0]).unwrap(), b"old");

    w.set_configuring(false);
    w.invoke_open_details();
    until("the button to restart", || find("Restart the device…").is_some()).await;
    press("Restart the device…");
    until("the question", || find("Restart now").is_some()).await;
    press("Cancel");
    until("no question", || find("Restart now").is_none()).await;
    assert_eq!(RESTARTS.load(Ordering::Relaxed), 0);
    press("Restart the device…");
    until("the question again", || find("Restart now").is_some()).await;
    press("Restart now");
    until("the restart", || w.get_notice().contains("restarting")).await;
    assert_eq!(RESTARTS.load(Ordering::Relaxed), 1);

    // A copy, then another name, and the copy back.
    let copies = w.global::<Copies>();
    press("Put back a copy…");
    until("no copies", || find("There are no copies of this device yet.").is_some()).await;
    press("Cancel");
    press("Save a copy now");
    until("the copy", || w.get_notice().contains("copy of the settings was saved")).await;
    // Changed somewhere else.
    *NAME.lock().unwrap() = "Door".into();
    press("Put back a copy…");
    until("the copy listed", || copies.get_saved().row_count() == 1).await;
    copies.invoke_compare(0);
    until("what differs", || !copies.get_comparing()).await;
    let parts = copies.get_parts();
    assert_eq!(parts.row_count(), 1, "{}", copies.get_text());
    assert_eq!(parts.row_data(0).unwrap().text, "Camera, camera 4 (values that change: 1)");
    copies.invoke_choose(0, false);
    copies.invoke_put_back();
    assert!(!changes.get_saving(), "nothing chosen");
    copies.invoke_choose(0, true);
    press("Put back the chosen parts");
    until("put back", || w.get_notice() == "The copy was put back.").await;
    assert_eq!(*NAME.lock().unwrap(), "Gate");
    copies.invoke_compare(0);
    until("compared again", || !copies.get_comparing() && copies.get_text() != "").await;
    assert_eq!(copies.get_parts().row_count(), 0);
    assert_eq!(copies.get_text(), "The device already has all that is in this copy.");
    // Before the change, and before putting the copy back, besides the copy itself.
    assert_eq!(walk(&dir.join("backups")).len(), 3);

    // The same name, as text.
    let raw = w.global::<crate::Raw>();
    press("Advanced settings…");
    until("the names", || raw.get_names().row_count() == 1).await;
    raw.invoke_choose(0);
    until("the text", || raw.get_text() == "\"Gate\"").await;
    raw.set_text("Gate".into());
    press("Check the changes");
    assert!(raw.get_problem().contains("same kind"), "{}", raw.get_problem());
    assert!(!raw.get_checked());
    raw.set_text("\"Yard\"".into());
    // After the message shows, the test no longer finds the buttons by name.
    raw.invoke_check();
    assert_eq!(raw.get_changes().row_data(0).unwrap(), ".: \"Gate\" → \"Yard\"");
    raw.invoke_write();
    until("written", || w.get_notice() == "Changed on the device.").await;
    assert_eq!(*NAME.lock().unwrap(), "Yard");
    until("read again", || !raw.get_reading() && raw.get_text() == "\"Yard\"").await;
    assert_eq!(walk(&dir.join("backups")).len(), 4);
    raw.set_text("\"Other\"".into());
    raw.invoke_undo();
    assert_eq!(raw.get_text(), "\"Yard\"");
    press("Back to the list");
    assert!(!raw.get_showing());
    w.set_showing_details(false);
    w.set_section(Section::Live);
    w.set_notice("".into());
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let entries = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    entries.flat_map(|p| if p.is_dir() { walk(&p) } else { vec![p] }).collect()
}

/// Camera 1 is hidden, and 4 is in the second page. Leaves all the cameras on screen.
async fn alarms(w: &Main) {
    use i_slint_backend_testing::ElementHandle;
    let find = |label: &str| ElementHandle::find_by_accessible_label(w, label).next();
    until("events", || w.get_unseen_alarms()).await;
    until("the bell", || find("New events").is_some()).await;
    find("New events").unwrap().invoke_accessible_default_action();
    until("list", || find("Cam 4 Motion").is_some()).await;
    until("seen", || w.get_section() == Section::Events && !w.get_unseen_alarms()).await;
    assert_eq!(w.get_alarms().row_count(), 1, "the other camera is hidden");
    assert_eq!(w.get_alarm_problem(), "");
    find("Cam 4 Motion").unwrap().invoke_accessible_default_action();
    let focused = w.get_focused();
    assert_eq!((focused.name.as_str(), focused.alarm.as_str()), ("Cam 4", "Motion"));
    // What was recorded then, from a little before.
    let recordings = w.global::<crate::Recordings>();
    until("the recording", || recordings.get_replaying()).await;
    assert_eq!(recordings.get_clock(), "12:29:55");
    assert_eq!(recordings.get_track().row_count(), 2);
    assert!(recordings.get_now() < 0.0, "no day chosen in the calendar");
    // Or the camera as it is now.
    w.set_section(Section::Events);
    until("the live button", || find("See the camera live").is_some()).await;
    find("See the camera live").unwrap().invoke_accessible_default_action();
    until("live", || !recordings.get_replaying()).await;
    w.set_section(Section::Events);
    assert!(w.invoke_back_key() && w.get_section() == Section::Live);
    w.invoke_select(-1);
    assert_eq!(w.get_tiles().row_data(0).unwrap().alarm, "Motion");
    w.invoke_step(false);
    assert!(w.get_tiles().iter().all(|t| t.alarm.is_empty()));
}

/// Of camera 4.
async fn recordings(w: &Main) {
    use i_slint_backend_testing::ElementHandle;
    let find = |label: &str| ElementHandle::find_by_accessible_label(w, label).next();
    let recordings = w.global::<crate::Recordings>();
    // By its place in the device.
    w.invoke_open_camera(4);
    assert!(w.get_enlarged() >= 0);
    until("the button", || find("Recordings").is_some()).await;
    find("Recordings").unwrap().invoke_accessible_default_action();
    assert!(w.get_section() == Section::Recordings);
    let today = chrono::Local::now().date_naive();
    let today = chrono::Datelike::day(&today) as i32;
    until("today", || recordings.get_day() == today).await;
    until("the files of today", || !recordings.get_reading()).await;
    until("the marks", || recordings.get_recorded().row_count() > 0).await;
    assert!(recordings.get_recorded().row_data(1).unwrap(), "the 2nd");
    assert!(!recordings.get_recorded().row_data(0).unwrap());
    assert!(!recordings.get_can_next());
    find("Previous month").unwrap().invoke_accessible_default_action();
    assert!(recordings.get_can_next());
    until("the marks again", || recordings.get_recorded().row_count() > 0).await;
    find("2").unwrap().invoke_accessible_default_action();
    until("the files", || !recordings.get_reading()).await;
    let files = recordings.get_files();
    assert_eq!(files.row_count(), 2, "{}", recordings.get_problem());
    assert_eq!(files.row_data(1).unwrap().when, "12:00:00 – 18:00:00");
    assert_eq!(files.row_data(1).unwrap().what, "Motion · 10 MB");
    assert_eq!(recordings.get_spans().row_data(1).unwrap().from, 0.5);
    // A file plays in the place of the live picture.
    find("12:00:00 – 18:00:00 Motion · 10 MB").unwrap().invoke_accessible_default_action();
    assert!(recordings.get_replaying());
    assert_eq!(recordings.get_playing(), 1);
    assert!(recordings.get_same_day());
    recordings.invoke_pause();
    assert!(recordings.get_paused());
    recordings.invoke_faster();
    recordings.invoke_faster();
    assert_eq!(recordings.get_speed(), 4);
    let clock = || format!(" {}", recordings.get_clock());
    recordings.invoke_go(0.625);
    assert!(clock().ends_with(" 14:59:59"), "{}", clock());
    assert!(recordings.get_paused(), "still");
    // Taps in a row add up, and the device is asked once.
    recordings.invoke_skip(-1800);
    recordings.invoke_skip(-1800);
    assert!(clock().ends_with(" 13:59:59"), "{}", clock());
    assert!(recordings.get_track_now() > 0.62, "not yet");
    until("the skip", || recordings.get_track_now() < 0.62).await;
    assert!(clock().ends_with(" 13:59:59"), "{}", clock());
    // The only motion is where this file starts.
    assert!(find("Next motion").is_some());
    recordings.invoke_motion(false);
    assert!(clock().ends_with(" 12:00:00"), "{}", clock());
    // With nothing else on screen, the bar stays for as long as the pointer is over it.
    w.set_immersive(true);
    until("the bar", || find("Full screen").is_none() && find("Play").is_some()).await;
    let play = find("Play").unwrap();
    let (at, size) = (play.absolute_position(), play.size());
    let position = slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
    let button = slint::platform::PointerEventButton::Left;
    let send = |event| w.window().dispatch_event(event);
    send(slint::platform::WindowEvent::PointerMoved { position });
    let (tx, rx) = tokio::sync::oneshot::channel();
    slint::Timer::single_shot(Duration::from_millis(3300), move || {
        let _ = tx.send(());
    });
    rx.await.unwrap();
    for _ in 0..2 {
        let before = recordings.get_paused();
        send(slint::platform::WindowEvent::PointerPressed { position, button });
        send(slint::platform::WindowEvent::PointerReleased { position, button });
        assert_ne!(recordings.get_paused(), before);
    }
    // Away from it, what is over the picture fades out, and comes back with the pointer.
    let aside = |x| slint::platform::WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(x, position.y / 2.0),
    };
    send(aside(position.x));
    assert!(find("Leave full screen").is_some());
    let (tx, rx) = tokio::sync::oneshot::channel();
    slint::Timer::single_shot(Duration::from_millis(3100), move || {
        let _ = tx.send(());
    });
    rx.await.unwrap();
    until("nothing over the picture", || find("Back to all cameras").is_none()).await;
    send(aside(position.x + 5.0));
    until("the buttons again", || find("Back to all cameras").is_some()).await;
    w.set_immersive(false);
    until("the sections", || find("Recordings").is_some()).await;
    // A clip: 30 seconds at first, then to what is shown.
    find("Download a clip").unwrap().invoke_accessible_default_action();
    assert!(recordings.get_cutting());
    recordings.invoke_go(0.75 - 0.125);
    recordings.invoke_cut_here(false);
    let seconds = (recordings.get_cut_to() - recordings.get_cut_from()) * 86_400.0;
    assert!((seconds - 10_814.0).abs() < 2.0, "{seconds}");
    assert!(w.invoke_back_key() && !recordings.get_cutting());
    // The day's timeline: in a file, or else in the next one.
    recordings.invoke_jump(0.1);
    assert_eq!(recordings.get_playing(), 0);
    assert!(clock().contains(" 02:23:"), "{}", clock());
    assert_eq!(recordings.get_speed(), 4, "kept");
    recordings.invoke_jump(0.3);
    assert_eq!(recordings.get_playing(), 1);
    assert!(clock().ends_with(" 12:00:00"), "{}", clock());
    recordings.invoke_skip(7 * 3600);
    let (tx, rx) = tokio::sync::oneshot::channel();
    slint::Timer::single_shot(Duration::from_millis(600), move || {
        let _ = tx.send(());
    });
    rx.await.unwrap();
    assert_eq!(recordings.get_playing(), 1, "the last file of the day");
    // The calendar goes elsewhere, what plays does not.
    find("Previous month").unwrap().invoke_accessible_default_action();
    assert!(recordings.get_now() < 0.0 && recordings.get_track_now() > 0.0);
    assert!(w.invoke_back_key() && w.get_section() == Section::Live);
    assert!(w.invoke_back_key() && !recordings.get_replaying(), "back to live");
    assert_eq!(recordings.get_playing(), -1);
    w.invoke_select(-1);
}

async fn reads_codes(w: &Main) {
    assert!(w.get_can_scan());
    w.invoke_add();
    w.set_form(Form { name: "Gate".into(), ..w.get_form() });
    w.invoke_scan();
    assert_eq!(w.get_page(), Page::Scan);
    until("the camera opens once allowed", || SEEN.lock().unwrap().is_some()).await;
    see(Seen::Picture { side: 2, data: vec![0, 80, 160, 255] });
    until("a picture", || w.get_scan_picture().size().width == 2).await;
    let aim = w.get_scan_hint();
    see(Seen::Text("WIFI:S:home;;".into()));
    until("another kind of code", || w.get_scan_hint() != aim).await;
    assert_eq!(w.get_page(), Page::Scan);

    see(Seen::Text("fake:0123456789abcdef:right".into()));
    until("the form", || w.get_page() == Page::Form).await;
    until("the camera closes", || SEEN.lock().unwrap().is_none()).await;
    let form = w.get_form();
    assert_eq!((form.cloud.as_str(), form.use_cloud), ("0123456789abcdef", true));
    assert_eq!((form.username.as_str(), form.password.as_str()), ("operator", "right"));
    assert_eq!((form.driver.as_str(), form.name.as_str()), ("fake", "Gate"));
    assert!(form.password_edited && !w.get_busy() && w.get_message().is_empty());

    // An old code has the number alone: the user stays, and the password is asked for.
    w.invoke_scan();
    until("the camera again", || SEEN.lock().unwrap().is_some()).await;
    see(Seen::Text("fake:fedcba9876543210:none".into()));
    until("the form again", || w.get_page() == Page::Form).await;
    let form = w.get_form();
    assert_eq!((form.username.as_str(), form.password.as_str()), ("operator", ""));
    assert!(!w.get_message().is_empty());

    // Going back closes the camera and keeps the form.
    w.invoke_scan();
    until("the camera once more", || SEEN.lock().unwrap().is_some()).await;
    assert!(w.invoke_back_key());
    assert_eq!((w.get_page(), w.get_form().cloud.as_str()), (Page::Form, "fedcba9876543210"));
    until("the camera closes on leaving", || SEEN.lock().unwrap().is_none()).await;

    w.invoke_scan();
    until("the camera at last", || SEEN.lock().unwrap().is_some()).await;
    see(Seen::Lost("gone".into()));
    until("the reason", || w.get_scan_hint().contains("gone")).await;
    w.invoke_back();
    w.invoke_back();
    assert_eq!((w.get_page(), w.get_devices().row_count()), (Page::Devices, 0));
}

async fn scenario(rt: &tokio::runtime::Runtime, dir: &Path) {
    let file = dir.join("devices.json");
    let vault = Arc::new(FakeVault::default());
    let w = start(rt, &file, &vault);
    let idle = || !w.get_busy();
    reads_codes(&w).await;

    // A wrong password keeps the form open, editing the device just saved.
    w.invoke_add();
    w.set_form(Form { host: "10.0.0.1:8000".into(), ..w.get_form() });
    type_password(&w, "wrong");
    w.invoke_save(true);
    until("rejection", || idle() && w.get_message() != "").await;
    assert!(w.get_page() == Page::Form);
    type_password(&w, "right");
    w.invoke_save(true);
    until("viewer", || w.get_page() == Page::Viewer).await;
    assert_eq!(w.get_form().password, "", "the password must not linger");
    w.invoke_back();
    assert!(w.get_page() == Page::Devices);
    assert_eq!(w.get_devices().row_count(), 1);
    assert!(!w.invoke_back_key(), "nowhere to go");

    // The language changes at once, and is remembered.
    w.invoke_open_settings();
    assert!(w.get_page() == Page::Settings && w.get_language() == 0);
    w.invoke_set_language(2);
    assert_eq!(w.global::<Texts>().invoke_motion(), "Movimento");
    assert_eq!(start(rt, &file, &vault).get_language(), 2);
    w.invoke_set_language(0);
    assert_eq!(w.global::<Texts>().invoke_motion(), "Motion");
    assert!(w.invoke_back_key() && w.get_page() == Page::Devices);

    // The form for a new device lists those on the network, saved or not.
    w.invoke_add();
    assert!(w.get_searching());
    until("found", || w.get_found().row_count() == 2).await;
    let found: Vec<_> = w.get_found().iter().collect();
    assert!(found[0].known && found[0].address == "10.0.0.1:8000");
    assert!(!found[1].known && found[1].driver == "fake");
    until("end of search", || !w.get_searching()).await;
    assert_ne!(w.get_search_error(), "");
    w.invoke_search();
    assert!(w.get_searching() && w.get_found().row_count() == 0);
    assert_eq!(w.get_search_error(), "");
    w.invoke_back();

    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains("10.0.0.1") && !saved.contains("right"), "{saved}");

    // Another session: the vault has the password, and renaming keeps it.
    let w = start(rt, &file, &vault);
    let id = w.get_devices().row_data(0).unwrap().id;
    w.invoke_edit(id.clone());
    until("form", || w.get_page() == Page::Form).await;
    assert!(w.get_form().has_password && w.get_form().password.is_empty());
    w.set_form(Form { name: "Home".into(), ..w.get_form() });
    w.invoke_save(false);
    until("list", || w.get_page() == Page::Devices).await;
    assert_eq!(w.get_devices().row_data(0).unwrap().name, "Home");

    // The last picture of the device, until they are not wanted or it is removed.
    let previews = dir.join("previews");
    let width = |w: &Main| w.get_devices().row_data(0).unwrap().picture.size().width;
    assert_eq!(width(&w), 0);
    let picture = include_bytes!("../../../media/tests/data/red.mjpeg");
    nvr_core::save_preview(&previews, &id, picture).unwrap();
    let w = start(rt, &file, &vault);
    until("the picture", || width(&w) > 0).await;
    assert!(w.get_previews());
    assert!(w.get_fades() && w.get_awake());
    w.invoke_set_wants_fades(false);
    w.invoke_set_wants_awake(false);
    w.invoke_set_wants_previews(false);
    assert!(!w.get_previews() && width(&w) == 0 && !previews.exists());
    let w = start(rt, &file, &vault);
    assert!(!w.get_previews());
    assert!(!w.get_fades() && !w.get_awake());
    w.invoke_set_wants_awake(true);
    assert!(w.get_awake());
    w.invoke_set_wants_fades(true);
    assert!(w.get_fades());
    w.invoke_set_wants_previews(true);
    nvr_core::save_preview(&previews, &id, picture).unwrap();
    assert_eq!(vault.entries.lock().unwrap()[id.as_str()], "right");
    w.invoke_open(id.clone());
    until("viewer", || w.get_page() == Page::Viewer).await;
    w.invoke_back();

    // Choosing, ordering and paging cameras, which is remembered.
    let names = |w: &Main| w.get_tiles().iter().map(|t| t.name.to_string()).collect::<Vec<_>>();
    w.invoke_open(id.clone());
    until("viewer", || w.get_page() == Page::Viewer).await;
    w.set_section(Section::Channels);
    assert_eq!(w.get_per_page(), 6, "until another size is chosen");
    w.invoke_toggle_channel(1);
    w.invoke_move_channel(5, false);
    w.invoke_set_per_page(4);
    assert_eq!(names(&w), ["Cam 0", "Cam 2", "Cam 3", "Cam 5"]);
    drags(&w).await;
    assert_eq!(names(&w), ["Cam 0", "Cam 2", "Cam 3", "Cam 5"]);
    assert!(
        w.invoke_back_key() && w.get_section() == Section::Live && w.get_page() == Page::Viewer
    );
    sections(&w).await;
    keys(&w).await;
    assert_eq!((names(&w).len(), w.get_page_number()), (4, 0));
    w.invoke_step(true);
    assert_eq!((names(&w), w.get_page_number()), (vec!["Cam 4".to_owned()], 1));
    w.invoke_step(true);
    assert_eq!(w.get_page_number(), 1, "that was the last page");
    // With a camera enlarged, the steps go from one to the next, across pages.
    w.invoke_select(0);
    assert_eq!((w.get_enlarged(), w.get_position()), (0, 4));
    w.invoke_step(false);
    assert_eq!((w.get_enlarged(), w.get_position(), w.get_page_number()), (3, 3, 0));
    assert_eq!(w.get_focused().name, "Cam 5");
    // The others have pages of their own, and the enlarged one stays.
    w.invoke_browse(true);
    assert_eq!((names(&w), w.get_enlarged()), (vec!["Cam 4".to_owned()], 1));
    assert_eq!((w.get_position(), w.get_focused().name.as_str()), (3, "Cam 5"));
    w.invoke_browse(true);
    assert_eq!(w.get_page_number(), 1, "that was the last page");
    w.invoke_browse(false);
    assert_eq!((names(&w).len(), w.get_enlarged(), w.get_page_number()), (4, 3, 0));
    motors(&w).await;
    zoom(&w);
    w.invoke_back();
    assert_eq!(w.get_enlarged(), -1);
    w.invoke_back();

    let w = start(rt, &file, &vault);
    w.invoke_edit(id.clone());
    until("form", || w.get_page() == Page::Form).await;
    w.invoke_save(true);
    until("viewer", || w.get_page() == Page::Viewer).await;
    assert_eq!(names(&w), ["Cam 0", "Cam 2", "Cam 3", "Cam 5"]);
    assert_eq!(w.get_per_page(), 4);
    alarms(&w).await;
    details(&w).await;
    changes(&w, dir).await;
    w.invoke_configure(3);
    assert!(w.get_setup().moves && w.get_setup().model == "Dome" && w.get_setup().zoom);
    w.invoke_back();
    w.invoke_select(3);
    assert!(w.get_moving(), "left open");
    w.invoke_select(0);
    assert!(!w.get_moving() && !w.get_can_move());
    w.invoke_select(-1);
    recordings(&w).await;
    // A single camera is always enlarged, and going back leaves the device.
    for i in [0, 2, 3, 5] {
        w.invoke_toggle_channel(i);
    }
    assert_eq!((w.get_shown(), w.get_enlarged()), (1, 0));
    w.invoke_select(-1);
    assert_eq!(w.get_enlarged(), 0);
    // To the list at once, whatever is open.
    w.set_section(Section::Channels);
    w.invoke_leave();
    assert!(w.get_page() == Page::Devices && w.get_section() == Section::Live);

    // Without a vault the password is asked for, and lasts for the session.
    let broken = Arc::new(FakeVault { broken: true, ..Default::default() });
    let b = start(rt, &file, &broken);
    b.invoke_open(id.clone());
    until("form", || b.get_page() == Page::Form).await;
    type_password(&b, "right");
    for _ in 0..2 {
        if b.get_page() == Page::Form {
            b.invoke_save(true);
        } else {
            b.invoke_open(id.clone());
        }
        until("viewer", || b.get_page() == Page::Viewer).await;
        b.invoke_back();
    }

    // Going back gives up a connection that hangs.
    vault.set(&id, "slow").unwrap();
    let w = start(rt, &file, &vault);
    w.invoke_open(id.clone());
    until("busy", || w.get_busy()).await;
    w.invoke_back();
    assert!(!w.get_busy() && w.get_page() == Page::Devices);

    w.invoke_edit(id.clone());
    until("form", || w.get_page() == Page::Form).await;
    w.invoke_remove();
    until("vault entry gone", || vault.entries.lock().unwrap().is_empty()).await;
    assert_eq!(w.get_devices().row_count(), 0);
    assert_eq!(walk(&previews).len(), 0);

    // A file that cannot be read is reported and never overwritten.
    std::fs::write(&file, "{oops").unwrap();
    let w = start(rt, &file, &vault);
    assert_ne!(w.get_message(), "");
    w.invoke_add();
    w.set_form(Form { host: "10.0.0.2".into(), ..w.get_form() });
    w.invoke_save(false);
    until("error", || w.get_message() != "").await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{oops");
}

/// Channels of two devices as if they were of one, with the same screens.
async fn views(rt: &tokio::runtime::Runtime, dir: &Path) {
    let file = dir.join("devices.json");
    let vault = Arc::new(FakeVault::default());
    let w = start(rt, &file, &vault);
    for (name, password) in [("Home", "right"), ("Shop", "right")] {
        w.invoke_add();
        let host = format!("{name}.lan").into();
        w.set_form(Form { name: name.into(), host, ..w.get_form() });
        type_password(&w, password);
        w.invoke_save(false);
        until("the list", || w.get_page() == Page::Devices).await;
    }
    let id = |w: &Main, i| w.get_devices().row_data(i).unwrap().id;
    let (home, shop) = (id(&w, 0), id(&w, 1));
    let channels = |w: &Main| w.get_devices().row_data(0).unwrap().channels;
    assert_eq!(channels(&w), 0, "nobody asked yet");

    // The channels of devices never opened are asked for.
    w.set_listing_views(true);
    w.invoke_add();
    assert!(w.get_page() == Page::Form && w.get_form().view);
    let sources = || w.get_sources().iter().collect::<Vec<_>>();
    until("the channels", || sources().len() == 14).await;
    assert!(sources()[0].heading && sources()[0].text == "Home" && sources()[0].note.is_empty());
    // In the order they are chosen. The last one is not wanted after all.
    for row in [8 + 5, 1 + 4, 1, 8, 8] {
        w.invoke_choose_source(row);
    }
    let places = || sources().iter().map(|s| s.place).collect::<Vec<_>>();
    assert_eq!(places(), [0, 3, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 1]);
    w.set_form(Form { name: "Doors".into(), per_page: 4, ..w.get_form() });
    w.invoke_save(true);
    until("the view", || w.get_page() == Page::Viewer).await;
    assert!(w.get_view() && w.get_device_name() == "Doors" && w.get_per_page() == 4);
    let names = |w: &Main| w.get_tiles().iter().map(|t| t.name.to_string()).collect::<Vec<_>>();
    assert_eq!(names(&w), ["Cam 5 · Shop", "Cam 4 · Home", "Cam 0 · Home"]);

    // Events and recordings come from each one. Nobody asks for pictures in tests.
    until("events", || w.get_alarms().row_count() > 0).await;
    assert_eq!(w.get_alarms().row_count(), 1, "the other cameras are not here");
    assert_eq!(w.get_alarms().row_data(0).unwrap().name, "Cam 4 · Home");
    w.invoke_select(0);
    until("what the camera told", || w.get_can_move()).await;
    w.invoke_open_camera(1);
    let find = |label: &str| {
        i_slint_backend_testing::ElementHandle::find_by_accessible_label(&w, label).next()
    };
    until("the button", || find("Recordings").is_some()).await;
    find("Recordings").unwrap().invoke_accessible_default_action();
    let recordings = w.global::<crate::Recordings>();
    until("the recorded days", || recordings.get_recorded().row_count() > 0).await;
    w.set_section(Section::Channels);
    // What is chosen for a camera is for its device.
    w.invoke_configure(1);
    w.invoke_set_model("Bullet".into());
    w.invoke_move_channel(2, false);
    let order = ["Cam 5 · Shop", "Cam 0 · Home", "Cam 4 · Home"];
    assert_eq!(names(&w), order);
    w.invoke_select(-1);
    w.invoke_leave();
    assert!(w.get_page() == Page::Devices && w.get_listing_views());
    assert_eq!(channels(&w), 6);
    let entry = w.get_views().row_data(0).unwrap();
    assert_eq!((entry.name.as_str(), entry.note.as_str()), ("Doors", "Channels: 3"));
    w.invoke_open(home.clone());
    until("the device", || w.get_page() == Page::Viewer).await;
    assert!(!w.get_view() && names(&w)[..2] == ["Cam 0", "Cam 1"]);
    w.invoke_configure(4);
    assert_eq!(w.get_setup().model, "Bullet");
    w.invoke_leave();

    // Without one of the devices, its place is vacant and the others stay where they are.
    w.invoke_edit(shop);
    until("the form", || w.get_page() == Page::Form).await;
    w.invoke_remove();
    until("the list", || w.get_page() == Page::Devices).await;
    assert_eq!(w.get_views().row_data(0).unwrap().note, "Channels: 2 · vacant: 1");
    let w = start(rt, &file, &vault);
    let view = w.get_views().row_data(0).unwrap().id;
    w.invoke_open(view.clone());
    until("the view again", || w.get_page() == Page::Viewer).await;
    assert_eq!(names(&w), ["Cam 5", order[1], order[2]]);
    // The same button that tells about a device goes to the form, and back.
    w.invoke_open_details();
    assert!(w.get_page() == Page::Form && w.get_form().name == "Doors");
    assert!(w.invoke_back_key() && w.get_page() == Page::Viewer);
    w.invoke_open_details();
    let sources = || w.get_sources().iter().collect::<Vec<_>>();
    assert_eq!((sources()[0].text.as_str(), sources()[1].text.as_str()), ("Vacant", "Cam 5"));
    assert_eq!((sources()[1].place, sources().len()), (1, 9));
    // The next one takes the vacant place.
    w.invoke_choose_source(2 + 3);
    assert_eq!((sources().len(), sources()[1 + 2].place), (7, 1));
    w.invoke_save(true);
    until("the view once more", || names(&w) == ["Cam 2 · Home", order[1], order[2]]).await;
    w.invoke_open_details();
    w.invoke_remove();
    assert!(w.get_page() == Page::Devices && w.get_views().row_count() == 0);
    assert_eq!((w.get_devices().row_count(), id(&w, 0)), (1, home));
    assert_eq!(vault.entries.lock().unwrap().len(), 1);
}

#[test]
fn manages_devices() {
    i_slint_backend_testing::init_integration_test_with_system_time();
    let dir = tempfile::tempdir().unwrap();
    slint::spawn_local(async move {
        let rt = tokio::runtime::Runtime::new().unwrap();
        scenario(&rt, dir.path()).await;
        views(&rt, &dir.path().join("views")).await;
        chooses_protocol(&rt).await;
        logs_in_to_an_account(&rt).await;
        rt.shutdown_background();
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}

async fn chooses_protocol(rt: &tokio::runtime::Runtime) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("devices.json");
    let vault = Arc::new(FakeVault::default());
    let w =
        start_with_drivers(rt, &file, &vault, vec![Arc::new(FakeDriver), Arc::new(OtherDriver)]);
    let ids: Vec<_> = w.get_driver_ids().iter().map(|s| s.to_string()).collect();
    assert_eq!(ids, ["fake", "other"]);
    let labels: Vec<_> = w.get_driver_labels().iter().map(|s| s.to_string()).collect();
    assert_eq!(labels, ["Fake brand", "Other brand"]);
    w.invoke_add();
    assert_eq!(w.get_page(), Page::Form);
    assert_eq!(w.get_form().driver, "fake");
    w.invoke_choose_driver("other".into());
    assert_eq!((w.get_driver_choice(), w.get_form().driver.as_str()), (1, "other"));
    w.set_form(Form {
        host: "10.0.0.9".into(),
        password: "right".into(),
        password_edited: true,
        // Left from the other driver: this one reaches no cloud.
        use_cloud: true,
        ..w.get_form()
    });
    w.invoke_save(true);
    until("viewer", || w.get_page() == Page::Viewer).await;
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains("\"driver\": \"other\""), "{saved}");
    assert!(!saved.contains("\"use_cloud\": true"), "{saved}");
}

async fn logs_in_to_an_account(rt: &tokio::runtime::Runtime) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("devices.json");
    let vault = Arc::new(FakeVault::default());
    let w =
        start_with_drivers(rt, &file, &vault, vec![Arc::new(FakeDriver), Arc::new(AccountDriver)]);
    assert_eq!(w.get_driver_accounts().iter().collect::<Vec<_>>(), [false, true]);
    w.invoke_add();
    w.invoke_choose_driver("account".into());
    let form = Form {
        account_password: "right".into(),
        account_password_edited: true,
        country: "br".into(),
        use_cloud: true,
        ..w.get_form()
    };
    w.set_form(form.clone());
    w.invoke_save(true);
    until("asks for the email", || !w.get_message().is_empty()).await;
    assert_eq!(w.get_page(), Page::Form);
    w.set_form(Form { cloud: "me@example.com".into(), ..form });
    w.invoke_save(true);
    until("viewer", || w.get_page() == Page::Viewer).await;
    let saved = || std::fs::read_to_string(&file).unwrap();
    let id = w.get_devices().row_data(0).unwrap().id;
    assert!(saved().contains("\"cloud\": \"me@example.com\"") && !saved().contains("right"));
    assert_eq!(*vault.entries.lock().unwrap(), [(account_key(&id), "right".into())].into());

    // As the first ones were saved: with the account as the user, and its password as that of
    // the device.
    w.invoke_leave();
    drop(w);
    std::fs::write(
        &file,
        saved().replace("\"username\": \"admin\"", "\"username\": \"me@example.com\""),
    )
    .unwrap();
    *vault.entries.lock().unwrap() = [(id.to_string(), "right".into())].into();
    let w =
        start_with_drivers(rt, &file, &vault, vec![Arc::new(FakeDriver), Arc::new(AccountDriver)]);
    w.invoke_open(id.clone());
    until("viewer", || w.get_page() == Page::Viewer).await;
    w.invoke_leave();

    // With an address too, which has a login of its own.
    w.invoke_edit(id.clone());
    until("form", || w.get_page() == Page::Form).await;
    let form = w.get_form();
    assert_eq!((form.username.as_str(), form.cloud.as_str()), ("admin", "me@example.com"));
    assert!(form.has_account_password && !form.has_password);
    w.set_form(Form {
        host: "10.0.0.9".into(),
        camera: "Garage".into(),
        password: "wrong".into(),
        password_edited: true,
        ..form
    });
    w.invoke_save(true);
    until("refused", || !w.get_message().is_empty()).await;
    let both = |own: &str| {
        HashMap::from([(id.to_string(), own.to_owned()), (account_key(&id), "right".into())])
    };
    assert_eq!(*vault.entries.lock().unwrap(), both("wrong"));
    w.set_form(Form { password: "right".into(), ..w.get_form() });
    w.invoke_save(true);
    until("viewer", || w.get_page() == Page::Viewer).await;
    assert_eq!(*vault.entries.lock().unwrap(), both("right"));
    assert!(saved().contains("10.0.0.9") && !saved().contains("right"), "{}", saved());
    w.invoke_leave();

    // Nothing typed changes nothing.
    w.invoke_edit(id.clone());
    until("form", || w.get_page() == Page::Form).await;
    assert!(w.get_form().has_password && w.get_form().has_account_password);
    w.invoke_save(true);
    until("viewer", || w.get_page() == Page::Viewer).await;
    assert_eq!(*vault.entries.lock().unwrap(), both("right"));
    w.invoke_leave();

    w.invoke_edit(id);
    until("form", || w.get_page() == Page::Form).await;
    w.invoke_remove();
    until("forgotten", || vault.entries.lock().unwrap().is_empty()).await;
}
