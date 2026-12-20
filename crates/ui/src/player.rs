//! The live pictures of the connected device.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nvr_audio::Speaker;
use nvr_core::{
    Alarm, Alarms, Camera, CameraSetup, Diagonals, Layout, Models, Mover, Problem, page,
};
use nvr_device::{
    Change, Channel, ChannelId, DateTime, Device, Error, EventKind, Field, Group, Move, Recording,
    StreamKind, Topic, Value, VideoCodec,
};
use nvr_media::{FEW_HW_DECODERS, Frame, HwDevice};
use nvr_playback::{LiveView, State};
use slint::wgpu_30::wgpu;
use slint::{ComponentHandle, JoinHandle, Model, ModelRc, VecModel};
use tokio::runtime::Handle;

use crate::video::{Converter, Surface};
use crate::{
    AlarmEntry, Changes, ChannelEntry, Direction, Main, SavePicture, Section, Setup, Texts, Tile,
    details, language, week,
};

/// Asked of the system each time: `Window::is_minimized` is not told, on some, when the
/// window comes back. `None` where the system does not tell, as on Wayland, which stops
/// painting a minimized window instead.
fn minimized(window: &Main) -> Option<bool> {
    #[cfg(not(target_os = "android"))]
    {
        use slint::winit_030::WinitWindowAccessor;
        window.window().with_winit_window(|w| w.is_minimized()).flatten()
    }
    #[cfg(target_os = "android")]
    {
        let _ = window;
        None
    }
}

/// Of movements, as the user sees them.
const SPEEDS: [u8; 3] = [2, 5, 8];
const JPEG_QUALITY: u8 = 92;
/// At most how many cameras are beside the enlarged one. The same as in viewer.slint.
const BESIDE: usize = 6;
/// For the first camera to deliver the picture of the device, before others do.
const PREVIEW_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// A window not painted for so long, though asked to, cannot be seen: some systems tell
/// nobody that it was minimized.
const UNSEEN: std::time::Duration = std::time::Duration::from_secs(3);

pub struct Player {
    rt: Handle,
    hw: Option<Arc<HwDevice>>,
    dirty: Arc<AtomicBool>,
    device: Option<Arc<dyn Device>>,
    layout: Layout,
    /// What each model of camera can do.
    models: Models,
    /// Position in the device's list of the channel whose settings are open.
    configured: usize,
    /// Waits for what the device tells about itself.
    details: Option<JoinHandle<()>>,
    /// What it told, about a channel or else about itself.
    told: Rc<RefCell<(Option<ChannelId>, Vec<Group>)>>,
    /// The schedule being edited.
    week: Rc<RefCell<week::Draft>>,
    /// The new names of channels, as the device only tells them when connecting.
    renamed: HashMap<ChannelId, String>,
    /// Present only while there is a window to draw on.
    gpu: Option<Converter>,

    /// Channels to show, in order, as positions in the device's list.
    shown: Vec<usize>,
    page: usize,
    /// Position in `shown` of the first tile.
    first: usize,
    /// The pictures of the current page.
    tiles: Rc<VecModel<Tile>>,
    /// The low resolution stream of each tile, while it is needed.
    grid: Vec<Option<Watched>>,
    /// Who wants a picture of this device, and since when.
    preview: Option<(std::time::Instant, Grab)>,
    /// The channels of the pictures above.
    paged: Vec<usize>,
    /// The ids of the channels whose main stream came after the smaller one last did.
    confirmed: HashSet<u16>,
    /// Position in `shown` of the enlarged channel.
    enlarged: Option<usize>,
    main: Option<Watched>,
    /// Nothing but pictures: the others are hidden while one is enlarged.
    immersive: bool,
    /// Whether the user wants to hear the enlarged channel.
    sound: bool,
    /// Open only while there is something to hear.
    speaker: Option<Speaker>,
    /// Moves the enlarged channel, once the user wants it.
    mover: Option<Mover>,
    alarms: Option<Alarms>,
    /// The newest alarm the user has seen in the list.
    seen_alarm: u64,
    /// A recording shown in the place of the enlarged channel.
    replay: Option<Replay>,
    /// The window cannot be seen: no video, but alarms go on.
    hidden: bool,
    painted: std::time::Instant,
}

/// A recording being played.
pub struct Replay {
    /// When the day it belongs to starts.
    day: DateTime,
    /// The recordings to play one after the other, and the one playing.
    queue: Vec<Recording>,
    at: usize,
    /// Of the one where the view started.
    base: usize,
    /// Where to start again, after a seek or once the window comes back.
    pub from: DateTime,
    pub paused: bool,
    pub speed: u8,
}

impl Replay {
    /// The first is played from `from`, and the others follow.
    pub fn new(day: DateTime, queue: Vec<Recording>, from: DateTime) -> Self {
        Self { day, queue, at: 0, base: 0, from, paused: false, speed: 1 }
    }

    pub fn recording(&self) -> &Recording {
        &self.queue[self.at]
    }
}

impl Player {
    pub fn new(rt: Handle, dirty: Arc<AtomicBool>, window: &Main) -> Self {
        let hw = HwDevice::open()
            .inspect_err(|e| log::warn!("decoding in software: {e}"))
            .ok()
            .map(Arc::new);
        let tiles = Rc::new(VecModel::default());
        window.set_tiles(ModelRc::from(tiles.clone()));
        let told = Rc::default();
        Self {
            rt,
            hw,
            dirty,
            device: None,
            layout: Layout::default(),
            models: Models::default(),
            configured: 0,
            details: None,
            week: week::attach(window, Rc::clone(&told)),
            told,
            renamed: HashMap::new(),
            gpu: None,
            shown: vec![],
            page: 0,
            first: 0,
            tiles,
            grid: vec![],
            paged: vec![],
            confirmed: HashSet::new(),
            preview: None,
            enlarged: None,
            main: None,
            immersive: false,
            sound: false,
            speaker: None,
            mover: None,
            alarms: None,
            seen_alarm: 0,
            replay: None,
            hidden: false,
            painted: std::time::Instant::now(),
        }
    }

    /// `focus` is the position of a channel to enlarge.
    pub fn open(
        &mut self,
        window: &Main,
        device: Arc<dyn Device>,
        layout: Layout,
        models: Models,
        focus: Option<usize>,
    ) {
        self.models = models;
        let weak = window.as_weak();
        let changed = move || drop(weak.upgrade_in_event_loop(|w| w.invoke_alarms_changed()));
        self.alarms = Alarms::new(device.clone(), changed);
        self.seen_alarm = 0;
        if let Some(alarms) = &mut self.alarms {
            alarms.resume(&self.rt);
        }
        window.set_has_details(device.details().is_some());
        self.device = Some(device);
        self.paged.clear();
        self.confirmed.clear();
        self.preview = None;
        self.renamed.clear();
        self.page = 0;
        self.set_layout(window, layout);
        if let Some(slot) = self.shown.iter().position(|c| Some(*c) == focus) {
            self.enlarge(window, Some(slot));
        }
    }

    /// The same device, with more to tell about its channels.
    pub fn refresh(&mut self, window: &Main, device: Arc<dyn Device>) {
        self.device = Some(device);
        self.show_names(window);
        self.sync_motor(window);
    }

    /// Disconnects from the device.
    pub fn close(&mut self, window: &Main) {
        self.device = None;
        self.preview = None;
        self.alarms = None;
        self.forget_details(window);
        window.set_section(Section::Live);
        self.immersive = false;
        self.set_layout(window, Layout::default());
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// The ids of every channel, shown or not, in the device's order.
    pub fn channel_ids(&self) -> Vec<u16> {
        self.device.iter().flat_map(|d| &d.info().channels).map(|c| c.id.0).collect()
    }

    /// Applies a layout, keeping the enlarged channel if it is still shown.
    pub fn set_layout(&mut self, window: &Main, layout: Layout) {
        let enlarged = self.enlarged.map(|slot| self.shown[slot]);
        let all = layout.arrange(&self.channel_ids());
        self.shown = all.iter().filter(|(_, shown)| *shown).map(|(i, _)| *i).collect();
        self.layout = layout;
        self.list_channels(window);
        self.enlarged = None;
        self.show_page(window, self.page);
        let slot = self.shown.iter().position(|c| Some(*c) == enlarged);
        self.enlarge(window, slot);
    }

    /// Applies a change made to the current layout or models.
    pub fn change(&mut self, window: &Main, layout: Layout, models: Models) {
        self.models = models;
        let cameras = layout.cameras.clone();
        if (Layout { cameras, ..self.layout.clone() }) != layout {
            self.set_layout(window, layout);
        } else {
            // Not worth restarting the streams.
            self.layout = layout;
            self.sync_motor(window);
        }
        self.show_setup(window);
    }

    /// Opens the settings of a channel.
    pub fn configure(&mut self, window: &Main, i: usize) {
        self.configured = i;
        self.show_setup(window);
        window.global::<Changes>().set_problem("".into());
        window.set_configuring(true);
        self.read_details(window, self.channel(i).map(|c| c.id));
    }

    /// Shows what the device tells about itself.
    pub fn open_details(&mut self, window: &Main) {
        window.global::<Changes>().set_problem("".into());
        let details = self.device.as_ref().and_then(|d| d.details());
        window.global::<Changes>().set_can_restart(details.is_some_and(|d| d.restarts()));
        window.set_showing_details(true);
        self.read_details(window, None);
    }

    pub fn device(&self) -> Option<Arc<dyn Device>> {
        self.device.clone()
    }

    /// What to ask of which device, for a change the user made to what is shown.
    pub fn asked(
        &self,
        place: (i32, i32),
        typed: &str,
        chosen: i32,
    ) -> Option<(Arc<dyn Device>, Change)> {
        let told = self.told.borrow();
        let change = details::change(&told.1, told.0, place, typed, chosen, &self.week.borrow())?;
        Some((self.device.clone()?, change))
    }

    /// Shows how things are after trying a change.
    pub fn changed(
        &mut self,
        window: &Main,
        device: &Arc<dyn Device>,
        change: &Change,
        done: bool,
    ) {
        if !self.device.as_ref().is_some_and(|d| Arc::ptr_eq(d, device)) {
            return;
        }
        if let (true, Some(channel), Topic::Camera, Field::Name, Value::Text(name)) =
            (done, change.channel, change.topic, change.field, &change.to)
        {
            self.renamed.insert(channel, name.clone());
            self.show_names(window);
        }
        let open = match change.channel {
            None => window.get_showing_details(),
            Some(id) => {
                window.get_configuring()
                    && self.channel(self.configured).is_some_and(|c| c.id == id)
            }
        };
        if open {
            // The old ones stay on screen until then, so that nothing jumps.
            let old = window.get_details();
            self.read_details(window, change.channel);
            window.set_details(old);
        }
    }

    fn show_names(&mut self, window: &Main) {
        self.list_channels(window);
        for (i, channel) in self.shown[self.first..].iter().enumerate() {
            if let Some(tile) = self.tiles.row_data(i) {
                let (name, ratio) = (self.name(*channel).into(), self.ratio(*channel));
                self.tiles.set_row_data(i, Tile { name, ratio, ..tile });
            }
        }
        if let Some(slot) = self.enlarged {
            let name = self.name(self.shown[slot]).into();
            window.set_focused(Tile { name, ..window.get_focused() });
        }
        self.sync_alarms(window);
        self.show_setup(window);
    }

    fn forget_details(&mut self, window: &Main) {
        self.told.take();
        if let Some(task) = self.details.take() {
            task.abort();
        }
        window.set_details(ModelRc::default());
        window.set_details_problem("".into());
        window.set_reading_details(false);
    }

    /// About a channel, or else the device.
    pub fn read_details(&mut self, window: &Main, channel: Option<ChannelId>) {
        self.forget_details(window);
        let Some(device) = self.device.clone().filter(|d| d.details().is_some()) else { return };
        window.set_reading_details(true);
        let read = self.rt.spawn(async move {
            let details = device.details().ok_or(Error::Unsupported)?;
            match channel {
                Some(channel) => details.channel(channel).await,
                None => details.device().await,
            }
        });
        let (weak, told) = (window.as_weak(), self.told.clone());
        let show = async move {
            let result = read.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())));
            let Some(window) = weak.upgrade() else { return };
            let texts = window.global::<Texts>();
            let now = chrono::Local::now().naive_local();
            match result {
                Ok(groups) => {
                    let new = details::show(&texts, &groups, now);
                    if !details::refresh(&window.get_details(), &new) {
                        window.set_details(new);
                    }
                    let changes = window.global::<Changes>();
                    changes.set_told(changes.get_told().wrapping_add(1));
                    *told.borrow_mut() = (channel, groups);
                }
                Err(e) => {
                    window.set_details(ModelRc::default());
                    window.set_details_problem(language::problem(&texts, &e));
                }
            }
            window.set_reading_details(false);
        };
        self.details = slint::spawn_local(show).ok();
    }

    fn show_setup(&self, window: &Main) {
        let Some(channel) = self.channel(self.configured) else { return };
        let told = channel.model.as_deref();
        let camera = self.camera(channel);
        let setup = self.setup(channel);
        let model = camera.model(told);
        let mut models: Vec<&str> = self.models.keys().map(String::as_str).collect();
        models.extend(told);
        models.sort_unstable();
        models.dedup();
        let model_index = model.and_then(|m| models.iter().position(|o| *o == m));
        let names = std::iter::once(window.global::<Texts>().invoke_no_model())
            .chain(models.into_iter().map(slint::SharedString::from));
        window.set_models(ModelRc::new(VecModel::from_iter(names)));
        window.set_setup(Setup {
            index: self.configured as i32,
            name: self.name(self.configured).into(),
            model: model.unwrap_or_default().into(),
            model_index: model_index.map_or(0, |i| i as i32 + 1),
            own: camera.own.is_some(),
            moves: setup.moves.unwrap_or(false),
            diagonals: match setup.diagonals {
                Diagonals::None => 0,
                Diagonals::Direct => 1,
                Diagonals::Turns => 2,
            },
            zoom: setup.zoom,
            focus: setup.focus,
        });
    }

    /// The id and the model told by the device of the channel whose settings are open.
    pub fn configured(&self) -> Option<(u16, Option<String>)> {
        self.channel(self.configured).map(|c| (c.id.0, c.model.clone()))
    }

    pub fn models(&self) -> &Models {
        &self.models
    }

    fn camera(&self, channel: &Channel) -> Camera {
        self.layout.cameras.get(&channel.id.0).cloned().unwrap_or_default()
    }

    /// What a channel can do: what the user says or else what the device tells. When
    /// nobody knows there are no buttons, as they might do nothing.
    fn setup(&self, channel: &Channel) -> CameraSetup {
        let able = self.device.as_ref().is_some_and(|d| d.ptz().is_some());
        let setup = self.camera(channel).setup(channel.model.as_deref(), &self.models);
        CameraSetup { moves: Some(able && setup.moves.or(channel.moves).unwrap_or(false)), ..setup }
    }

    /// Width over height of the main stream of a channel, or 0 if it was never seen.
    fn ratio(&self, i: usize) -> f32 {
        let shape = self.channel(i).and_then(|c| self.layout.cameras.get(&c.id.0)?.shape);
        shape.map_or(0.0, ratio)
    }

    /// Keeps the shape of the main stream of the enlarged channel, for the smaller one.
    /// Returns whether there is something to save.
    fn learn_shape(&mut self) -> bool {
        let shape = self.main.as_ref().and_then(|m| m.shape);
        let Some(shape) = shape.filter(|_| self.replay.is_none()) else { return false };
        let Some(id) = self.enlarged_channel().map(|c| c.id.0) else { return false };
        self.confirmed.insert(id);
        let known = self.layout.cameras.get(&id).and_then(|c| c.shape);
        if known == Some(shape) {
            return false;
        }
        log::debug!("the picture of channel {id} is {}x{}", shape.0, shape.1);
        self.layout.cameras.entry(id).or_default().shape = Some(shape);
        true
    }

    /// Takes the size of the smaller stream of a picture of this page, which tells if the
    /// camera was replaced. Returns whether there is something to save.
    fn note_small(&mut self, i: usize, size: (u32, u32)) -> bool {
        let Some(id) = self.channel(self.paged[i]).map(|c| c.id.0) else { return false };
        let confirmed = self.confirmed.remove(&id);
        let camera = self.layout.cameras.entry(id).or_default();
        let shape = camera.shape;
        let changed = camera.note_small(size, confirmed);
        if camera.shape != shape {
            log::info!("channel {id} seems to have another camera");
            if let Some(tile) = self.tiles.row_data(i) {
                self.tiles.set_row_data(i, Tile { ratio: 0.0, ..tile });
            }
        }
        changed
    }

    fn list_channels(&self, window: &Main) {
        let entry = |(i, shown): (usize, bool)| {
            let (short, device) = self.names(i);
            ChannelEntry {
                index: i as i32,
                name: self.name(i).into(),
                short: short.into(),
                device: device.into(),
                shown,
            }
        };
        let all = self.layout.arrange(&self.channel_ids());
        window.set_channels(ModelRc::new(VecModel::from_iter(all.into_iter().map(entry))));
        window.set_per_page(self.layout.page_size().into());
        window.set_has_motors(self.device.as_ref().is_some_and(|d| d.ptz().is_some()));
    }

    /// Offers what the enlarged channel can do.
    fn sync_motor(&self, window: &Main) {
        let channel = self.enlarged_channel();
        let setup = channel.map(|c| self.setup(c)).unwrap_or_default();
        window.set_can_move(setup.moves == Some(true));
        window.set_has_zoom(setup.zoom);
        window.set_has_focus(setup.focus);
        window.set_has_diagonals(setup.diagonals != Diagonals::None);
        window.set_moving(channel.is_some_and(|c| self.camera(c).open));
        let presets = channel.into_iter().flat_map(|c| &c.presets).map(|p| i32::from(*p));
        window.set_presets(ModelRc::new(VecModel::from_iter(presets)));
    }

    pub fn enlarged_channel(&self) -> Option<&Channel> {
        self.channel(*self.shown.get(self.enlarged?)?)
    }

    fn channel(&self, i: usize) -> Option<&Channel> {
        self.device.as_ref()?.info().channels.get(i)
    }

    pub fn start_move(&mut self, window: &Main, to: Direction) {
        let speed = SPEEDS[(window.get_speed().max(0) as usize).min(SPEEDS.len() - 1)];
        let setup = self.enlarged_channel().map(|c| self.setup(c)).unwrap_or_default();
        let turns = setup.diagonals == Diagonals::Turns;
        if let Some(mover) = self.mover(window) {
            mover.start(movement(to), speed, turns);
        }
    }

    pub fn stop_move(&self, from: Direction) {
        if let Some(mover) = &self.mover {
            mover.stop(movement(from));
        }
    }

    pub fn stop_all_moves(&mut self) {
        self.mover = None;
    }

    /// To a saved position.
    pub fn go_to(&mut self, window: &Main, preset: u8) {
        if let Some(mover) = self.mover(window) {
            mover.go_to(preset);
        }
    }

    fn mover(&mut self, window: &Main) -> Option<&Mover> {
        let channel = self.enlarged_channel()?;
        if self.setup(channel).moves != Some(true) {
            return None;
        }
        let id = channel.id;
        if self.mover.is_none() {
            let (device, weak) = (self.device.clone()?, window.as_weak());
            let failed = move |e| {
                let problem = Problem::from(&e);
                let _ = weak.upgrade_in_event_loop(move |w| {
                    let texts = w.global::<Texts>();
                    let problem = language::problem(&texts, problem);
                    w.invoke_show_notice(texts.invoke_cannot_move(problem));
                });
            };
            self.mover = Some(Mover::new(&self.rt, device, id, failed));
        }
        self.mover.as_ref()
    }

    /// Enlarges a channel, by its position in the device's list.
    pub fn open_channel(&mut self, window: &Main, channel: usize) {
        if let Some(slot) = self.shown.iter().position(|c| *c == channel) {
            self.enlarge(window, Some(slot));
        }
    }

    /// With the position of its channel in the device's list.
    pub fn alarm(&self, id: u64) -> Option<(usize, Alarm)> {
        let alarm = self.alarms.as_ref()?.list().into_iter().find(|a| a.id == id)?;
        Some((self.alarm_channel(&alarm)?, alarm))
    }

    /// Position in the device's list of the channel of an alarm, if it has one.
    fn alarm_channel(&self, alarm: &Alarm) -> Option<usize> {
        let id = alarm.channel?;
        self.device.as_ref()?.info().channels.iter().position(|c| c.id == id)
    }

    /// Shows what is going on. Channels without a camera may complain all the time, so
    /// those the user hid do not count.
    pub fn sync_alarms(&mut self, window: &Main) {
        let all = self.alarms.as_ref().map(Alarms::list).unwrap_or_default();
        let visible = |a: &Alarm| match self.alarm_channel(a) {
            Some(i) => self.shown.contains(&i),
            None => a.channel.is_none(),
        };
        let all: Vec<Alarm> = all.into_iter().filter(visible).collect();
        let texts = window.global::<Texts>();

        let active = |slot: usize| {
            let channel = self.shown.get(slot);
            let here = |a: &&Alarm| a.end.is_none() && self.alarm_channel(a).as_ref() == channel;
            let mut names: Vec<_> =
                all.iter().filter(here).map(|a| alarm_name(&texts, &a.kind)).collect();
            // They start in any order.
            names.sort_unstable();
            slint::SharedString::from(names.join(", "))
        };
        for i in 0..self.tiles.row_count() {
            let alarm = active(self.first + i);
            if let Some(tile) = self.tiles.row_data(i).filter(|t| t.alarm != alarm) {
                self.tiles.set_row_data(i, Tile { alarm, ..tile });
            }
        }
        if let Some(slot) = self.enlarged {
            window.set_focused(Tile { alarm: active(slot), ..window.get_focused() });
        }

        let newest = all.first().map_or(0, |a| a.id);
        if window.get_section() == Section::Events {
            self.seen_alarm = self.seen_alarm.max(newest);
        }
        window.set_unseen_alarms(newest > self.seen_alarm);
        window.set_has_alarms(self.alarms.is_some());
        let problem = self.alarms.as_ref().and_then(Alarms::problem);
        let problem = problem.map(|p| language::problem(&texts, p));
        window.set_alarm_problem(problem.unwrap_or_default());
        let now = chrono::Local::now();
        let entry = |a: &Alarm| {
            let channel = self.alarm_channel(a);
            AlarmEntry {
                id: a.id as i32,
                channel: channel.map_or(-1, |i| i as i32),
                name: channel.map_or_else(|| window.get_device_name(), |i| self.name(i).into()),
                what: alarm_name(&texts, &a.kind),
                when: alarm_time(a, now, &texts.invoke_now()).into(),
                active: a.end.is_none(),
            }
        };
        window.set_alarms(ModelRc::new(VecModel::from_iter(all.iter().map(entry))));
    }

    /// With a single channel there is nothing to list: it is always enlarged.
    pub fn single(&self) -> bool {
        self.shown.len() == 1
    }

    pub fn set_immersive(&mut self, window: &Main, immersive: bool) {
        self.immersive = immersive;
        self.sync(window);
    }

    pub fn set_sound(&mut self, window: &Main, on: bool) {
        self.sound = on;
        self.sync_sound(window);
    }

    /// Opens or closes the speaker and connects it to the enlarged channel.
    fn sync_sound(&mut self, window: &Main) {
        let audible = self.main.as_mut().filter(|m| m.view.has_audio());
        window.set_has_sound(audible.is_some());
        window.set_sound(self.sound);
        if self.speaker.as_ref().is_some_and(Speaker::broken) {
            let stable = self.speaker.take().is_some_and(|s| s.was_stable());
            if !stable {
                self.sound = false;
                window.set_sound(false);
                window.invoke_show_notice(window.global::<Texts>().invoke_sound_stopped());
            }
        }
        let Some(main) = audible else {
            self.speaker = None;
            return;
        };
        if !self.sound {
            main.view.set_audio(None);
            main.heard = false;
            self.speaker = None;
            return;
        }
        if self.speaker.is_none() {
            main.heard = false;
            let dirty = self.dirty.clone();
            match Speaker::open(move || dirty.store(true, Ordering::Release)) {
                Ok(speaker) => self.speaker = Some(speaker),
                Err(e) => {
                    self.sound = false;
                    window.set_sound(false);
                    let texts = window.global::<Texts>();
                    window.invoke_show_notice(texts.invoke_cannot_play(e.to_string().into()));
                }
            }
        }
        if let Some(speaker) = self.speaker.as_ref().filter(|_| !main.heard) {
            main.view.set_audio(Some(Box::new(speaker.feed())));
            main.heard = true;
        }
    }

    /// Saves the next frame of the enlarged channel, in full resolution.
    pub fn take_picture(&mut self, window: &Main, save: SavePicture) {
        let Some(main) = &mut self.main else { return };
        if !matches!(main.view.state(), State::Playing { .. }) {
            return window.invoke_show_notice(window.global::<Texts>().invoke_no_picture());
        }
        let camera = window.get_focused().name;
        let name = picture_name(&window.get_device_name(), &camera, chrono::Local::now());
        let (rt, window) = (self.rt.clone(), window.as_weak());
        main.grab = Some(Box::new(move |frame| {
            rt.spawn_blocking(move || {
                let saved = frame
                    .to_jpeg(JPEG_QUALITY)
                    .map_err(|e| e.to_string())
                    .and_then(|file| save(&name, &file));
                let _ = window.upgrade_in_event_loop(move |w| {
                    let texts = w.global::<Texts>();
                    w.invoke_show_notice(match saved {
                        Ok(place) => texts.invoke_picture_saved(place.into()),
                        Err(e) => texts.invoke_cannot_save_picture(e.into()),
                    });
                });
            });
        }));
    }

    /// Gives a frame of the first camera or, if that takes long, of any other.
    pub fn want_preview(&mut self, grab: impl FnOnce(Frame) + 'static) {
        self.preview = Some((std::time::Instant::now(), Box::new(grab)));
    }

    /// Asks for the frame after one that came, as whoever is still connecting may never.
    fn give_preview(&mut self) {
        let Some((since, _)) = &self.preview else { return };
        let late = since.elapsed() > PREVIEW_WAIT;
        let single = self.single() && self.replay.is_none();
        let first = if late { self.grid.len() } else { 1 };
        let ready = |w: &&mut Watched| !w.surface.is_empty() && w.grab.is_none();
        let grid = self.grid.iter_mut().take(first).flatten();
        let Some(watched) = grid.chain(self.main.iter_mut().filter(|_| single)).find(ready) else {
            return;
        };
        watched.grab = self.preview.take().map(|(_, grab)| grab);
    }

    /// Enlarges a tile, or goes back to all of them.
    pub fn select(&mut self, window: &Main, tile: Option<usize>) {
        self.enlarge(window, tile.map(|i| self.first + i));
    }

    /// The id of the channel of a picture of this page.
    pub fn tile_id(&self, tile: i32) -> Option<u16> {
        let slot = self.first + usize::try_from(tile).ok()?;
        self.channel(*self.shown.get(slot)?).map(|c| c.id.0)
    }

    /// To the next or previous page, or channel if one is enlarged.
    pub fn step(&mut self, window: &Main, forward: bool) {
        let step = |from: usize| if forward { from + 1 } else { from.saturating_sub(1) };
        match self.enlarged {
            Some(slot) if step(slot) < self.shown.len() => {
                self.enlarge(window, Some(step(slot)));
            }
            Some(_) => {}
            None if step(self.page) != self.page => self.show_page(window, step(self.page)),
            None => {}
        }
    }

    fn enlarge(&mut self, window: &Main, slot: Option<usize>) {
        let slot = if self.single() { Some(0) } else { slot };
        if slot != self.enlarged || slot.is_none() {
            self.main = None;
            self.mover = None;
            // Not `set_replay`, which would start the live video of the channel left.
            if self.replay.take().is_some() {
                self.show_replaying(window);
            }
        }
        let before = self.enlarged;
        self.enlarged = slot.filter(|s| *s < self.shown.len());
        self.sync_motor(window);
        if let Some(slot) = self.enlarged {
            self.turn_to(window, slot);
        } else if let Some(slot) = before {
            self.turn_to(window, slot);
        }
        // It starts with the small picture, until the main stream delivers.
        let tile = self.enlarged_tile().and_then(|i| self.tiles.row_data(i));
        window.set_focused(tile.unwrap_or_default());
        self.sync(window);
    }

    /// To another page of the cameras beside the enlarged one, which stays.
    pub fn browse(&mut self, window: &Main, forward: bool) {
        let page = if forward { self.page + 1 } else { self.page.saturating_sub(1) };
        if self.enlarged.is_none() || page == self.page {
            return;
        }
        self.show_page(window, page);
        if let Some(i) = self.enlarged_tile() {
            // Its small picture comes from the large one.
            self.tiles.set_row_data(i, window.get_focused());
        }
    }

    fn page_size(&self) -> usize {
        let chosen = usize::from(self.layout.page_size());
        if self.enlarged.is_some() { chosen.min(BESIDE) } else { chosen }
    }

    /// Shows the page with this channel, unless it is the one on screen.
    fn turn_to(&mut self, window: &Main, slot: usize) {
        let size = self.page_size();
        let number = slot / size;
        let (range, ..) = page(self.shown.len(), size, number);
        if (self.page, self.first, self.paged.len()) != (number, range.start, range.len()) {
            self.show_page(window, number);
        }
    }

    /// Position of the enlarged channel in the current page.
    fn enlarged_tile(&self) -> Option<usize> {
        self.enlarged?.checked_sub(self.first).filter(|i| *i < self.tiles.row_count())
    }

    fn show_page(&mut self, window: &Main, number: usize) {
        let (range, number, pages) = page(self.shown.len(), self.page_size(), number);
        self.page = number;
        self.first = range.start;
        // Those that only changed places go on as they are.
        let channels = self.shown[range].to_vec();
        let before = std::mem::replace(&mut self.paged, channels);
        let mut kept: HashMap<usize, _> =
            before.into_iter().zip(self.tiles.iter().zip(self.grid.drain(..))).collect();
        let tile = |channel: &usize| Tile {
            name: self.name(*channel).into(),
            ratio: self.ratio(*channel),
            ..Default::default()
        };
        let (tiles, grid): (Vec<Tile>, Vec<_>) = self
            .paged
            .iter()
            .map(|c| kept.remove(c).filter(|(_, w)| w.is_some()).unwrap_or_else(|| (tile(c), None)))
            .unzip();
        self.tiles.set_vec(tiles);
        self.grid = grid;
        window.set_page_number(number as i32);
        window.set_pages(pages as i32);
        self.sync_alarms(window);
        self.sync(window);
    }

    /// In a view, also which device it is of, as many call their cameras the same.
    fn name(&self, channel: usize) -> String {
        match self.names(channel) {
            (name, "") => name.into(),
            (name, device) => format!("{name} · {device}"),
        }
    }

    /// Of the channel and, in a view, of its device.
    fn names(&self, channel: usize) -> (&str, &str) {
        let (Some(device), Some(channel)) = (&self.device, self.channel(channel)) else {
            return ("", "");
        };
        let name = self.renamed.get(&channel.id).unwrap_or(&channel.name);
        (name, device.owner(channel.id).unwrap_or_default())
    }

    /// Starts and stops streams so that only what is on screen is received.
    fn sync(&mut self, window: &Main) {
        let enlarged = self.enlarged_tile();
        // After the last one, when it is in another page.
        let elsewhere = self.enlarged.map(|_| self.tiles.row_count());
        window.set_enlarged(enlarged.or(elsewhere).map_or(-1, |i| i as i32));
        window.set_position(self.enlarged.map_or(0, |slot| slot as i32));
        window.set_shown(self.shown.len() as i32);
        self.dirty.store(true, Ordering::Release);
        if self.gpu.is_none() || self.hidden {
            // `resume` or `check_seen` will start them.
            return;
        }
        if let Some(slot) = self.enlarged
            && self.main.is_none()
        {
            if FEW_HW_DECODERS {
                self.grid.iter_mut().for_each(|w| *w = None);
            }
            self.main = match self.replay.take() {
                Some(mut replay) => {
                    let main = self.watch_recording(slot, &mut replay);
                    self.replay = Some(replay);
                    main
                }
                None => self.watch(slot, StreamKind::Main),
            };
        }
        for i in 0..self.grid.len() {
            let needed = match &self.main {
                None => true,
                // Shown by the main stream as soon as it delivers.
                Some(main) if Some(i) == enlarged => {
                    main.surface.is_empty() && !FEW_HW_DECODERS && !self.single()
                }
                Some(main) => !self.immersive && (main.settled() || !FEW_HW_DECODERS),
            };
            if !needed {
                self.grid[i] = None;
            } else if self.grid[i].is_none() {
                self.grid[i] = self.watch(self.first + i, StreamKind::Sub);
            }
        }
        self.sync_sound(window);
    }

    fn watch(&self, slot: usize, stream: StreamKind) -> Option<Watched> {
        let device = self.device.clone()?;
        let channel = device.info().channels.get(*self.shown.get(slot)?)?.id;
        let dirty = self.dirty.clone();
        let changed = move || dirty.store(true, Ordering::Release);
        let view = LiveView::start(&self.rt, device, channel, stream, self.hw.clone(), changed);
        Some(Watched {
            view,
            surface: Surface::default(),
            shape: None,
            status: String::new(),
            grab: None,
            heard: false,
        })
    }

    fn watch_recording(&self, slot: usize, replay: &mut Replay) -> Option<Watched> {
        let device = self.device.clone()?;
        let channel = device.info().channels.get(*self.shown.get(slot)?)?.id;
        let dirty = self.dirty.clone();
        let changed = move || dirty.store(true, Ordering::Release);
        let (queue, hw) = (replay.queue[replay.at..].to_vec(), self.hw.clone());
        replay.base = replay.at;
        let view = LiveView::replay(&self.rt, device, channel, queue, replay.from, hw, changed);
        view.set_paused(replay.paused);
        view.set_speed(replay.speed);
        Some(Watched {
            view,
            surface: Surface::default(),
            shape: None,
            status: String::new(),
            grab: None,
            heard: false,
        })
    }

    /// Plays a recording of the enlarged channel from a time in it, or goes back to live.
    pub fn set_replay(&mut self, window: &Main, replay: Option<Replay>) {
        if replay.is_none() && self.replay.is_none() {
            return;
        }
        let kept = self.replay.take();
        self.replay = replay
            .filter(|r| !r.queue.is_empty())
            .map(|r| Replay { speed: kept.as_ref().map_or(1, |k| k.speed), ..r });
        self.main = None;
        self.show_replaying(window);
        self.sync(window);
        self.show_replay(window);
    }

    /// Whether a recording plays, and which.
    fn show_replaying(&self, window: &Main) {
        let recordings = window.global::<crate::Recordings>();
        recordings.set_replaying(self.replay.is_some());
        recordings.set_paused(self.replay.as_ref().is_some_and(|r| r.paused));
        recordings.set_speed(self.replay.as_ref().map_or(1, |r| r.speed).into());
        if self.replay.is_none() {
            recordings.set_playing(-1);
            recordings.set_track_now(-1.0);
            recordings.set_cutting(false);
        }
    }

    pub fn replay(&self) -> Option<&Replay> {
        self.replay.as_ref()
    }

    /// When the picture shown was recorded, or where it starts.
    pub fn replay_clock(&self) -> Option<DateTime> {
        let replay = self.replay.as_ref()?;
        Some(self.main.as_ref().and_then(|m| m.view.clock()).unwrap_or(replay.from))
    }

    pub fn pause_replay(&mut self, window: &Main) {
        let Some(replay) = &mut self.replay else { return };
        replay.paused = !replay.paused;
        if let Some(main) = &self.main {
            main.view.set_paused(replay.paused);
        }
        window.global::<crate::Recordings>().set_paused(replay.paused);
    }

    pub fn faster(&mut self, window: &Main) {
        let Some(replay) = &mut self.replay else { return };
        let at = nvr_playback::SPEEDS.iter().position(|s| *s == replay.speed).unwrap_or(0);
        replay.speed = nvr_playback::SPEEDS[(at + 1) % nvr_playback::SPEEDS.len()];
        if let Some(main) = &self.main {
            main.view.set_speed(replay.speed);
        }
        window.global::<crate::Recordings>().set_speed(replay.speed.into());
        self.sync_sound(window);
    }

    /// To a time in the recording.
    pub fn seek(&mut self, window: &Main, to: DateTime) {
        let Some(replay) = &mut self.replay else { return };
        replay.from = to.clamp(replay.recording().from, replay.recording().to);
        // The picture stays until the new one comes.
        self.main = None;
        self.sync(window);
        self.show_replay(window);
    }

    /// Stops the video while the window cannot be seen, and starts it again once it can.
    /// Called every second or so.
    pub fn check_seen(&mut self, window: &Main) {
        let unseen = self.gpu.is_some() && self.painted.elapsed() > UNSEEN;
        let hidden = minimized(window).unwrap_or(unseen);
        if hidden == self.hidden {
            return;
        }
        self.hidden = hidden;
        if hidden {
            log::info!("the window cannot be seen: the video stops");
            self.stop_video(window);
        } else {
            self.sync(window);
        }
    }

    fn stop_video(&mut self, window: &Main) {
        if let Some(clock) = self.replay_clock()
            && let Some(replay) = &mut self.replay
        {
            replay.from = clock;
        }
        self.main = None;
        self.grid.iter_mut().for_each(|w| *w = None);
        self.sync_sound(window);
    }

    /// Stops every stream and frees what belongs to the window's GPU context.
    pub fn suspend(&mut self, window: &Main) {
        self.gpu = None;
        self.stop_video(window);
        self.mover = None;
        if let Some(alarms) = &mut self.alarms {
            alarms.pause();
        }
        self.sync_alarms(window);
        // Painting an image of a lost context would panic.
        for i in 0..self.tiles.row_count() {
            if let Some(tile) = self.tiles.row_data(i) {
                self.tiles.set_row_data(i, Tile { video: Default::default(), ..tile });
            }
        }
        window.set_focused(Tile { video: Default::default(), ..window.get_focused() });
    }

    /// A window appeared: (re)starts the streams.
    pub fn resume(&mut self, window: &Main, device: &wgpu::Device, queue: &wgpu::Queue) {
        self.gpu = Some(Converter::new(device, queue));
        (self.hidden, self.painted) = (false, std::time::Instant::now());
        if let Some(alarms) = &mut self.alarms {
            alarms.resume(&self.rt);
        }
        self.sync(window);
    }

    /// Converts the newest frames. Called right before the window is painted.
    pub fn draw(&mut self, window: &Main) {
        self.painted = std::time::Instant::now();
        let enlarged = self.enlarged_tile();
        let known = self.enlarged.map_or(0.0, |slot| self.ratio(self.shown[slot]));
        let Some(gpu) = &self.gpu else { return };
        let settled = self.main.as_ref().is_some_and(Watched::settled);
        let delivered = self.main.as_ref().is_some_and(|m| !m.surface.is_empty());
        let texts = window.global::<Texts>();
        let mut small = vec![];
        gpu.batch(|encoder| {
            for (i, watched) in self.grid.iter_mut().enumerate() {
                let (Some(watched), Some(mut tile)) = (watched, self.tiles.row_data(i)) else {
                    continue;
                };
                let before = watched.surface.size();
                if watched.refresh(gpu, encoder, &mut tile, &texts) {
                    self.tiles.set_row_data(i, tile);
                }
                let size = watched.surface.size();
                small.extend(size.filter(|_| size != before).map(|size| (i, size)));
            }
            if let Some(main) = &mut self.main {
                let mut tile = window.get_focused();
                let small = Some(tile.video.size()).filter(|s| s.width > 0);
                let before = main.surface.size();
                if main.refresh(gpu, encoder, &mut tile, &texts) {
                    let size = main.surface.size();
                    if size != before {
                        main.shape =
                            size.and_then(|s| shape(s, small.map(|s| (s.width, s.height))));
                        // With nothing better to go by, as it comes.
                        let own = size.filter(|_| known == 0.0 && small.is_none());
                        tile.ratio = main.shape.or(own).map_or(known, ratio);
                    }
                    // The small picture of this channel, if any, shows the same, if live.
                    let live = self.replay.is_none();
                    if let Some(i) = enlarged.filter(|_| !main.surface.is_empty() && live) {
                        self.tiles.set_row_data(i, tile.clone());
                    }
                    window.set_focused(tile);
                }
            }
        });
        let mut changed = false;
        for (i, size) in small {
            changed |= self.note_small(i, size);
        }
        changed |= self.learn_shape();
        if changed {
            // Saved later, as this is in the middle of a paint.
            drop(window.as_weak().upgrade_in_event_loop(|w| w.invoke_shape_learned()));
        }
        self.give_preview();
        self.show_replay(window);
        let Some(main) = &self.main else { return };
        if main.settled() != settled || main.surface.is_empty() == delivered {
            self.sync(window);
        } else if main.view.has_audio() != window.get_has_sound()
            || self.speaker.as_ref().is_some_and(Speaker::broken)
        {
            self.sync_sound(window);
        }
    }

    /// Where the recording is, and tells when it ended.
    fn show_replay(&mut self, window: &Main) {
        let Some(clock) = self.replay_clock() else { return };
        let part = self.main.as_ref().map(|m| m.view.part());
        let Some(replay) = &mut self.replay else { return };
        let recordings = window.global::<crate::Recordings>();
        let moved =
            part.map(|p| replay.base + p).filter(|at| *at != replay.at && *at < replay.queue.len());
        if let Some(at) = moved {
            replay.at = at;
            // After this, as the list asks the player which.
            let window = window.as_weak();
            slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                if let Some(window) = window.upgrade() {
                    window.global::<crate::Recordings>().invoke_moved();
                }
            });
        }
        let time = format!("{:02}:{:02}:{:02}", clock.hour, clock.minute, clock.second);
        if recordings.get_clock() != time.as_str() {
            recordings.set_clock(time.into());
        }
        let passed = nvr_device::seconds(clock) - nvr_device::seconds(replay.day);
        recordings.set_track_now((passed as f32 / 86_400.0).clamp(0.0, 1.0));
    }

    pub fn stats(&self) -> String {
        let all = self.grid.iter().flatten().chain(&self.main);
        all.map(Watched::stats).collect::<Vec<_>>().join(", ")
    }
}

fn movement(direction: Direction) -> Move {
    match direction {
        Direction::Up => Move::Up,
        Direction::Down => Move::Down,
        Direction::Left => Move::Left,
        Direction::Right => Move::Right,
        Direction::LeftUp => Move::LeftUp,
        Direction::LeftDown => Move::LeftDown,
        Direction::RightUp => Move::RightUp,
        Direction::RightDown => Move::RightDown,
        Direction::ZoomIn => Move::ZoomIn,
        Direction::ZoomOut => Move::ZoomOut,
        Direction::FocusNear => Move::FocusNear,
        Direction::FocusFar => Move::FocusFar,
    }
}

fn alarm_name(texts: &Texts, kind: &EventKind) -> slint::SharedString {
    match kind {
        EventKind::Motion => texts.invoke_motion(),
        EventKind::Person => texts.invoke_person(),
        EventKind::Intrusion => texts.invoke_intrusion(),
        EventKind::VideoLost => texts.invoke_video_lost(),
        EventKind::Covered => texts.invoke_covered(),
        EventKind::Sensor => texts.invoke_sensor(),
        EventKind::Storage => texts.invoke_storage(),
        EventKind::Other(name) => name.into(),
    }
}

/// When it started and how long it took, or `going` if it did not end.
fn alarm_time(alarm: &Alarm, now: chrono::DateTime<chrono::Local>, going: &str) -> String {
    let start = chrono::DateTime::<chrono::Local>::from(alarm.start);
    let today = start.date_naive() == now.date_naive();
    let start = start.format(if today { "%H:%M:%S" } else { "%Y-%m-%d %H:%M:%S" });
    let Some(end) = alarm.end else { return format!("{start}  ·  {going}") };
    match end.duration_since(alarm.start).unwrap_or_default().as_secs() {
        s @ 0..=59 => format!("{start}  ·  {} s", s.max(1)),
        s @ 60..=3599 => format!("{start}  ·  {} min", s / 60),
        s => format!("{start}  ·  {} h {} min", s / 3600, s % 3600 / 60),
    }
}

/// Width and height to show a picture of the main stream in. `None` if it may be the smaller
/// stream, which is all that some devices send through the cloud: `small` is the size of
/// that one, if known.
fn shape((width, height): (u32, u32), small: Option<(u32, u32)>) -> Option<(u32, u32)> {
    if width.max(height) < 1280 && height < 720 && small.is_none_or(|s| s == (width, height)) {
        return None;
    }
    // Analog recorders save space with half of the width, as in 960x1080 and 1280x1944. No
    // camera has these shapes, not even on its side.
    let half = width * 9 == height * 8 || matches!((width, height), (1280 | 1296, 1944));
    Some((if half { width * 2 } else { width }, height))
}

fn ratio((width, height): (u32, u32)) -> f32 {
    width as f32 / height.max(1) as f32
}

type Grab = Box<dyn FnOnce(Frame)>;

struct Watched {
    view: LiveView,
    surface: Surface,
    /// To show it in, if it is the main stream for sure.
    shape: Option<(u32, u32)>,
    status: String,
    /// What to do with the next frame, besides showing it.
    grab: Option<Grab>,
    /// Whether its sound goes to the speaker.
    heard: bool,
}

/// A file name, without extension. Devices choose the names of their cameras, so they
/// must not be able to choose a folder.
fn picture_name(device: &str, camera: &str, at: chrono::DateTime<chrono::Local>) -> String {
    let clean = |name: &str| -> String {
        let safe = |c: char| if c.is_alphanumeric() || " -_".contains(c) { c } else { '_' };
        name.trim().chars().take(40).map(safe).collect()
    };
    format!("{} {} {}", clean(device), clean(camera), at.format("%Y-%m-%d %H-%M-%S"))
        .trim_start()
        .to_owned()
}

impl Watched {
    /// Whether it got its decoder, or will not need one for now.
    fn settled(&self) -> bool {
        !self.surface.is_empty() || !matches!(self.view.state(), State::Connecting)
    }

    /// Applies what changed since the last call to the tile.
    fn refresh(
        &mut self,
        gpu: &Converter,
        encoder: &mut wgpu::CommandEncoder,
        tile: &mut Tile,
        texts: &Texts,
    ) -> bool {
        let mut changed = false;
        if let Some(frame) = self.view.take_frame() {
            if let Some(image) = self.surface.draw(gpu, encoder, &frame) {
                tile.video = image;
                changed = true;
            }
            if let Some(grab) = self.grab.take() {
                grab(frame);
            }
        }
        let status = match self.view.state() {
            // There is something better to look at.
            State::Connecting if tile.video.size().width > 0 => String::new(),
            State::Connecting => texts.invoke_connecting().into(),
            State::Playing { .. } => String::new(),
            State::Retrying(e) => texts.invoke_reconnecting(language::problem(texts, e)).into(),
            State::Failed(e) => language::problem(texts, e).into(),
        };
        if status != self.status || (status.is_empty() && !tile.status.is_empty()) {
            tile.status = status.as_str().into();
            self.status = status;
            changed = true;
        }
        changed
    }

    fn stats(&self) -> String {
        match self.view.state() {
            State::Playing { codec, on_gpu } => {
                let codec = match codec {
                    VideoCodec::H264 => "h264",
                    VideoCodec::H265 => "h265",
                    VideoCodec::Mjpeg => "mjpeg",
                };
                format!("{codec}/{} {}", if on_gpu { "gpu" } else { "cpu" }, self.view.decoded())
            }
            other => format!("{other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn alarm_times() {
        use chrono::TimeZone;
        let start = chrono::Local.with_ymd_and_hms(2026, 12, 17, 9, 5, 3).unwrap();
        let mut alarm = Alarm {
            id: 1,
            channel: None,
            kind: EventKind::Motion,
            start: start.into(),
            at: None,
            end: None,
        };
        assert_eq!(alarm_time(&alarm, start, "now"), "09:05:03  ·  now");
        alarm.end = Some(alarm.start + Duration::from_secs(3 * 3600 + 125));
        let tomorrow = start + Duration::from_secs(86400);
        assert_eq!(alarm_time(&alarm, tomorrow, "now"), "2026-12-17 09:05:03  ·  3 h 2 min");
        alarm.end = Some(alarm.start);
        assert_eq!(alarm_time(&alarm, start, "now"), "09:05:03  ·  1 s");
    }

    #[test]
    fn shapes() {
        let alone = |size| shape(size, None);
        assert_eq!(alone((1920, 1080)), Some((1920, 1080)));
        assert_eq!(alone((1080, 1920)), Some((1080, 1920)), "on its side");
        assert_eq!(alone((2592, 1944)), Some((2592, 1944)), "not as wide");
        assert_eq!(alone((960, 1080)), Some((1920, 1080)));
        assert_eq!(alone((1296, 1944)), Some((2592, 1944)));
        // The smaller stream, or an old camera.
        assert_eq!((alone((704, 576)), shape((704, 576), Some((704, 576)))), (None, None));
        assert_eq!(shape((704, 576), Some((352, 288))), Some((704, 576)));
    }

    #[test]
    fn picture_names_are_safe() {
        use chrono::TimeZone;
        let at = chrono::Local.with_ymd_and_hms(2026, 12, 17, 9, 5, 3).unwrap();
        assert_eq!(picture_name("Casa", "Portão 1", at), "Casa Portão 1 2026-12-17 09-05-03");
        let name = picture_name("../..\\a", &"x/".repeat(500), at);
        assert!(name.len() < 120 && !name.contains(['/', '\\', '.']), "{name}");
    }
}
