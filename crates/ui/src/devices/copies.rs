//! Whole copies of the settings of a device, and putting one back.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use nvr_device::{Changed, Device, Error, Part};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use super::Devices;
use crate::{Changes, Copies, CopyPart, Main, Texts, details, language};

#[derive(Default)]
pub(super) struct CopyState {
    /// Newest first, as shown.
    saved: Vec<PathBuf>,
    open: Option<Open>,
}

/// The copy compared with the device.
struct Open {
    device: Arc<dyn Device>,
    data: Arc<Vec<u8>>,
    parts: Vec<Part>,
}

impl Devices {
    pub(super) fn attach_copies(self: &Rc<Self>, window: &Main) {
        let copies = window.global::<Copies>();
        copies.on_save({
            let this = self.clone();
            move || this.save_copy()
        });
        copies.on_list({
            let this = self.clone();
            move || this.list_copies()
        });
        copies.on_compare({
            let this = self.clone();
            move |i| this.compare_copy(i)
        });
        copies.on_choose({
            let this = self.clone();
            move |i, chosen| this.choose_part(i, chosen)
        });
        copies.on_put_back({
            let this = self.clone();
            move || this.put_back_copy()
        });
    }

    /// When the details of the device are shown.
    pub(super) fn open_copies(&self, window: &Main) {
        let device = self.player.borrow().device();
        let can = device.as_ref().and_then(|d| d.details()).is_some_and(|d| d.copies());
        let copies = window.global::<Copies>();
        copies.set_can(can);
        copies.set_open(-1);
        copies.set_parts(ModelRc::default());
        *self.copies.borrow_mut() = CopyState::default();
    }

    /// Where copies of the device being watched go, and its name there.
    pub(super) fn backups(&self, window: &Main) -> (PathBuf, String) {
        let folder = self.platform.registry.with_file_name("backups");
        let whose = self.current.borrow().clone();
        (folder, whose.unwrap_or_else(|| format!("at {}", window.get_device_name())))
    }

    fn save_copy(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else { return };
        let changes = window.global::<Changes>();
        let device = self.player.borrow().device();
        let Some(device) = device.filter(|_| !changes.get_saving()) else { return };
        changes.set_problem("".into());
        changes.set_saving(true);
        let (folder, whose) = self.backups(&window);
        let run = self.platform.runtime.spawn(async move {
            let data = device.details().ok_or(Error::Unsupported)?.copy().await?;
            let path = nvr_core::save_copy(&folder, &whose, &now(), &data)
                .map_err(|e| Error::Protocol(e.to_string()))?;
            log::info!("settings copied to {}", path.display());
            Ok::<_, Error>(())
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())));
            let Some(window) = this.window.upgrade() else { return };
            let texts = window.global::<Texts>();
            window.global::<Changes>().set_saving(false);
            let notice = match result {
                Ok(()) => texts.invoke_copy_saved(),
                Err(e) => {
                    this.problem(&window, texts.invoke_cannot_copy(language::problem(&texts, &e)))
                }
            };
            window.invoke_show_notice(notice);
        });
    }

    fn list_copies(&self) {
        let Some(window) = self.window.upgrade() else { return };
        let (folder, whose) = self.backups(&window);
        let found = nvr_core::copies(&folder, &whose);
        let shown: Vec<SharedString> = found.iter().map(|(at, _)| shown_time(at).into()).collect();
        window.global::<Copies>().set_saved(ModelRc::new(VecModel::from(shown)));
        let mut state = self.copies.borrow_mut();
        state.saved = found.into_iter().map(|(_, path)| path).collect();
        state.open = None;
    }

    fn compare_copy(self: &Rc<Self>, i: i32) {
        let Some(window) = self.window.upgrade() else { return };
        let copies = window.global::<Copies>();
        let path = usize::try_from(i).ok().and_then(|i| self.copies.borrow().saved.get(i).cloned());
        let device = self.player.borrow().device();
        let (Some(path), Some(device)) = (path, device) else { return };
        copies.set_open(i);
        copies.set_comparing(true);
        copies.set_parts(ModelRc::default());
        copies.set_text("".into());
        self.copies.borrow_mut().open = None;
        let run = self.platform.runtime.spawn({
            let device = device.clone();
            async move {
                let data = std::fs::read(&path)?;
                let parts = device.details().ok_or(Error::Unsupported)?.compare(&data).await?;
                Ok::<_, Error>((data, parts))
            }
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())));
            let Some(window) = this.window.upgrade() else { return };
            let (copies, texts) = (window.global::<Copies>(), window.global::<Texts>());
            // Another one was chosen in the meantime.
            if copies.get_open() != i || !this.is_shown(&device) {
                return;
            }
            copies.set_comparing(false);
            match result {
                Ok((data, parts)) => {
                    let rows: Vec<CopyPart> = parts
                        .iter()
                        .map(|p| CopyPart { text: part_text(&texts, p), chosen: true })
                        .collect();
                    copies.set_text(if parts.is_empty() {
                        texts.invoke_copy_same()
                    } else {
                        texts.invoke_copy_differs()
                    });
                    copies.set_parts(ModelRc::new(VecModel::from(rows)));
                    let data = Arc::new(data);
                    this.copies.borrow_mut().open = Some(Open { device, data, parts });
                }
                Err(e) => {
                    copies.set_text(texts.invoke_cannot_compare(language::problem(&texts, &e)))
                }
            }
        });
    }

    fn choose_part(&self, i: i32, chosen: bool) {
        let Some(window) = self.window.upgrade() else { return };
        let parts = window.global::<Copies>().get_parts();
        let Ok(i) = usize::try_from(i) else { return };
        if let Some(mut row) = parts.row_data(i) {
            row.chosen = chosen;
            parts.set_row_data(i, row);
        }
    }

    fn put_back_copy(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else { return };
        let (changes, copies) = (window.global::<Changes>(), window.global::<Copies>());
        let rows = copies.get_parts();
        let state = self.copies.borrow();
        let Some(open) = state.open.as_ref().filter(|_| !changes.get_saving()) else { return };
        if !self.is_shown(&open.device) {
            return;
        }
        let ids: Vec<String> = open
            .parts
            .iter()
            .enumerate()
            .filter(|(i, _)| rows.row_data(*i).is_some_and(|r| r.chosen))
            .map(|(_, p)| p.id.clone())
            .collect();
        if ids.is_empty() {
            return;
        }
        changes.set_problem("".into());
        changes.set_saving(true);
        let (folder, whose) = self.backups(&window);
        let (device, data) = (open.device.clone(), open.data.clone());
        drop(state);
        let run = self.platform.runtime.spawn(async move {
            let keep = |name: &str, old: &[u8]| {
                let path = nvr_core::keep(&folder, &whose, &now(), name, old)?;
                log::info!("old settings kept in {}", path.display());
                Ok(())
            };
            let details = device.details().ok_or(Error::Unsupported)?;
            details.put_back(&data, &ids, &keep).await
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())));
            let Some(window) = this.window.upgrade() else { return };
            let texts = window.global::<Texts>();
            window.global::<Changes>().set_saving(false);
            let notice = match result {
                Ok(done) => {
                    let failed: Vec<_> = done
                        .iter()
                        .filter_map(|(id, r)| r.as_ref().err().map(|e| (id, e)))
                        .map(|(id, e)| format!("{id}: {}", language::problem(&texts, e)))
                        .collect();
                    let later = done.iter().any(|(_, r)| matches!(r, Ok(Changed::AfterRestart)));
                    if !failed.is_empty() {
                        this.problem(
                            &window,
                            texts.invoke_cannot_put_back(failed.join("; ").into()),
                        )
                    } else if later {
                        texts.invoke_put_back_later()
                    } else {
                        texts.invoke_put_back()
                    }
                }
                Err(e) => this
                    .problem(&window, texts.invoke_cannot_put_back(language::problem(&texts, &e))),
            };
            window.invoke_show_notice(notice);
            // What is shown about the device may have changed, and the panel closes then.
            window.global::<Copies>().set_open(-1);
            this.player.borrow_mut().read_details(&window, None);
        });
    }

    pub(super) fn is_shown(&self, device: &Arc<dyn Device>) -> bool {
        self.player.borrow().device().is_some_and(|d| Arc::ptr_eq(&d, device))
    }

    fn problem(&self, window: &Main, problem: SharedString) -> SharedString {
        window.global::<Changes>().set_problem(problem.clone());
        problem
    }

    pub(super) fn show(&self, task: impl std::future::Future<Output = ()> + 'static) {
        if let Err(e) = slint::spawn_local(task) {
            log::error!("{e}");
        }
    }
}

/// Sorts well, and has no characters that file names do not take.
fn now() -> String {
    chrono::Local::now().format("%Y-%m-%d %H-%M-%S%.3f").to_string()
}

/// `2026-12-17 14-05-09.123` as `2026-12-17 14:05:09`.
fn shown_time(at: &str) -> String {
    let Some((day, time)) = at.split_once(' ') else { return at.into() };
    let time = time.split('.').next().unwrap_or(time).replace('-', ":");
    format!("{day} {time}")
}

fn part_text(t: &Texts, part: &Part) -> SharedString {
    let what = match part.topic {
        Some(topic) => details::title(t, topic),
        None => t.invoke_other_part(part.id.as_str().into()),
    };
    let what = match part.channel {
        Some(n) => t.invoke_part_of_camera(what, i32::from(n.0) + 1),
        None => what,
    };
    t.invoke_part(what, i32::try_from(part.differences).unwrap_or(i32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(shown_time("2026-12-17 14-05-09.123"), "2026-12-17 14:05:09");
        assert_eq!(shown_time("odd"), "odd");
    }
}
