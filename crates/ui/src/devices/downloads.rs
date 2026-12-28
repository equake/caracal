//! Asking for recordings to be kept as files, and how far that is.

use std::rc::Rc;

use nvr_core::media_name;
use nvr_device::{ChannelId, time_of_day};
use nvr_playback::{Clip, Job, Progress};
use slint::ComponentHandle;

use super::Devices;
use crate::{Main, Recordings, Texts, language};

impl Devices {
    pub(super) fn attach_downloads(self: &Rc<Self>, window: &Main) {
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
                this.downloads.borrow_mut().cancel();
                if let Some(window) = this.window.upgrade() {
                    // How an older one went no longer matters.
                    window.global::<Recordings>().set_download_said("".into());
                }
                this.show_downloads();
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
        // Unless it had more to tell.
        if let Some((what, false)) = self.download(channel, clip) {
            window.invoke_show_notice(texts.invoke_downloading(what.into()));
        }
    }

    /// After those asked before. Returns what it is, as shown, and whether what was playing had
    /// to stop for it.
    fn download(self: &Rc<Self>, channel: ChannelId, clip: Clip) -> Option<(String, bool)> {
        let (Some(window), Some(device)) = (self.window.upgrade(), self.player.borrow().device())
        else {
            return None;
        };
        let camera = window.get_focused().name;
        let device_name = window.get_device_name();
        let (start, end) = clip.times();
        let what = format!("{camera} · {} – {}", time_of_day(start), time_of_day(end));
        let name = media_name(&device_name, &camera, start);
        let one = device.recordings().is_some_and(|r| r.one_at_a_time(channel));
        let playing = {
            let player = self.player.borrow();
            player.replay().is_some() && player.enlarged_channel().is_some_and(|c| c.id == channel)
        };
        if one && playing {
            self.player.borrow_mut().set_replay(&window, None);
            let texts = window.global::<Texts>();
            window.invoke_show_notice(texts.invoke_downloading_instead(what.clone().into()));
        }
        let job = Job { device, channel, clip, name, what: what.clone() };
        self.downloads.borrow_mut().add(job);
        self.show_downloads();
        Some((what, one && playing))
    }

    /// When the download goes on, ends or fails.
    fn download_changed(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else { return };
        let ended = self.downloads.borrow_mut().advance();
        let texts = window.global::<Texts>();
        let said = match ended {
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
        self.show_downloads();
    }

    fn show_downloads(&self) {
        let Some(window) = self.window.upgrade() else { return };
        let recordings = window.global::<Recordings>();
        let downloads = self.downloads.borrow();
        let (what, done) = downloads.current().unwrap_or_default();
        recordings.set_download_what(what.into());
        recordings.set_download_done(done);
        recordings.set_download_waiting(downloads.waiting() as i32);
    }
}
