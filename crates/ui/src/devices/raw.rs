//! The settings as the device keeps them, as text.

use nvr_device::{Changed, Error};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;

use super::Devices;
use crate::{Changes, Main, Raw, Texts, language};

#[derive(Default)]
pub(super) struct RawState {
    names: Vec<String>,
    /// The name being edited, and its text as the device had it.
    open: Option<(String, String)>,
}

impl Devices {
    pub(super) fn attach_raw(self: &Rc<Self>, window: &Main) {
        let raw = window.global::<Raw>();
        raw.on_open({
            let this = self.clone();
            move || this.raw_names()
        });
        raw.on_choose({
            let this = self.clone();
            move |i| this.raw_read(i)
        });
        raw.on_check({
            let this = self.clone();
            move || _ = this.raw_check()
        });
        raw.on_write({
            let this = self.clone();
            move || this.raw_write()
        });
        raw.on_undo({
            let this = self.clone();
            move || {
                let Some(window) = this.window.upgrade() else { return };
                let raw = window.global::<Raw>();
                if let Some((_, text)) = &this.raw.borrow().open {
                    raw.set_text(text.into());
                }
                raw.set_checked(false);
                raw.set_problem("".into());
            }
        });
    }

    /// When the details of the device are shown.
    pub(super) fn open_raw(&self, window: &Main) {
        let device = self.player.borrow().device();
        let raw = window.global::<Raw>();
        raw.set_can(device.as_ref().is_some_and(|d| d.raw().is_some()));
        raw.set_showing(false);
        self.reset_raw(window);
    }

    fn reset_raw(&self, window: &Main) {
        let raw = window.global::<Raw>();
        raw.set_names(ModelRc::default());
        raw.set_chosen(-1);
        raw.set_text("".into());
        raw.set_checked(false);
        raw.set_problem("".into());
        *self.raw.borrow_mut() = RawState::default();
    }

    fn raw_names(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else { return };
        let Some(device) = self.player.borrow().device() else { return };
        self.reset_raw(&window);
        window.global::<Raw>().set_reading(true);
        let run = self.platform.runtime.spawn({
            let device = device.clone();
            async move { device.raw().ok_or(Error::Unsupported)?.names().await }
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())));
            let Some(window) = this.window.upgrade() else { return };
            if !this.is_shown(&device) {
                return;
            }
            let (raw, texts) = (window.global::<Raw>(), window.global::<Texts>());
            raw.set_reading(false);
            match result {
                Ok(names) => {
                    let shown: Vec<SharedString> = names.iter().map(Into::into).collect();
                    raw.set_names(ModelRc::new(VecModel::from(shown)));
                    this.raw.borrow_mut().names = names;
                }
                Err(e) => {
                    raw.set_problem(texts.invoke_cannot_read_setting(language::problem(&texts, &e)))
                }
            }
        });
    }

    fn raw_read(self: &Rc<Self>, i: i32) {
        let Some(window) = self.window.upgrade() else { return };
        let name = usize::try_from(i).ok().and_then(|i| self.raw.borrow().names.get(i).cloned());
        let (Some(name), Some(device)) = (name, self.player.borrow().device()) else { return };
        let raw = window.global::<Raw>();
        raw.set_chosen(i);
        raw.set_reading(true);
        raw.set_text("".into());
        raw.set_checked(false);
        raw.set_problem("".into());
        self.raw.borrow_mut().open = None;
        let run = self.platform.runtime.spawn({
            let (device, name) = (device.clone(), name.clone());
            async move { device.raw().ok_or(Error::Unsupported)?.read(&name).await }
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())));
            let Some(window) = this.window.upgrade() else { return };
            let (raw, texts) = (window.global::<Raw>(), window.global::<Texts>());
            // Another one was chosen in the meantime.
            if raw.get_chosen() != i || !this.is_shown(&device) {
                return;
            }
            raw.set_reading(false);
            match result {
                Ok(text) => {
                    raw.set_text(text.as_str().into());
                    this.raw.borrow_mut().open = Some((name, text));
                }
                Err(e) => {
                    raw.set_problem(texts.invoke_cannot_read_setting(language::problem(&texts, &e)))
                }
            }
        });
    }

    /// Shows what would change. Returns whether something would, and may.
    fn raw_check(&self) -> bool {
        let Some(window) = self.window.upgrade() else { return false };
        let (raw, texts) = (window.global::<Raw>(), window.global::<Texts>());
        let Some(device) = self.player.borrow().device() else { return false };
        let state = self.raw.borrow();
        let (Some((_, from)), Some(editor)) = (&state.open, device.raw()) else { return false };
        match editor.compare(from, &raw.get_text()) {
            Ok(changes) => {
                let lines: Vec<SharedString> = changes
                    .iter()
                    .map(|c| format!("{}: {} → {}", c.at, c.from, c.to).into())
                    .collect();
                raw.set_changes(ModelRc::new(VecModel::from(lines)));
                raw.set_problem("".into());
                raw.set_checked(true);
                !changes.is_empty()
            }
            Err(e) => {
                raw.set_changes(ModelRc::default());
                raw.set_checked(false);
                raw.set_problem(language::problem(&texts, &e));
                false
            }
        }
    }

    fn raw_write(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else { return };
        let (changes, raw) = (window.global::<Changes>(), window.global::<Raw>());
        // The text may have changed since it was checked.
        if changes.get_saving() || !self.raw_check() {
            return;
        }
        let Some(device) = self.player.borrow().device() else { return };
        let Some((name, from)) = self.raw.borrow().open.clone() else { return };
        let to = raw.get_text().to_string();
        changes.set_saving(true);
        let (folder, whose) = self.backups(&window);
        let run = self.platform.runtime.spawn({
            let device = device.clone();
            async move {
                let keep = |kept: &str, old: &[u8]| {
                    let at = chrono::Local::now().format("%Y-%m-%d %H-%M-%S%.3f").to_string();
                    let path = nvr_core::keep(&folder, &whose, &at, kept, old)?;
                    log::info!("old settings kept in {}", path.display());
                    Ok(())
                };
                device.raw().ok_or(Error::Unsupported)?.write(&name, &from, &to, &keep).await
            }
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())));
            let Some(window) = this.window.upgrade() else { return };
            let (raw, texts) = (window.global::<Raw>(), window.global::<Texts>());
            window.global::<Changes>().set_saving(false);
            let notice = match &result {
                Ok(Changed::Now) => texts.invoke_changed_now(),
                Ok(Changed::AfterRestart) => texts.invoke_changed_later(),
                Err(e) => {
                    let problem = texts.invoke_cannot_change(language::problem(&texts, e));
                    raw.set_problem(problem.clone());
                    problem
                }
            };
            window.invoke_show_notice(notice);
            // The edits stay if it failed.
            if result.is_ok() && this.is_shown(&device) {
                // As the device has it now, and the other settings too.
                this.raw_read(raw.get_chosen());
                this.player.borrow_mut().read_details(&window, None);
            }
        });
    }
}
