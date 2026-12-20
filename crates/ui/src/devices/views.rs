//! Views: channels of any of the devices, watched as if they were of one.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use nvr_core::{Member, Place, Registry, SavedDevice, SavedView, Source, VirtualDevice};
use nvr_device::{ChannelId, Device, Driver, Endpoint, Error};
use slint::{ComponentHandle, Model, SharedString, VecModel};

use super::Devices;
use crate::{Form, Main, Page, SourceEntry, Texts, language};

#[derive(Default)]
pub(super) struct ViewState {
    /// The one being watched.
    open: Option<Arc<VirtualDevice>>,
    /// The one in the form.
    draft: SavedView,
    /// What each row of the form is about.
    rows: Vec<Row>,
    shown: Rc<VecModel<SourceEntry>>,
    /// About the devices whose channels are not known yet, by id.
    asking: HashMap<String, SharedString>,
}

#[derive(Clone)]
enum Row {
    Heading,
    Channel(Source),
    /// The position of its slot.
    Vacant(usize),
}

impl Devices {
    pub(super) fn attach_views(self: &Rc<Self>, window: &Main) {
        window.set_sources(self.views.borrow().shown.clone().into());
        window.on_choose_source({
            let this = self.clone();
            move |i| this.choose_source(i)
        });
        window.on_members_changed({
            let this = self.clone();
            move || this.members_changed()
        });
    }

    pub(super) fn find_view(&self, id: &str) -> Option<SavedView> {
        self.registry.borrow().as_ref().ok()?.view(id).cloned()
    }

    /// The view being watched, if it is one.
    pub(super) fn current_view(&self) -> Option<SavedView> {
        self.find_view(self.current.borrow().as_deref()?)
    }

    pub(super) fn close_view(&self) {
        self.views.borrow_mut().open = None;
    }

    /// The saved device that a channel of what is being watched belongs to.
    pub(super) fn owner(&self, channel: Option<ChannelId>) -> Option<String> {
        let view = self.current_view()?;
        let slot = view.slots.into_iter().find(|s| Some(s.id) == channel.map(|c| c.0))?;
        Some(slot.source?.device)
    }

    /// The form for a view, or for a new one.
    pub(super) fn edit_view(self: &Rc<Self>, window: &Main, view: SavedView) {
        let epoch = self.advance();
        let form = Form {
            id: view.id.as_str().into(),
            view: true,
            name: view.name.as_str().into(),
            per_page: view.layout.page_size().into(),
            ..Default::default()
        };
        {
            let mut state = self.views.borrow_mut();
            state.draft = view;
            state.asking.clear();
        }
        self.show_form(window, form, "");
        self.list_sources(window);
        self.ask_channels(window, epoch);
    }

    /// Of the devices that never told theirs.
    fn ask_channels(self: &Rc<Self>, window: &Main, epoch: u64) {
        let registry = self.registry.borrow();
        let all = registry.as_ref().map(Registry::devices).unwrap_or_default();
        for device in all.iter().filter(|d| d.channels.is_empty()).cloned() {
            let (this, id) = (self.clone(), device.id.clone());
            let connecting = window.global::<Texts>().invoke_connecting();
            self.views.borrow_mut().asking.insert(id.clone(), connecting);
            let ask = async move {
                let told = match this.link(&device, epoch).await? {
                    Ok((driver, endpoint)) => this.connect(driver, endpoint, epoch).await?,
                    Err(e) => Err(e),
                };
                let window = this.window.upgrade()?;
                match told {
                    Ok(device) => {
                        this.views.borrow_mut().asking.remove(&id);
                        this.learn(&id, &*device);
                    }
                    Err(e) => {
                        let problem = language::problem(&window.global::<Texts>(), &e);
                        this.views.borrow_mut().asking.insert(id, problem);
                    }
                }
                this.list_sources(&window);
                Some(())
            };
            self.show(async {
                ask.await;
            });
        }
        drop(registry);
        self.list_sources(window);
    }

    /// Every channel there is to choose from, and where those chosen are in the view.
    fn list_sources(&self, window: &Main) {
        let registry = self.registry.borrow();
        let Ok(registry) = registry.as_ref() else { return };
        let texts = window.global::<Texts>();
        let mut state = self.views.borrow_mut();
        let state = &mut *state;
        let slots = &state.draft.slots;
        let order = state.draft.layout.arrange(&state.draft.ids());
        let place = |slot: usize| order.iter().position(|(i, _)| *i == slot).map_or(0, |p| p + 1);
        let heading = |text: SharedString, note: SharedString| {
            (Row::Heading, SourceEntry { heading: true, text, note, place: 0 })
        };
        let choice = |row, name: String, place: usize| {
            let entry =
                SourceEntry { text: name.into(), place: place as i32, ..Default::default() };
            (row, entry)
        };
        let mut all = vec![];
        if slots.iter().any(|s| s.source.is_none()) {
            all.push(heading(texts.invoke_vacant(), "".into()));
        }
        for (i, slot) in slots.iter().enumerate().filter(|(_, s)| s.source.is_none()) {
            all.push(choice(Row::Vacant(i), slot.was.clone(), place(i)));
        }
        for device in registry.devices() {
            let note = state.asking.get(&device.id).cloned().unwrap_or_default();
            all.push(heading(device.name.as_str().into(), note));
            let mut channels: Vec<u16> = device.channels.iter().map(|c| c.id).collect();
            // Chosen before, and not told any more.
            let here = slots.iter().filter_map(|s| s.source.as_ref());
            for source in here.filter(|s| s.device == device.id) {
                if !channels.contains(&source.channel) {
                    channels.push(source.channel);
                }
            }
            for channel in channels {
                let source = Source { device: device.id.clone(), channel };
                let slot = slots.iter().position(|s| s.source.as_ref() == Some(&source));
                let name = registry.channel_name(&source);
                all.push(choice(Row::Channel(source), name, slot.map_or(0, place)));
            }
        }
        let (rows, entries): (Vec<_>, Vec<_>) = all.into_iter().unzip();
        state.rows = rows;
        if state.shown.row_count() == entries.len() {
            for (i, entry) in entries.into_iter().enumerate() {
                if state.shown.row_data(i).as_ref() != Some(&entry) {
                    state.shown.set_row_data(i, entry);
                }
            }
        } else {
            state.shown.set_vec(entries);
        }
        window.set_chosen_sources(state.draft.slots.len() as i32);
    }

    /// Puts a channel in the view being edited, or takes it out.
    fn choose_source(&self, row: i32) {
        let Some(window) = self.window.upgrade() else { return };
        {
            let mut state = self.views.borrow_mut();
            let row = usize::try_from(row).ok().and_then(|i| state.rows.get(i)).cloned();
            match row {
                Some(Row::Channel(source)) => state.draft.toggle(source),
                Some(Row::Vacant(slot)) => state.draft.remove(slot),
                Some(Row::Heading) | None => return,
            }
        }
        self.list_sources(&window);
    }

    pub(super) async fn save_view(self: Rc<Self>, connect: bool, epoch: u64) -> Option<()> {
        let window = self.window.upgrade()?;
        let form = window.get_form();
        let texts = window.global::<Texts>();
        let mut view = self.views.borrow().draft.clone();
        if view.slots.is_empty() {
            return None;
        }
        view.layout.per_page = u16::try_from(form.per_page).unwrap_or(0);
        let saved = match self.registry.borrow_mut().as_mut() {
            Ok(registry) => {
                view.name = match form.name.trim() {
                    "" => texts.invoke_view_name(registry.views().len() as i32 + 1).into(),
                    name => name.to_owned(),
                };
                registry
                    .save_view(view.clone())
                    .map_err(|e| texts.invoke_cannot_save(e.to_string().into()))
            }
            Err(e) => Err(e.as_str().into()),
        };
        match saved {
            Ok(id) => view.id = id,
            Err(e) => {
                window.set_message(e);
                return None;
            }
        }
        if connect {
            return self.open_view(view, epoch).await;
        }
        self.leave(&window);
        Some(())
    }

    /// Each device is connected by whatever needs it, so that one that is away only stops
    /// its own channels.
    pub(super) async fn open_view(self: Rc<Self>, view: SavedView, epoch: u64) -> Option<()> {
        let window = self.window.upgrade()?;
        window.set_message("".into());
        window.set_busy_id(view.id.as_str().into());
        window.set_busy(true);
        let mut wanted: Vec<SavedDevice> = vec![];
        for source in view.slots.iter().filter_map(|s| s.source.as_ref()) {
            if wanted.iter().all(|d| d.id != source.device) {
                wanted.extend(self.find(&source.device));
            }
        }
        let (mut members, mut locked) = (vec![], vec![]);
        for device in &wanted {
            let link = self.link(device, epoch).await?;
            if matches!(link, Err(Error::Auth)) {
                locked.push(device.name.as_str());
            }
            let weak = self.window.clone();
            let connected =
                move || drop(weak.upgrade_in_event_loop(|w| w.invoke_members_changed()));
            let (id, name) = (device.id.clone(), device.name.clone());
            members.push(Arc::new(Member::new(id, name, link, connected)));
        }
        let places = {
            let registry = self.registry.borrow();
            let registry = registry.as_ref().ok()?;
            let place = |slot: &nvr_core::Slot| {
                let member = |s: &Source| {
                    let i = wanted.iter().position(|d| d.id == s.device)?;
                    Some((i, ChannelId(s.channel)))
                };
                Place {
                    id: ChannelId(slot.id),
                    name: slot
                        .source
                        .as_ref()
                        .map_or_else(|| slot.was.clone(), |s| registry.channel_name(s)),
                    from: slot.source.as_ref().and_then(member),
                }
            };
            view.slots.iter().map(place).collect()
        };
        let device = Arc::new(VirtualDevice::new(places, members));
        self.views.borrow_mut().open = Some(device.clone());
        window.set_weak_password(false);
        self.show_device(&window, device, Some(&view.id), &view.name, None);
        if !locked.is_empty() {
            let names = locked.join(", ");
            window
                .invoke_show_notice(window.global::<Texts>().invoke_passwords_needed(names.into()));
        }
        Some(())
    }

    /// How to connect to a saved device without asking anything. `Auth` if its password is
    /// not known.
    async fn link(
        &self,
        device: &SavedDevice,
        epoch: u64,
    ) -> Option<Result<(Arc<dyn Driver>, Endpoint), Error>> {
        let Some(driver) = self.driver(device) else { return Some(Err(Error::Unsupported)) };
        let password = self.password(&device.id, epoch).await?;
        let password = password.ok().flatten().ok_or(Error::Auth);
        Some(password.map(|password| (driver, super::endpoint(device, password))))
    }

    /// One of the devices of the view connected, and told its channels.
    fn members_changed(&self) {
        let Some(window) = self.window.upgrade() else { return };
        let Some(view) = self.views.borrow().open.clone() else { return };
        for member in view.members() {
            if let Some(device) = member.connected() {
                self.learn(&member.id, &**device);
            }
        }
        let view = Arc::new(view.refreshed());
        self.views.borrow_mut().open = Some(view.clone());
        self.player.borrow_mut().refresh(&window, view);
    }

    /// Keeps the channels of a device, for choosing them without connecting, and the cloud
    /// number, for the user to turn the cloud on without having to find it.
    pub(super) fn learn(&self, id: &str, device: &dyn Device) {
        if let Ok(registry) = self.registry.borrow_mut().as_mut()
            && let Err(e) = registry.learn(id, device.info())
        {
            log::warn!("could not keep the channels of the device: {e}");
        }
    }

    pub(super) fn view_note(&self, texts: &Texts, view: &SavedView) -> SharedString {
        let vacant = view.slots.iter().filter(|s| s.source.is_none()).count() as i32;
        let channels = view.slots.len() as i32 - vacant;
        match vacant {
            0 => texts.invoke_channel_count(channels),
            _ => texts.invoke_channel_count_vacant(channels, vacant),
        }
    }

    /// Takes the view out of the list. The devices stay as they are.
    pub(super) fn forget_view(self: &Rc<Self>, window: &Main, id: &str) {
        self.forget_preview(id);
        self.leave(window);
    }

    /// Back from the form to the view it was opened from, if any.
    pub(super) fn leave_form(self: &Rc<Self>, window: &Main) {
        window.set_message("".into());
        if self.player.borrow().device().is_some() {
            window.set_form(Form::default());
            window.set_page(Page::Viewer);
        } else {
            self.show_list(window);
        }
    }
}
