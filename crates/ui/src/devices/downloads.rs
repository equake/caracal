//! Recordings kept as files, one at a time, so as to ask little of the device.

use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use nvr_device::{ChannelId, DateTime, Device};
use nvr_playback::{Clip, Download, Progress};
use slint::ComponentHandle;

use super::Devices;
use crate::{Main, Recordings, Texts, language};

/// In the names of files still being written, and of the parts kept beside them.
const PARTIAL: &str = ".part.mp4";

#[derive(Default)]
pub(super) struct DownloadState {
    current: Option<(Download, Job)>,
    waiting: VecDeque<Job>,
}

struct Job {
    device: Arc<dyn Device>,
    channel: ChannelId,
    clip: Clip,
    /// Of the file, without extension.
    name: String,
    /// As shown.
    what: String,
}

impl Devices {
    pub(super) fn attach_downloads(self: &Rc<Self>, window: &Main) {
        // What a closed app left unfinished.
        let partial = |e: &std::fs::DirEntry| e.file_name().to_string_lossy().contains(PARTIAL);
        if let Ok(entries) = std::fs::read_dir(&self.platform.videos.folder) {
            for entry in entries.flatten().filter(partial) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let recordings = window.global::<Recordings>();
        recordings.on_download({
            let this = self.clone();
            move |i| {
                let state = this.recordings.borrow();
                let (Some(channel), Some(file)) =
                    (state.channel(), usize::try_from(i).ok().and_then(|i| state.file(i)))
                else {
                    return;
                };
                let file = file.clone();
                drop(state);
                this.download(channel, Clip::whole(file));
            }
        });
        recordings.on_download_cut({
            let this = self.clone();
            move || this.download_cut()
        });
        recordings.on_download_changed({
            let this = self.clone();
            move || this.download_changed()
        });
        recordings.on_cancel_download({
            let this = self.clone();
            move || {
                this.downloads.borrow_mut().current = None;
                if let Some(window) = this.window.upgrade() {
                    // How an older one went no longer matters.
                    window.global::<Recordings>().set_download_said("".into());
                }
                this.next_download();
            }
        });
    }

    /// What is between the two marks in the timeline.
    fn download_cut(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else { return };
        let (recordings, texts) = (window.global::<Recordings>(), window.global::<Texts>());
        let Some(channel) = self.player.borrow().enlarged_channel().map(|c| c.id) else { return };
        let (from, to) = (recordings.get_cut_from(), recordings.get_cut_to());
        let clip = self.recordings.borrow().cut(from, to);
        let Some(clip) = clip else {
            return window.invoke_show_notice(texts.invoke_nothing_between());
        };
        recordings.set_cutting(false);
        // The list, which shows how far it is, may be closed.
        if let Some(what) = self.download(channel, clip) {
            window.invoke_show_notice(texts.invoke_downloading(what.into()));
        }
    }

    /// After those asked before. Returns what it is, as shown.
    fn download(self: &Rc<Self>, channel: ChannelId, clip: Clip) -> Option<String> {
        let (Some(window), Some(device)) = (self.window.upgrade(), self.player.borrow().device())
        else {
            return None;
        };
        let camera = window.get_focused().name;
        let device_name = window.get_device_name();
        let time = |t: &DateTime| format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second);
        let (start, end) = clip.times();
        let what = format!("{camera} · {} – {}", time(&start), time(&end));
        let at = format!(
            "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
            start.year, start.month, start.day, start.hour, start.minute, start.second
        );
        let name = file_name(&device_name, &camera, &at);
        {
            let mut state = self.downloads.borrow_mut();
            let same = |job: &Job| job.channel == channel && job.clip == clip;
            if state.current.as_ref().is_some_and(|(_, job)| same(job))
                || state.waiting.iter().any(same)
            {
                return Some(what);
            }
            let shown = what.clone();
            state.waiting.push_back(Job { device, channel, clip, name, what });
            drop(state);
            if self.downloads.borrow().current.is_none() {
                self.next_download();
            } else {
                self.show_downloads();
            }
            Some(shown)
        }
    }

    fn next_download(self: &Rc<Self>) {
        let job = self.downloads.borrow_mut().waiting.pop_front();
        if let Some(job) = job {
            let videos = &self.platform.videos;
            // Without it, the download fails and says why.
            if let Err(e) = std::fs::create_dir_all(&videos.folder) {
                log::warn!("{}: {e}", videos.folder.display());
            }
            let path = videos.folder.join(format!("{}{PARTIAL}", job.name));
            let (keep, name) = (videos.keep.clone(), job.name.clone());
            let weak = self.window.clone();
            let changed = move || {
                let _ = weak
                    .upgrade_in_event_loop(|w| w.global::<Recordings>().invoke_download_changed());
            };
            let download = Download::start(
                &self.platform.runtime,
                job.device.clone(),
                job.channel,
                job.clip.clone(),
                path,
                move |file| keep(&name, file),
                changed,
            );
            self.downloads.borrow_mut().current = Some((download, job));
        }
        self.show_downloads();
    }

    /// When the download goes on, ends or fails.
    fn download_changed(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else { return };
        let progress = self.downloads.borrow().current.as_ref().map(|(d, _)| d.progress());
        let texts = window.global::<Texts>();
        let said = match progress {
            Some(Progress::Done(place)) => {
                texts.invoke_video_saved(place.display().to_string().into())
            }
            Some(Progress::Failed(problem)) => {
                texts.invoke_cannot_download(language::problem(&texts, problem))
            }
            _ => return self.show_downloads(),
        };
        window.global::<Recordings>().set_download_said(said.clone());
        window.invoke_show_notice(said);
        self.downloads.borrow_mut().current = None;
        self.next_download();
    }

    fn show_downloads(&self) {
        let Some(window) = self.window.upgrade() else { return };
        let recordings = window.global::<Recordings>();
        let state = self.downloads.borrow();
        let (what, done) = match &state.current {
            Some((download, job)) => {
                let done = match download.progress() {
                    Progress::Running(done) => done,
                    _ => 1.0,
                };
                (job.what.clone(), done)
            }
            None => (String::new(), 0.0),
        };
        recordings.set_download_what(what.into());
        recordings.set_download_done(done);
        recordings.set_download_waiting(state.waiting.len() as i32);
    }
}

/// Of the device, the camera and when it was recorded, as file names take them.
fn file_name(device: &str, camera: &str, at: &str) -> String {
    let clean = |name: &str| -> String {
        let safe = |c: char| if c.is_alphanumeric() || " -_".contains(c) { c } else { '_' };
        name.trim().chars().take(40).map(safe).collect()
    };
    format!("{} {} {at}", clean(device), clean(camera)).trim_start().to_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn file_names_are_safe() {
        let at = "2026-12-17 09-05-03";
        assert_eq!(super::file_name("Casa", "Portão 1", at), "Casa Portão 1 2026-12-17 09-05-03");
        let name = super::file_name("../..\\a", &"x/".repeat(500), at);
        assert!(name.len() < 120 && !name.contains(['/', '\\', '.']), "{name}");
    }
}
