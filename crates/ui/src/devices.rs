//! The list of saved devices: adding, editing, removing and connecting.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use nvr_core::{
    Appearance, Camera, CameraSetup, Diagonals, Draft, Hub, Layout, Link, Missing, Models,
    Passwords, Platform, Registry, SavedDevice, SavedView, account_key, join_port, weak_password,
};
use nvr_device::{Changed, Device, Driver, Endpoint, Error, Found};
use nvr_playback::Downloads;
use slint::{ComponentHandle, JoinHandle, ModelRc, SharedString, VecModel, Weak};

use crate::player::Player;
use crate::{
    Changes, Form, FoundEntry, Main, Page, Recordings, SavedEntry, Section, Texts, language,
};

mod copies;
mod downloads;
mod previews;
mod raw;
mod recordings;
mod scan;
mod views;

const DEFAULT_USER: &str = "admin";

pub struct Devices {
    platform: Platform,
    hub: Hub,
    window: Weak<Main>,
    player: Rc<RefCell<Player>>,
    /// The error is what went wrong reading the file, which is then left alone.
    registry: RefCell<Result<Registry, String>>,
    /// Counts user actions: whatever was waiting for an older one is discarded.
    epoch: Cell<u64>,
    /// The id of the saved device or view being watched.
    current: RefCell<Option<String>>,
    /// The search of the local network, while the form for a new device is open.
    search: RefCell<Option<JoinHandle<()>>>,
    /// Reading the code of a device, while that page is open.
    scan: RefCell<scan::ScanState>,
    copies: RefCell<copies::CopyState>,
    raw: RefCell<raw::RawState>,
    recordings: RefCell<recordings::RecordingState>,
    downloads: RefCell<Downloads>,
    /// The pictures of the devices, by id. Empty while one is read, or if there is none.
    previews: RefCell<HashMap<String, slint::Image>>,
    views: RefCell<views::ViewState>,
}

impl Devices {
    pub fn new(platform: Platform, window: &Main, player: Rc<RefCell<Player>>) -> Rc<Self> {
        let registry = Registry::open(&platform.registry);
        let chosen = registry.as_ref().ok().and_then(Registry::language);
        language::select(chosen);
        window.set_language(language::position(chosen));
        let appearance = registry.as_ref().ok().and_then(Registry::appearance);
        window.set_appearance(match appearance {
            None => 0,
            Some(Appearance::Light) => 1,
            Some(Appearance::Dark) => 2,
        });
        window.set_version(env!("CARGO_PKG_VERSION").into());
        let told = |what: fn(&dyn Driver) -> &'static str| {
            let all = platform.drivers.iter().map(|d| SharedString::from(what(&**d)));
            ModelRc::new(VecModel::from_iter(all))
        };
        window.set_driver_ids(told(|d| d.id()));
        window.set_driver_labels(told(|d| d.name()));
        let by_account: Vec<_> = platform.drivers.iter().map(|d| d.cloud_by_account()).collect();
        window.set_driver_accounts(ModelRc::new(VecModel::from(by_account)));
        window.set_driver_clouds(told(|d| d.cloud().unwrap_or_default()));
        let registry = registry.map_err(|e| {
            let e = format!("{}: {e}", platform.registry.display());
            window.global::<Texts>().invoke_cannot_read(e.into()).to_string()
        });
        if let Err(e) = &registry {
            window.set_message(e.into());
        }
        let hub =
            Hub::new(platform.runtime.clone(), platform.drivers.clone(), platform.secrets.clone());
        let changed = {
            let window = window.as_weak();
            move || {
                let _ = window
                    .upgrade_in_event_loop(|w| w.global::<Recordings>().invoke_download_changed());
            }
        };
        let downloads = Downloads::new(platform.runtime.clone(), platform.videos.clone(), changed);
        let this = Rc::new(Self {
            platform,
            hub,
            window: window.as_weak(),
            player,
            registry: RefCell::new(registry),
            epoch: Cell::new(0),
            current: RefCell::default(),
            search: RefCell::default(),
            scan: RefCell::default(),
            copies: RefCell::default(),
            raw: RefCell::default(),
            recordings: RefCell::default(),
            downloads: RefCell::new(downloads),
            previews: RefCell::default(),
            views: RefCell::default(),
        });
        this.attach_recordings(window);
        this.attach_downloads(window);
        this.attach_copies(window);
        this.attach_raw(window);
        this.attach_scan(window);
        this.attach_views(window);
        this.show_list(window);

        let on = |action: fn(&Rc<Self>, &Main)| {
            let this = this.clone();
            move || {
                if let Some(window) = this.window.upgrade() {
                    action(&this, &window);
                }
            }
        };
        window.on_back(on(Self::back));
        window.on_leave(on(Self::leave));
        window.on_back_key({
            let this = this.clone();
            move || this.back_key()
        });
        window.on_add(on(|this, window| {
            if window.get_listing_views() {
                return this.edit_view(window, SavedView::default());
            }
            let form = Form { username: DEFAULT_USER.into(), ..Default::default() };
            this.show_form(window, form, "");
            this.search(window);
        }));
        window.on_choose_driver({
            let this = this.clone();
            move |id: SharedString| {
                let Some(window) = this.window.upgrade() else { return };
                let id = id.to_string();
                let Some(index) = this.hub.drivers().iter().position(|d| d.id() == id) else {
                    return;
                };
                let mut form = window.get_form();
                form.driver = id.into();
                window.set_form(form);
                window.set_driver_choice(index as i32);
            }
        });
        window.on_search(on(Self::search));
        window.on_open_settings(on(|_, window| {
            window.set_message("".into());
            window.set_page(Page::Settings);
        }));
        window.on_set_language({
            let this = this.clone();
            move |i| this.set_language(i)
        });
        window.on_set_appearance({
            let this = this.clone();
            move |i| this.set_appearance(i)
        });
        window.set_previews(this.registry.borrow().as_ref().is_ok_and(Registry::previews));
        window.on_set_wants_previews({
            let this = this.clone();
            move |wanted| this.set_previews(wanted)
        });
        window.set_awake(this.wants_awake());
        window.on_set_wants_awake({
            let this = this.clone();
            move |wanted| this.set_awake(wanted)
        });
        window.set_fades(this.wants_fades());
        window.on_set_wants_fades({
            let this = this.clone();
            move |wanted| this.set_fades(wanted)
        });
        window.on_toggle_channel({
            let this = this.clone();
            move |i| {
                this.arrange(|layout, ids| {
                    if let Some(id) = at(ids, i) {
                        layout.toggle(id);
                    }
                })
            }
        });
        window.on_configure({
            let this = this.clone();
            move |i| {
                if let Some(window) = this.window.upgrade() {
                    this.player.borrow_mut().configure(&window, i as usize);
                }
            }
        });
        window.on_open_details(on(|this, window| {
            if let Some(view) = this.current_view() {
                return this.edit_view(window, view);
            }
            this.player.borrow_mut().open_details(window);
            this.open_copies(window);
            this.open_raw(window);
        }));
        window.global::<Changes>().on_save({
            let this = this.clone();
            move |group, item, typed, chosen| this.change_device((group, item), &typed, chosen)
        });
        window.global::<Changes>().on_restart({
            let this = this.clone();
            move || this.restart_device()
        });
        window.on_change_setup({
            let this = this.clone();
            move |new| {
                this.configure(|camera, told, models| {
                    let setup = CameraSetup {
                        moves: Some(new.moves),
                        diagonals: match new.diagonals {
                            1 => Diagonals::Direct,
                            2 => Diagonals::Turns,
                            _ => Diagonals::None,
                        },
                        zoom: new.zoom,
                        focus: new.focus,
                    };
                    // Whoever says that a camera moves wants to move it.
                    if new.moves && camera.setup(told, models).moves != Some(true) {
                        camera.open = true;
                    }
                    camera.change(told, models, setup);
                });
            }
        });
        window.on_set_model({
            let this = this.clone();
            move |name| this.configure(|camera, told, models| camera.set_model(told, models, &name))
        });
        window.on_set_own({
            let this = this.clone();
            move |own| this.configure(|camera, told, models| camera.set_own(told, models, own))
        });
        window.on_shape_learned({
            let this = this.clone();
            move || {
                let (layout, models) = {
                    let player = this.player.borrow();
                    (player.layout().clone(), player.models().clone())
                };
                // Nothing the user did.
                if let Err(e) = this.save_layout(layout, models) {
                    log::warn!("could not keep the shape of the picture: {e}");
                }
            }
        });
        window.on_set_moving({
            let this = this.clone();
            move |open| {
                let Some(id) = this.player.borrow().enlarged_channel().map(|c| c.id.0) else {
                    return;
                };
                this.arrange(|layout, _| layout.cameras.entry(id).or_default().open = open);
            }
        });
        window.on_move_channel({
            let this = this.clone();
            move |i, later| {
                this.arrange(|layout, ids| {
                    if let Some(id) = at(ids, i) {
                        layout.shift(ids, id, later);
                    }
                })
            }
        });
        window.on_place_channel({
            let this = this.clone();
            move |i, beside, after| {
                this.arrange(|layout, ids| {
                    if let (Some(id), Some(beside)) = (at(ids, i), at(ids, beside)) {
                        layout.place(ids, id, beside, after);
                    }
                })
            }
        });
        window.on_place_tile({
            let this = this.clone();
            move |from, to| {
                let (id, beside) = {
                    let player = this.player.borrow();
                    (player.tile_id(from), player.tile_id(to))
                };
                if let (Some(id), Some(beside)) = (id, beside) {
                    this.arrange(|layout, ids| layout.place(ids, id, beside, to > from));
                }
            }
        });
        window.on_set_per_page({
            let this = this.clone();
            move |n| this.arrange(|layout, _| layout.per_page = u16::try_from(n).unwrap_or(0))
        });
        window.on_remove(on(Self::remove));
        window.on_open(with_id(&this, |this, _, saved| match saved {
            Saved::Device(device) => this.spawn(|t, e| t.open_saved(device, e)),
            Saved::View(view) => this.spawn(|t, e| t.open_view(view, e)),
        }));
        window.on_edit(with_id(&this, |this, window, saved| match saved {
            Saved::Device(device) => this.spawn(|t, e| t.edit(device, e)),
            Saved::View(view) => this.edit_view(window, view),
        }));
        window.on_save({
            let this = this.clone();
            move |connect| match this.window.upgrade() {
                Some(window) if window.get_form().view => {
                    this.spawn(|t, e| t.save_view(connect, e))
                }
                _ => this.spawn(|t, e| t.save(connect, e)),
            }
        });
        this
    }

    /// Connects to a device that is not in the list.
    pub fn open_unsaved(
        self: &Rc<Self>,
        driver: Option<&str>,
        endpoint: Endpoint,
        focus: Option<usize>,
    ) {
        let mut drivers = self.hub.drivers().iter();
        let Some(driver) = drivers.find(|d| driver.is_none_or(|id| d.id() == id)).cloned() else {
            log::error!("there is no such driver");
            return;
        };
        self.spawn(|this, epoch| async move {
            let name = endpoint.host.clone();
            let window = this.window.upgrade()?;
            window.set_weak_password(weak_password(&endpoint.credentials.password));
            window.set_busy(true);
            match this.connect((driver, endpoint), epoch).await? {
                Ok(device) => this.show_device(&window, device, None, &name, focus),
                Err(e) => this.fail(&window, &language::problem(&window.global::<Texts>(), &e)),
            }
            Some(())
        });
    }

    /// Runs a task that gives up, with `None`, once the user moved on.
    fn spawn<F: Future<Output = Option<()>> + 'static>(
        self: &Rc<Self>,
        task: impl FnOnce(Rc<Self>, u64) -> F,
    ) {
        let task = task(self.clone(), self.advance());
        let run = async {
            task.await;
        };
        if let Err(e) = slint::spawn_local(run) {
            log::error!("{e}");
        }
    }

    fn advance(&self) -> u64 {
        self.epoch.set(self.epoch.get() + 1);
        self.epoch.get()
    }

    fn find(&self, id: &str) -> Option<SavedDevice> {
        let registry = self.registry.borrow();
        registry.as_ref().ok()?.device(id).cloned()
    }

    /// Whether there was somewhere to go back to. If not, Android leaves the app.
    fn back_key(self: &Rc<Self>) -> bool {
        let Some(window) = self.window.upgrade() else { return false };
        let possible = window.get_page() != Page::Devices || window.get_busy();
        if possible {
            self.back(&window);
        }
        possible
    }

    fn back(self: &Rc<Self>, window: &Main) {
        let was_busy = window.get_busy();
        self.advance();
        window.set_busy(false);
        match window.get_page() {
            Page::Viewer if window.get_configuring() => window.set_configuring(false),
            Page::Viewer if window.get_showing_details() => window.set_showing_details(false),
            Page::Viewer if matches!(window.get_section(), Section::Channels | Section::Events) => {
                window.set_section(Section::Live);
            }
            Page::Viewer if window.global::<crate::Recordings>().get_cutting() => {
                window.global::<crate::Recordings>().set_cutting(false);
            }
            Page::Viewer if window.get_section() != Section::Live => {
                window.set_section(Section::Live);
            }
            Page::Viewer if self.player.borrow().replay().is_some() => {
                self.player.borrow_mut().set_replay(window, None);
            }
            Page::Viewer if window.get_immersive() => {
                crate::set_immersive(window, &self.player, false);
            }
            Page::Viewer if window.get_enlarged() >= 0 && !self.player.borrow().single() => {
                self.player.borrow_mut().select(window, None);
            }
            Page::Viewer => self.leave(window),
            // The first step back only gives up connecting.
            Page::Form if was_busy => {}
            Page::Form => self.leave_form(window),
            Page::Scan => self.leave_scan(window),
            Page::Settings => {
                window.set_message("".into());
                // Back to the pictures, if it was opened from there.
                if self.player.borrow().device().is_some() {
                    window.set_page(Page::Viewer);
                } else {
                    self.show_list(window);
                }
            }
            Page::Devices => {}
        }
    }

    /// Closes the device that is open, whatever is on screen.
    fn leave(self: &Rc<Self>, window: &Main) {
        crate::set_immersive(window, &self.player, false);
        self.player.borrow_mut().close(window);
        *self.current.borrow_mut() = None;
        self.close_view();
        window.set_message("".into());
        self.show_list(window);
    }

    fn set_language(&self, position: i32) {
        let Some(window) = self.window.upgrade() else { return };
        let chosen = language::at(position);
        language::select(chosen.as_deref());
        window.set_language(position);
        self.keep(&window, |registry| registry.save_language(chosen));
    }

    fn set_appearance(&self, position: i32) {
        let Some(window) = self.window.upgrade() else { return };
        window.set_appearance(position);
        let chosen = match position {
            1 => Some(Appearance::Light),
            2 => Some(Appearance::Dark),
            _ => None,
        };
        self.keep(&window, |registry| registry.save_appearance(chosen));
    }

    fn wants_awake(&self) -> bool {
        self.registry.borrow().as_ref().map_or(true, Registry::awake)
    }

    fn set_awake(&self, wanted: bool) {
        let Some(window) = self.window.upgrade() else { return };
        self.keep(&window, |registry| registry.save_awake(wanted));
        // As saved, if it was.
        window.set_awake(self.wants_awake());
    }

    fn wants_fades(&self) -> bool {
        self.registry.borrow().as_ref().map_or(true, Registry::fades)
    }

    fn set_fades(&self, wanted: bool) {
        let Some(window) = self.window.upgrade() else { return };
        self.keep(&window, |registry| registry.save_fades(wanted));
        // As saved, if it was.
        window.set_fades(self.wants_fades());
    }

    /// Saves a setting of the app, or tells why not.
    fn keep(&self, window: &Main, save: impl FnOnce(&mut Registry) -> std::io::Result<()>) {
        let result = match self.registry.borrow_mut().as_mut() {
            Ok(registry) => save(registry).map_err(|e| {
                window.global::<Texts>().invoke_cannot_save(e.to_string().into()).to_string()
            }),
            Err(e) => Err(e.clone()),
        };
        window.set_message(result.err().unwrap_or_default().into());
    }

    /// Changes which channels are shown, and saves it.
    fn arrange(&self, change: impl FnOnce(&mut Layout, &[u16])) {
        let ids = self.player.borrow().channel_ids();
        self.change(|layout, _| change(layout, &ids));
    }

    /// Changes the settings of one camera, or of its model, and saves them.
    fn configure(&self, change: impl FnOnce(&mut Camera, Option<&str>, &mut Models)) {
        let Some((id, told)) = self.player.borrow().configured() else { return };
        self.change(|layout, models| {
            change(layout.cameras.entry(id).or_default(), told.as_deref(), models);
        });
    }

    /// Changes a setting of the device itself. It goes on even if the user leaves, as
    /// stopping halfway would be worse.
    fn change_device(self: &Rc<Self>, place: (i32, i32), typed: &str, chosen: i32) {
        let Some(window) = self.window.upgrade() else { return };
        let changes = window.global::<Changes>();
        let asked = self.player.borrow().asked(place, typed, chosen);
        let Some((device, change)) = asked.filter(|_| !changes.get_saving()) else { return };
        changes.set_problem("".into());
        changes.set_saving(true);

        // Where they are looked for, also if it was changed from a view.
        let backups = self.backups(&window, self.owner(change.channel));
        let run = self.hub.run({
            let (device, change) = (device.clone(), change.clone());
            async move {
                let details = device.details().ok_or(Error::Unsupported)?;
                details.change(&change, &|name, data| backups.keep(name, data)).await
            }
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await;
            let Some(window) = this.window.upgrade() else { return };
            let texts = window.global::<Texts>();
            window.global::<Changes>().set_saving(false);
            this.player.borrow_mut().changed(&window, &device, &change, result.is_ok());
            let notice = match result {
                Ok(Changed::Now) => texts.invoke_changed_now(),
                Ok(Changed::AfterRestart) => texts.invoke_changed_later(),
                Err(e) => {
                    this.problem(&window, texts.invoke_cannot_change(language::problem(&texts, &e)))
                }
            };
            window.invoke_show_notice(notice);
        });
    }

    /// The pictures come back as after any lost connection.
    fn restart_device(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else { return };
        let changes = window.global::<Changes>();
        let device = self.player.borrow().device();
        let Some(device) = device.filter(|_| !changes.get_saving()) else { return };
        changes.set_problem("".into());
        changes.set_saving(true);
        let run = self
            .hub
            .run(async move { device.details().ok_or(Error::Unsupported)?.restart().await });
        let this = self.clone();
        self.show(async move {
            let result = run.await;
            let Some(window) = this.window.upgrade() else { return };
            let texts = window.global::<Texts>();
            window.global::<Changes>().set_saving(false);
            let notice = match result {
                Ok(()) => texts.invoke_restarting(),
                Err(e) => this
                    .problem(&window, texts.invoke_cannot_restart(language::problem(&texts, &e))),
            };
            window.invoke_show_notice(notice);
        });
    }

    fn change(&self, change: impl FnOnce(&mut Layout, &mut Models)) {
        let Some(window) = self.window.upgrade() else { return };
        let mut player = self.player.borrow_mut();
        let (mut layout, mut models) = (player.layout().clone(), player.models().clone());
        change(&mut layout, &mut models);
        player.change(&window, layout.clone(), models.clone());

        let result = self.save_layout(layout, models);
        let cannot_save =
            |e: std::io::Error| window.global::<Texts>().invoke_cannot_save(e.to_string().into());
        window.set_message(result.err().map(cannot_save).unwrap_or_default());
    }

    /// Of the device or view that is open.
    fn save_layout(&self, layout: Layout, models: Models) -> std::io::Result<()> {
        let mut registry = self.registry.borrow_mut();
        let Ok(registry) = registry.as_mut() else { return Ok(()) };
        let id = self.current.borrow().clone().unwrap_or_default();
        registry.save_layout(&id, layout, models)
    }

    /// Lists the devices on the local network that the user can add.
    fn search(self: &Rc<Self>, window: &Main) {
        self.stop_search();
        let entries = Rc::new(VecModel::default());
        window.set_found(entries.clone().into());
        window.set_search_error("".into());
        window.set_searching(true);

        let this = self.clone();
        let search = slint::spawn_local(async move {
            let _permit = this.platform.search_permit.as_ref().map(|permit| permit());
            // Dropped, and so cancelled, along with this future.
            let mut search = this.hub.search();
            while let Some((driver, found)) = search.next().await {
                entries.push(this.found_entry(driver, found));
            }
            let Some(window) = this.window.upgrade() else { return };
            for e in search.problems().await {
                log::warn!("search: {e}");
                let texts = window.global::<Texts>();
                let e = language::problem(&texts, &e);
                window.set_search_error(texts.invoke_cannot_search(e));
            }
            window.set_searching(false);
        });
        match search {
            Ok(search) => *self.search.borrow_mut() = Some(search),
            Err(e) => log::error!("{e}"),
        }
    }

    fn stop_search(&self) {
        if let Some(search) = self.search.take() {
            search.abort();
        }
    }

    fn found_entry(&self, driver: &str, found: Found) -> FoundEntry {
        let registry = self.registry.borrow();
        let saved = registry.as_ref().map(Registry::devices).unwrap_or_default();
        FoundEntry {
            known: saved
                .iter()
                .any(|d| d.driver == driver && d.host == found.host && d.port == found.port),
            driver: driver.into(),
            name: found.name.into(),
            address: join_port(&found.host, found.port).into(),
        }
    }

    async fn open_saved(self: Rc<Self>, device: SavedDevice, epoch: u64) -> Option<()> {
        let window = self.window.upgrade()?;
        window.set_message("".into());
        window.set_busy_id(device.id.as_str().into());
        window.set_busy(true);
        let passwords = match self.still(epoch, self.hub.passwords(&device).await)? {
            Ok(Some(passwords)) => passwords,
            Ok(None) => {
                let stored = self.still(epoch, self.stored(&device).await)?;
                let message = window.global::<Texts>().invoke_password_needed();
                self.show_form(&window, form(&device, stored.unwrap_or_default()), &message);
                return None;
            }
            Err(e) => {
                let message = window.global::<Texts>().invoke_password_without_vault(e.into());
                self.show_form(&window, form(&device, Stored::default()), &message);
                return None;
            }
        };
        self.connect_saved(&window, device, passwords, epoch).await
    }

    async fn stored(&self, device: &SavedDevice) -> Result<Stored, String> {
        // With only an account, what may be there is not of the device.
        let only_account = device.host.is_empty() && self.hub.by_account(device);
        let own = !only_account && self.hub.password(&device.id).await?.is_some();
        Ok(Stored { own, account: self.hub.account_password(device).await?.is_some() })
    }

    async fn edit(self: Rc<Self>, device: SavedDevice, epoch: u64) -> Option<()> {
        let stored = self.still(epoch, self.stored(&device).await)?;
        let window = self.window.upgrade()?;
        let (stored, message) = match stored {
            Ok(stored) => (stored, SharedString::new()),
            // Assume there are some: an untouched field must not overwrite them.
            Err(e) => (
                Stored { own: true, account: true },
                window.global::<Texts>().invoke_vault_unavailable(e.into()),
            ),
        };
        self.show_form(&window, form(&device, stored), &message);
        Some(())
    }

    async fn save(self: Rc<Self>, connect: bool, epoch: u64) -> Option<()> {
        let window = self.window.upgrade()?;
        let form = window.get_form();
        let old = self.find(&form.id);
        let device = match self.store(&form, &window.global::<Texts>()) {
            Ok(device) => device,
            Err(e) => {
                window.set_message(e.into());
                return None;
            }
        };
        // From here on the form edits the saved device, even if connecting fails.
        window.set_form(Form { id: device.id.as_str().into(), ..form.clone() });
        self.refresh_list(&window);
        window.set_message("".into());

        let by_account = self.hub.by_account(&device);
        window.set_busy(true);
        let mut warning = SharedString::new();
        let mut passwords = Passwords::default();
        // That of the account first, as it may still be where that of the device goes.
        if by_account {
            let typed = (form.account_password_edited || !form.has_account_password)
                .then(|| form.account_password.to_string());
            let known = match typed {
                Some(typed) => Ok(Some(typed)),
                None => self.hub.account_password(old.as_ref().unwrap_or(&device)).await,
            };
            let known = self.still(epoch, known)?;
            passwords.account = Some(self.known(&window, known, connect)?);
            if let Some(password) = passwords.account.clone().filter(|p| !p.is_empty()) {
                let kept = self.hub.set_password(&account_key(&device.id), password).await;
                if let Err(e) = self.still(epoch, kept)? {
                    warning = window.global::<Texts>().invoke_password_not_kept(e.into());
                }
            }
        }
        let only_account = by_account && device.host.is_empty();
        // Nothing stored and nothing typed means a device without a password.
        if !only_account && (form.password_edited || !form.has_password) {
            passwords.device = form.password.to_string();
            let kept = self.hub.set_password(&device.id, passwords.device.clone()).await;
            if let Err(e) = self.still(epoch, kept)? {
                warning = window.global::<Texts>().invoke_password_not_kept(e.into());
            }
        } else if !only_account {
            let known = self.still(epoch, self.hub.password(&device.id).await)?;
            passwords.device = self.known(&window, known, connect)?;
        }
        if connect {
            return self.connect_saved(&window, device, passwords, epoch).await;
        }
        window.set_busy(false);
        window.set_message(warning);
        self.show_list(&window);
        Some(())
    }

    /// What the vault told. `None` if it did not and there is no going on without it.
    fn known(
        &self,
        window: &Main,
        told: Result<Option<String>, String>,
        needed: bool,
    ) -> Option<String> {
        match told {
            Ok(password) => Some(password.unwrap_or_default()),
            Err(_) if !needed => Some(String::new()),
            Err(e) => {
                let message = window.global::<Texts>().invoke_password_without_vault(e.into());
                self.fail(window, &message);
                None
            }
        }
    }

    fn store(&self, form: &Form, texts: &Texts) -> Result<SavedDevice, String> {
        let mut registry = self.registry.borrow_mut();
        let registry = registry.as_mut().map_err(|e| e.clone())?;
        let old = registry.device(&form.id);
        let driver = match old {
            Some(old) => old.driver.clone(),
            None if !form.driver.is_empty() => form.driver.to_string(),
            None => self.hub.drivers().first().ok_or("no driver")?.id().to_owned(),
        };
        // Only offered by the drivers that reach one.
        let speaker = self.hub.driver(&driver);
        let reaches_cloud = speaker.is_some_and(|d| d.cloud().is_some());
        let by_account = speaker.is_some_and(|d| d.cloud_by_account());
        let draft = Draft {
            driver,
            name: form.name.to_string(),
            address: form.host.to_string(),
            username: form.username.to_string(),
            cloud: form.cloud.to_string(),
            use_cloud: form.use_cloud && reaches_cloud,
            by_account,
            country: form.country.to_string(),
            camera: form.camera.to_string(),
        };
        let mut device = draft.check(old).map_err(|missing| match missing {
            Missing::CloudId => texts.invoke_cloud_id_needed(),
            Missing::Account => texts.invoke_account_needed(),
            Missing::Country => texts.invoke_country_needed(),
            Missing::Address => texts.invoke_address_needed(),
        })?;
        if device.name.is_empty() {
            device.name = texts.invoke_device_in_cloud().into();
        }
        device.id = registry
            .save(device.clone())
            .map_err(|e| texts.invoke_cannot_save(e.to_string().into()))?;
        Ok(device)
    }

    fn remove(self: &Rc<Self>, window: &Main) {
        let Form { id, view, .. } = window.get_form();
        let id = id.to_string();
        if let Ok(registry) = self.registry.borrow_mut().as_mut()
            && let Err(e) = registry.remove(&id)
        {
            let e = e.to_string().into();
            return window.set_message(window.global::<Texts>().invoke_cannot_remove(e));
        }
        if view {
            return self.forget_view(window, &id);
        }
        self.forget_preview(&id);
        window.set_message("".into());
        self.show_list(window);
        self.spawn(|this, epoch| async move {
            let forgotten = this.hub.forget_password(&id).await;
            if let Err(e) = this.still(epoch, forgotten)? {
                let window = this.window.upgrade()?;
                window.set_message(window.global::<Texts>().invoke_password_may_remain(e.into()));
            }
            Some(())
        });
    }

    async fn connect_saved(
        self: &Rc<Self>,
        window: &Main,
        device: SavedDevice,
        passwords: Passwords,
        epoch: u64,
    ) -> Option<()> {
        window.set_busy(true);
        let guard = match &passwords.account {
            Some(account) if device.host.is_empty() => account,
            _ => &passwords.device,
        };
        window.set_weak_password(weak_password(guard));
        let Ok(link) = self.hub.reach(&device, passwords) else {
            self.fail(window, &window.global::<Texts>().invoke_unknown_driver());
            return None;
        };
        match self.connect(link, epoch).await? {
            Ok(connected) => {
                self.show_device(window, connected, Some(&device.id), &device.name, None);
            }
            Err(e @ Error::Auth) if window.get_page() == Page::Devices => {
                self.show_form(
                    window,
                    form(&device, Stored { own: true, account: true }),
                    &e.to_string(),
                );
            }
            Err(e) => self.fail(window, &language::problem(&window.global::<Texts>(), &e)),
        }
        Some(())
    }

    /// `None` once the user moved on.
    fn still<T>(&self, epoch: u64, result: T) -> Option<T> {
        (self.epoch.get() == epoch).then_some(result)
    }

    async fn connect(&self, link: Link, epoch: u64) -> Option<Result<Arc<dyn Device>, Error>> {
        let result = self.hub.connect(link).await;
        self.still(epoch, result)
    }

    fn fail(&self, window: &Main, message: &str) {
        window.set_busy(false);
        window.set_message(message.into());
    }

    /// `id` is that of the saved device or view, if it is one.
    fn show_device(
        self: &Rc<Self>,
        window: &Main,
        device: Arc<dyn Device>,
        id: Option<&str>,
        name: &str,
        focus: Option<usize>,
    ) {
        let id = id.unwrap_or_default();
        self.learn(id, &*device);
        let (layout, models, view) = match &*self.registry.borrow() {
            Ok(r) => (r.layout(id), r.models().clone(), r.view(id).is_some()),
            Err(_) => Default::default(),
        };
        window.set_view(view);
        self.player.borrow_mut().open(window, device, layout, models, focus);
        self.reset_recordings(window);
        *self.current.borrow_mut() = Some(id.to_owned()).filter(|id| !id.is_empty());
        if !id.is_empty() {
            self.want_preview(id.to_owned());
        }
        window.set_message("".into());
        window.set_device_name(name.into());
        self.stop_search();
        window.set_form(Form::default());
        window.set_busy(false);
        window.set_page(Page::Viewer);
    }

    fn show_form(&self, window: &Main, mut form: Form, message: &str) {
        if form.driver.is_empty() {
            let saved = if form.id.is_empty() {
                None
            } else {
                self.find(&form.id).map(|device| device.driver)
            };
            let driver = saved
                .or_else(|| self.hub.drivers().first().map(|d| d.id().to_owned()))
                .unwrap_or_default();
            form.driver = driver.into();
        }
        // A guess, for a new one.
        if form.id.is_empty() && form.country.is_empty() {
            form.country = language::region().into();
        }
        let choice =
            self.hub.drivers().iter().position(|d| d.id() == form.driver.as_str()).unwrap_or(0)
                as i32;
        window.set_driver_choice(choice);
        window.set_busy(false);
        window.set_form(form);
        window.set_message(message.into());
        window.set_page(Page::Form);
    }

    /// Leaves the message alone, for the caller to choose.
    fn show_list(self: &Rc<Self>, window: &Main) {
        self.stop_search();
        // Also drops a typed password.
        window.set_form(Form::default());
        window.set_busy_id("".into());
        self.refresh_list(window);
        window.set_page(Page::Devices);
    }

    fn refresh_list(self: &Rc<Self>, window: &Main) {
        let registry = self.registry.borrow();
        let texts = window.global::<Texts>();
        let entry = |id: &str, name: &str, note: SharedString, channels: usize| SavedEntry {
            id: id.into(),
            name: name.into(),
            note,
            channels: channels as i32,
            picture: self.preview(id),
        };
        let devices = registry.as_ref().map(Registry::devices).unwrap_or_default();
        let devices = devices.iter().map(|d| {
            let address = join_port(&d.host, d.port).into();
            let note = match (d.host.is_empty(), d.use_cloud) {
                (true, _) => texts.invoke_through_cloud(),
                (_, true) => texts.invoke_or_through_cloud(address),
                _ => address,
            };
            entry(&d.id, &d.name, note, d.channels.len())
        });
        window.set_devices(ModelRc::new(VecModel::from_iter(devices)));
        let views = registry.as_ref().map(Registry::views).unwrap_or_default();
        let views = views.iter().map(|v| entry(&v.id, &v.name, self.view_note(&texts, v), 0));
        window.set_views(ModelRc::new(VecModel::from_iter(views)));
    }
}

/// What the list has.
enum Saved {
    Device(SavedDevice),
    View(SavedView),
}

/// A callback about something in the list, by its id.
fn with_id(
    this: &Rc<Devices>,
    action: fn(&Rc<Devices>, &Main, Saved),
) -> impl Fn(SharedString) + 'static {
    let this = this.clone();
    move |id| {
        let saved = this.find(&id).map(Saved::Device);
        let saved = saved.or_else(|| this.find_view(&id).map(Saved::View));
        if let (Some(window), Some(saved)) = (this.window.upgrade(), saved) {
            action(&this, &window, saved);
        }
    }
}

/// Which passwords of a device are known.
#[derive(Clone, Copy, Default)]
struct Stored {
    own: bool,
    account: bool,
}

fn form(device: &SavedDevice, stored: Stored) -> Form {
    // Saved when that of the account was the only user.
    let only_account = device.host.is_empty() && device.cloud.as_ref() == Some(&device.username);
    let username = if only_account { DEFAULT_USER } else { &device.username };
    Form {
        id: device.id.as_str().into(),
        driver: device.driver.as_str().into(),
        name: device.name.as_str().into(),
        host: join_port(&device.host, device.port).into(),
        username: username.into(),
        has_password: stored.own,
        has_account_password: stored.account,
        country: device.cloud_country.as_str().into(),
        camera: device.cloud_camera.as_str().into(),
        use_cloud: device.use_cloud,
        cloud: device.cloud.as_deref().unwrap_or_default().into(),
        ..Default::default()
    }
}

/// The channel in a place of a list, as the window tells it.
fn at(ids: &[u16], i: i32) -> Option<u16> {
    ids.get(usize::try_from(i).ok()?).copied()
}

#[cfg(test)]
mod tests;
