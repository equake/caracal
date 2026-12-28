//! What the device recorded from the enlarged camera.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use chrono::{Datelike, NaiveDate};
use nvr_core::{Day, day_start};
use nvr_device::{
    ChannelId, DateTime, Device, Error, Moment, Recording, RecordingKind, time_of_day,
};
use nvr_playback::Clip;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::Devices;
use crate::player::{Player, Replay};
use crate::{DaySpan, FileRow, Main, Recordings, Texts, language};

#[derive(Default)]
pub(super) struct RecordingState {
    channel: Option<ChannelId>,
    year: i32,
    month: u32,
    /// Counts what was asked: answers to older questions are dropped.
    asked: u64,
    asked_month: u64,
    asked_event: u64,
    /// Of the chosen day.
    files: Vec<Recording>,
    /// What past months and days had, while the device is open: they only change when the
    /// device makes room, and asking again costs the device.
    days: HashMap<(ChannelId, i32, u32), Vec<u8>>,
    found: HashMap<(ChannelId, i32, u32, u8), Vec<Recording>>,
    /// What was noticed in each day, and whether that is all, as the day was over.
    noticed: HashMap<(ChannelId, DateTime), (bool, Vec<Moment>)>,
    /// Where taps on skip go, and how many there were.
    skipping: Option<(DateTime, u32)>,
    /// The day that plays, which may not be the one shown.
    played: Option<Day>,
}

impl RecordingState {
    pub(super) fn channel(&self) -> Option<ChannelId> {
        self.channel
    }

    /// With what is known to have been noticed in it.
    fn day(&self, channel: Option<ChannelId>, start: DateTime, files: Vec<Recording>) -> Day {
        let moments = channel.and_then(|c| self.noticed.get(&(c, start)));
        Day::new(start, files).with(moments.map_or(&[], |(_, moments)| moments))
    }

    /// Of the day shown.
    pub(super) fn file(&self, i: usize) -> Option<&Recording> {
        self.files.get(i)
    }

    /// What was recorded between two times of the day that plays, from 0 to 1.
    pub(super) fn cut(&self, from: f32, to: f32) -> Option<Clip> {
        let day = self.played.as_ref()?;
        Clip::cut(day.files(), day.edge(from), day.edge(to))
    }
}

/// After the last tap on skip.
const SKIP_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

impl Devices {
    pub(super) fn attach_recordings(self: &Rc<Self>, window: &Main) {
        let recordings = window.global::<Recordings>();
        recordings.on_open({
            let this = self.clone();
            move || this.open_recordings()
        });
        recordings.on_step_month({
            let this = self.clone();
            move |forward| this.step_month(forward)
        });
        recordings.on_choose({
            let this = self.clone();
            move |day| this.choose_day(day)
        });
        recordings.on_play({
            let this = self.clone();
            move |i| this.play_file(i)
        });
        let with_player = |f: fn(&mut Player, &Main)| {
            let this = self.clone();
            move || {
                if let Some(window) = this.window.upgrade() {
                    f(&mut this.player.borrow_mut(), &window);
                }
            }
        };
        recordings.on_pause(with_player(Player::pause_replay));
        recordings.on_faster(with_player(Player::faster));
        recordings.on_live(with_player(|player, window| player.set_replay(window, None)));
        recordings.on_skip({
            let this = self.clone();
            move |by| this.skip(by)
        });
        recordings.on_go({
            let this = self.clone();
            move |at| this.go(at)
        });
        recordings.on_motion({
            let this = self.clone();
            move |forward| this.motion(forward)
        });
        recordings.on_play_event({
            let this = self.clone();
            move |id| this.play_event(id)
        });
        recordings.on_jump({
            let this = self.clone();
            move |at| this.jump(at)
        });
        recordings.on_moved({
            let this = self.clone();
            move || {
                if let Some(window) = this.window.upgrade() {
                    let playing = this.playing().map_or(-1, |i| i as i32);
                    window.global::<Recordings>().set_playing(playing);
                }
            }
        });
    }

    /// One of the day shown.
    fn play_file(&self, i: i32) {
        let Ok(i) = usize::try_from(i) else { return };
        let day = self.day_shown();
        if let Some(from) = day.files().get(i).map(|f| f.from) {
            self.play_day(day, (i, from), false);
        }
    }

    fn day_shown(&self) -> Day {
        let start = self.shown_start();
        let state = self.recordings.borrow();
        state.day(state.channel, start, state.files.clone())
    }

    /// Asks what was noticed in a day, beside its recordings and without holding them back.
    fn notice(self: &Rc<Self>, device: Arc<dyn Device>, channel: ChannelId, start: DateTime) {
        let key = (channel, start);
        if self.recordings.borrow().noticed.get(&key).is_some_and(|(all, _)| *all) {
            return;
        }
        let today = chrono::Local::now().date_naive();
        let day = NaiveDate::from_ymd_opt(start.year.into(), start.month.into(), start.day.into());
        let over = day.is_some_and(|d| d < today);
        let asked = device.clone();
        let run = self.hub.run(async move {
            let end = DateTime { hour: 23, minute: 59, second: 59, ..start };
            asked.recordings().ok_or(Error::Unsupported)?.noticed(channel, start, end).await
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await;
            let Some(window) = this.window.upgrade() else { return };
            // Another one was opened meanwhile.
            if !this.player.borrow().device().is_some_and(|d| Arc::ptr_eq(&d, &device)) {
                return;
            }
            match result {
                Ok(moments) => {
                    this.recordings.borrow_mut().noticed.insert(key, (over, moments));
                    this.show_noticed(&window, channel, start);
                }
                // The recordings are there without the marks.
                Err(e) => log::info!("what was noticed in a day: {e}"),
            }
        });
    }

    /// In the timelines of that day.
    fn show_noticed(&self, window: &Main, channel: ChannelId, start: DateTime) {
        let recordings = window.global::<Recordings>();
        let chosen = self.recordings.borrow().channel == Some(channel);
        if chosen && recordings.get_day() > 0 && self.shown_start() == start {
            recordings.set_spans(spans(&self.day_shown()));
        }
        let enlarged = self.player.borrow().enlarged_channel().map(|c| c.id);
        let mut state = self.recordings.borrow_mut();
        let played =
            state.played.as_ref().filter(|d| enlarged == Some(channel) && d.start() == start);
        if let Some(files) = played.map(|day| day.files().to_vec()) {
            let day = state.day(Some(channel), start, files);
            show_track(&recordings, &day);
            state.played = Some(day);
        }
    }

    fn shown_start(&self) -> DateTime {
        let day = self.window.upgrade().map_or(0, |w| w.global::<Recordings>().get_day());
        let state = self.recordings.borrow();
        day_start(state.year, state.month, day as u32)
    }

    /// The files of a day, from one of them on, from a time in it.
    fn play_day(&self, day: Day, (first, from): (usize, DateTime), paused: bool) {
        let Some(window) = self.window.upgrade() else { return };
        let queue = day.queue(first);
        if queue.is_empty() {
            return;
        }
        let mut replay = Replay::new(day.start(), queue, from);
        replay.paused = paused;
        self.show_played(&window, day);
        self.player.borrow_mut().set_replay(&window, Some(replay));
        let playing = self.playing().map_or(-1, |i| i as i32);
        window.global::<Recordings>().set_playing(playing);
    }

    /// The timeline under the picture.
    fn show_played(&self, window: &Main, day: Day) {
        let recordings = window.global::<Recordings>();
        let mut state = self.recordings.borrow_mut();
        state.skipping = None;
        if state.played.as_ref() != Some(&day) {
            show_track(&recordings, &day);
            recordings.set_cutting(false);
            state.played = Some(day);
        }
        drop(state);
        self.sync_day(window);
    }

    /// Whether the day that plays is the one chosen in the calendar.
    fn sync_day(&self, window: &Main) {
        let shown = self.shown_start();
        let recordings = window.global::<Recordings>();
        let played = self.recordings.borrow().played.as_ref().map(Day::start);
        let same = recordings.get_day() > 0 && played == Some(shown);
        recordings.set_same_day(same);
    }

    /// Of the file playing, in the list of the day shown.
    fn playing(&self) -> Option<usize> {
        let player = self.player.borrow();
        let recording = player.replay()?.recording();
        self.recordings.borrow().files.iter().position(|f| f == recording)
    }

    /// Taps in a row add up, and the device is only asked once they stop.
    fn skip(self: &Rc<Self>, by: i32) {
        let Some(window) = self.window.upgrade() else { return };
        let Some(clock) = self.player.borrow().replay_clock() else { return };
        let count = {
            let mut state = self.recordings.borrow_mut();
            let from = state.skipping.map_or(clock, |(to, _)| to);
            let to = state.played.as_ref().and_then(|day| day.moved(from, by.into()));
            let Some(to) = to else { return };
            let count = state.skipping.map_or(0, |(_, n)| n) + 1;
            state.skipping = Some((to, count));
            window.global::<Recordings>().set_clock(time_of_day(to).into());
            count
        };
        let this = self.clone();
        slint::Timer::single_shot(SKIP_WAIT, move || {
            let Some((to, last)) = this.recordings.borrow().skipping else { return };
            if last != count {
                return;
            }
            this.recordings.borrow_mut().skipping = None;
            this.play_at(to, by > 0);
        });
    }

    /// To a time of the day that plays. Where nothing was recorded, to what comes after it,
    /// or to the end of what comes before.
    fn play_at(&self, time: DateTime, forward: bool) {
        let Some(window) = self.window.upgrade() else { return };
        let Some(day) = self.recordings.borrow().played.clone() else { return };
        let mut player = self.player.borrow_mut();
        let Some(replay) = player.replay() else { return };
        let (current, paused) = (replay.recording(), replay.paused);
        if current.from <= time && time < current.to {
            return player.seek(&window, time);
        }
        drop(player);
        let spot = if forward { day.from(time) } else { day.back_from(time) };
        if let Some(spot) = spot {
            self.play_day(day, spot, paused);
        }
    }

    /// To a time of the day that plays, from 0 to 1.
    fn go(&self, at: f32) {
        let time = self.recordings.borrow().played.as_ref().map(|day| day.time(at));
        if let Some(time) = time {
            self.play_at(time, true);
        }
    }

    /// To a time of the day shown, from 0 to 1: in the file recorded then, or the next one.
    fn jump(&self, at: f32) {
        let day = self.day_shown();
        if let Some(spot) = day.from(day.time(at)) {
            self.play_day(day, spot, false);
        }
    }

    /// To where the next one starts, or the one before.
    fn motion(&self, forward: bool) {
        let Some(now) = self.player.borrow().replay_clock() else { return };
        let to = self.recordings.borrow().played.as_ref().and_then(|day| day.motion(now, forward));
        if let Some(to) = to {
            self.play_at(to, forward);
        }
    }

    /// Enlarges the camera of an event, and plays what it recorded from a few seconds
    /// before. The live picture is there meanwhile, and stays if there is nothing.
    fn play_event(self: &Rc<Self>, id: i32) {
        let Some(window) = self.window.upgrade() else { return };
        let Some((channel, alarm)) =
            u64::try_from(id).ok().and_then(|id| self.player.borrow().alarm(id))
        else {
            return;
        };
        let device = {
            let mut player = self.player.borrow_mut();
            player.set_replay(&window, None);
            player.open_channel(&window, channel);
            player.device()
        };
        let Some(device) = device else { return };
        // The clock of this computer, if the device did not tell its own.
        let time = alarm.at.unwrap_or_else(|| nvr_core::local(alarm.start));
        let Some(id) = alarm.channel else { return };
        let day = DateTime { hour: 0, minute: 0, second: 0, ..time };
        let asked = {
            let mut state = self.recordings.borrow_mut();
            state.asked_event += 1;
            state.asked_event
        };
        self.notice(device.clone(), id, day);
        let run = self.hub.run(async move {
            let end = DateTime { hour: 23, minute: 59, second: 59, ..day };
            device.recordings().ok_or(Error::Unsupported)?.find(id, day, end).await
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await;
            let Some(window) = this.window.upgrade() else { return };
            let player = this.player.borrow();
            let there = player.enlarged_channel().is_some_and(|c| c.id == id);
            // The user went elsewhere meanwhile.
            if this.recordings.borrow().asked_event != asked || !there || player.replay().is_some()
            {
                return;
            }
            drop(player);
            let texts = window.global::<Texts>();
            match result {
                Ok(files) => {
                    let day = this.recordings.borrow().day(Some(id), day, files);
                    match day.around(time) {
                        Some(spot) => this.play_day(day, spot, false),
                        None => window.invoke_show_notice(texts.invoke_not_recorded()),
                    }
                }
                Err(e) => window.invoke_show_notice(
                    texts.invoke_cannot_find_recordings(language::problem(&texts, &e)),
                ),
            }
        });
    }

    /// When a device is opened.
    pub(super) fn reset_recordings(&self, window: &Main) {
        let device = self.player.borrow().device();
        let recordings = window.global::<Recordings>();
        recordings.set_can(device.is_some_and(|d| d.recordings().is_some()));
        *self.recordings.borrow_mut() = RecordingState::default();
    }

    /// For the enlarged camera, from today.
    fn open_recordings(self: &Rc<Self>) {
        let channel = self.player.borrow().enlarged_channel().map(|c| c.id);
        if let Some(window) = self.window.upgrade() {
            // As shown, with the new name if it was renamed.
            window.global::<Recordings>().set_camera(window.get_focused().name);
        }
        let today = chrono::Local::now().date_naive();
        // From the day that plays, if so.
        let playing = self.player.borrow().replay().is_some();
        let played = self.recordings.borrow().played.as_ref().map(Day::start).filter(|_| playing);
        {
            let mut state = self.recordings.borrow_mut();
            if state.channel == channel && state.year != 0 {
                // The same camera again: as it was left.
                drop(state);
                return self.show_month();
            }
            let old = std::mem::take(&mut *state);
            *state = RecordingState {
                channel,
                year: played.map_or(today.year(), |d| d.year.into()),
                month: played.map_or(today.month(), |d| d.month.into()),
                asked: old.asked + 1,
                asked_month: old.asked_month,
                asked_event: old.asked_event,
                played: old.played,
                days: old.days,
                found: old.found,
                noticed: old.noticed,
                ..Default::default()
            };
        }
        if let Some(window) = self.window.upgrade() {
            window.global::<Recordings>().set_day(0);
            self.sync_day(&window);
        }
        self.show_month();
        self.choose_day(played.map_or(today.day() as i32, |d| d.day.into()));
    }

    fn step_month(self: &Rc<Self>, forward: bool) {
        {
            let mut state = self.recordings.borrow_mut();
            let months = state.year * 12 + state.month as i32 - 1 + if forward { 1 } else { -1 };
            state.year = months.div_euclid(12);
            state.month = months.rem_euclid(12) as u32 + 1;
            // Of a day no longer shown.
            state.asked += 1;
        }
        if let Some(window) = self.window.upgrade() {
            window.global::<Recordings>().set_day(0);
            self.sync_day(&window);
        }
        self.show_month();
    }

    /// The calendar, then which days have recordings.
    fn show_month(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else { return };
        let (recordings, texts) = (window.global::<Recordings>(), window.global::<Texts>());
        let (year, month, channel, asked) = {
            let mut state = self.recordings.borrow_mut();
            state.asked_month += 1;
            (state.year, state.month, state.channel, state.asked_month)
        };
        let Some(first) = NaiveDate::from_ymd_opt(year, month, 1) else { return };
        let length = days_in(year, month);
        let today = chrono::Local::now().date_naive();
        let last = match (year, month).cmp(&(today.year(), today.month())) {
            std::cmp::Ordering::Less => length,
            std::cmp::Ordering::Equal => today.day(),
            std::cmp::Ordering::Greater => 0,
        };
        let name = texts.invoke_month_name(month as i32);
        recordings.set_month(texts.invoke_month_year(name, year));
        recordings.set_offset(first.weekday().num_days_from_sunday() as i32);
        recordings.set_length(length as i32);
        recordings.set_last(last as i32);
        recordings.set_can_next((year, month) < (today.year(), today.month()));
        recordings.set_recorded(ModelRc::default());
        recordings.set_problem("".into());
        if recordings.get_day() == 0 {
            recordings.set_files(ModelRc::default());
            recordings.set_spans(ModelRc::default());
        }

        let (Some(device), Some(channel)) = (self.player.borrow().device(), channel) else {
            return;
        };
        let mark = move |window: &Main, days: &[u8]| {
            let marked: Vec<bool> = (1..=length).map(|d| days.contains(&(d as u8))).collect();
            window.global::<Recordings>().set_recorded(ModelRc::new(VecModel::from(marked)));
        };
        let key = (channel, year, month);
        if let Some(days) = self.recordings.borrow().days.get(&key) {
            return mark(&window, days);
        }
        let past = (year, month) < (today.year(), today.month());
        let run = self.hub.run(async move {
            let recordings = device.recordings().ok_or(Error::Unsupported)?;
            recordings.days(channel, year as u16, month as u8).await
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await;
            let Some(window) = this.window.upgrade() else { return };
            if this.recordings.borrow().asked_month != asked {
                return;
            }
            match result {
                Ok(days) => {
                    mark(&window, &days);
                    if past {
                        this.recordings.borrow_mut().days.insert(key, days);
                    }
                }
                // The calendar works without the marks.
                Err(e) => log::info!("days with recordings: {e}"),
            }
        });
    }

    fn choose_day(self: &Rc<Self>, day: i32) {
        let Some(window) = self.window.upgrade() else { return };
        let (recordings, texts) = (window.global::<Recordings>(), window.global::<Texts>());
        let (year, month, channel, asked) = {
            let mut state = self.recordings.borrow_mut();
            state.asked += 1;
            state.files.clear();
            (state.year, state.month, state.channel, state.asked)
        };
        let (Some(device), Some(channel)) = (self.player.borrow().device(), channel) else {
            return;
        };
        let Ok(day) = u8::try_from(day) else { return };
        recordings.set_day(day.into());
        self.sync_day(&window);
        let name = texts.invoke_month_name(month as i32);
        recordings.set_day_title(texts.invoke_day_title(day.into(), name, year));
        recordings.set_reading(true);
        recordings.set_problem("".into());
        recordings.set_files(ModelRc::default());
        recordings.set_spans(ModelRc::default());
        let from = day_start(year, month, day.into());
        let to = DateTime { hour: 23, minute: 59, second: 59, ..from };
        let key = (channel, year, month, day);
        let today = chrono::Local::now().date_naive();
        let past = NaiveDate::from_ymd_opt(year, month, day.into()).is_some_and(|d| d < today);
        let cached = self.recordings.borrow().found.get(&key).cloned();
        self.notice(device.clone(), channel, from);
        let run = self.hub.run(async move {
            if let Some(files) = cached {
                return Ok(files);
            }
            device.recordings().ok_or(Error::Unsupported)?.find(channel, from, to).await
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await;
            let Some(window) = this.window.upgrade() else { return };
            if this.recordings.borrow().asked != asked {
                return;
            }
            if let (Ok(files), true) = (&result, past) {
                this.recordings.borrow_mut().found.insert(key, files.clone());
            }
            let (recordings, texts) = (window.global::<Recordings>(), window.global::<Texts>());
            recordings.set_reading(false);
            match result {
                Ok(files) => {
                    let rows: Vec<FileRow> = files.iter().map(|f| row(&texts, f)).collect();
                    recordings.set_files(ModelRc::new(VecModel::from(rows)));
                    this.recordings.borrow_mut().files = files;
                    recordings.set_spans(spans(&this.day_shown()));
                    let playing = this.playing().map_or(-1, |i| i as i32);
                    window.global::<Recordings>().set_playing(playing);
                }
                Err(e) => recordings.set_problem(
                    texts.invoke_cannot_find_recordings(language::problem(&texts, &e)),
                ),
            }
        });
    }
}

fn days_in(year: i32, month: u32) -> u32 {
    let next = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    NaiveDate::from_ymd_opt(next.0, next.1, 1).and_then(|d| d.pred_opt()).map_or(31, |d| d.day())
}

fn kind_number(kind: RecordingKind) -> i32 {
    match kind {
        RecordingKind::Continuous => 0,
        RecordingKind::Motion => 1,
        RecordingKind::Alarm => 2,
        RecordingKind::Manual => 3,
        RecordingKind::Other => 4,
    }
}

fn row(t: &Texts, f: &Recording) -> FileRow {
    let kind = match f.kind {
        RecordingKind::Continuous => t.invoke_kind_continuous(),
        RecordingKind::Motion => t.invoke_kind_motion(),
        RecordingKind::Alarm => t.invoke_kind_alarm(),
        RecordingKind::Manual => t.invoke_kind_manual(),
        RecordingKind::Other => t.invoke_kind_other(),
    };
    let what = match f.bytes {
        Some(b) => format!("{kind} · {}", size(b)),
        None => kind.to_string(),
    };
    FileRow {
        when: format!("{} – {}", time_of_day(f.from), time_of_day(f.to)).into(),
        what: SharedString::from(what),
        kind: kind_number(f.kind),
    }
}

fn size(bytes: u64) -> String {
    const MB: u64 = 1 << 20;
    if bytes >= 1024 * MB {
        format!("{:.1} GB", bytes as f64 / (1024 * MB) as f64)
    } else {
        format!("{} MB", bytes.div_ceil(MB))
    }
}

/// The timeline of the day that plays.
fn show_track(recordings: &Recordings, day: &Day) {
    recordings.set_track(spans(day));
    let (first, last) = day.motion_ends().unwrap_or((-1.0, -1.0));
    recordings.set_first_motion(first);
    recordings.set_last_motion(last);
}

/// Where each file is in the day.
fn spans(day: &Day) -> ModelRc<DaySpan> {
    let spans = day.spans().map(|(from, to, kind)| DaySpan { from, to, kind: kind_number(kind) });
    ModelRc::new(VecModel::from_iter(spans))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months_and_sizes() {
        assert_eq!(days_in(2024, 2), 29);
        assert_eq!(days_in(2025, 12), 31);
        assert_eq!(days_in(2026, 4), 30);
        assert_eq!(size(10 << 20), "10 MB");
        assert_eq!(size(3 << 30), "3.0 GB");
    }
}
