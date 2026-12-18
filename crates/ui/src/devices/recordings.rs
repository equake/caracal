//! What the device recorded from the enlarged camera.

use std::collections::HashMap;
use std::rc::Rc;

use chrono::{Datelike, NaiveDate};
use nvr_device::{ChannelId, DateTime, Error, Recording, RecordingKind};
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
    /// Of the chosen day.
    files: Vec<Recording>,
    /// What past months and days had, while the device is open: they only change when the
    /// device makes room, and asking again costs the device.
    days: HashMap<(ChannelId, i32, u32), Vec<u8>>,
    found: HashMap<(ChannelId, i32, u32, u8), Vec<Recording>>,
    /// Where taps on skip go, and how many there were.
    skipping: Option<(i64, u32)>,
}

impl RecordingState {
    pub(super) fn channel(&self) -> Option<ChannelId> {
        self.channel
    }

    /// Of the day shown.
    pub(super) fn file(&self, i: usize) -> Option<&Recording> {
        self.files.get(i)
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
            move |i| this.play_file(i, None)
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
        recordings.on_seek({
            let this = self.clone();
            move |at| this.seek_to(at)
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

    /// From a time in it, or from its start.
    fn play_file(&self, i: i32, from: Option<DateTime>) {
        let Some(window) = self.window.upgrade() else { return };
        let Ok(first) = usize::try_from(i) else { return };
        // The day from there on, without what the files before already cover.
        let mut queue: Vec<Recording> = vec![];
        for file in self.recordings.borrow().files.iter().skip(first) {
            if queue.last().is_none_or(|last| file.to > last.to) {
                queue.push(file.clone());
            }
        }
        let Some(file) = queue.first() else { return };
        let from = from.unwrap_or(file.from);
        let replay = Replay::new(queue, from);
        self.player.borrow_mut().set_replay(&window, Some(replay));
        window.global::<Recordings>().set_playing(i);
    }

    /// The file after the one playing, if the day has one.
    fn play_next(&self) {
        let next = self.playing().map(|i| i + 1);
        if let Some(next) = next.filter(|i| *i < self.recordings.borrow().files.len()) {
            self.play_file(next as i32, None);
        }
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
        let player = self.player.borrow();
        let (Some(clock), Some(replay)) = (player.replay_clock(), player.replay()) else { return };
        let (from, end) =
            (nvr_core::seconds(replay.recording().from), nvr_core::seconds(replay.recording().to));
        drop(player);
        let count = {
            let mut state = self.recordings.borrow_mut();
            let base = state.skipping.map_or(nvr_core::seconds(clock), |(to, _)| to);
            let to = (base + i64::from(by)).max(from);
            let count = state.skipping.map_or(0, |(_, n)| n) + 1;
            state.skipping = Some((to, count));
            let t = nvr_core::time_at(to.min(end));
            let time = format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second);
            window.global::<Recordings>().set_clock(time.into());
            count
        };
        let this = self.clone();
        slint::Timer::single_shot(SKIP_WAIT, move || {
            let Some((to, last)) = this.recordings.borrow().skipping else { return };
            if last != count {
                return;
            }
            this.recordings.borrow_mut().skipping = None;
            let Some(window) = this.window.upgrade() else { return };
            if to >= end {
                return this.play_next();
            }
            this.player.borrow_mut().seek(&window, nvr_core::time_at(to));
        });
    }

    /// From 0 to 1, in the file.
    fn seek_to(&self, at: f32) {
        let Some(window) = self.window.upgrade() else { return };
        let mut player = self.player.borrow_mut();
        let Some(replay) = player.replay() else { return };
        let (from, to) =
            (nvr_core::seconds(replay.recording().from), nvr_core::seconds(replay.recording().to));
        let to = from + ((to - from) as f64 * f64::from(at.clamp(0.0, 1.0))) as i64;
        player.seek(&window, nvr_core::time_at(to));
    }

    /// To a time of the day shown, from 0 to 1: in the file recorded then, or the next one.
    fn jump(&self, at: f32) {
        let Some(window) = self.window.upgrade() else { return };
        let day = window.global::<Recordings>().get_day();
        let (year, month) = {
            let state = self.recordings.borrow();
            (state.year, state.month)
        };
        let Ok(day) = u8::try_from(day) else { return };
        let start =
            DateTime { year: year as u16, month: month as u8, day, hour: 0, minute: 0, second: 0 };
        let time = nvr_core::time_at(
            nvr_core::seconds(start) + (f64::from(at.clamp(0.0, 1.0)) * 86_399.0) as i64,
        );
        let found = {
            let state = self.recordings.borrow();
            let during = state.files.iter().position(|f| f.from <= time && time < f.to);
            during.or_else(|| state.files.iter().position(|f| f.from > time))
        };
        if let Some(i) = found {
            let from = self.recordings.borrow().files[i].from.max(time);
            self.play_file(i as i32, Some(from));
        }
    }

    /// When a device is opened.
    pub(super) fn reset_recordings(&self, window: &Main) {
        let device = self.player.borrow().device();
        let recordings = window.global::<Recordings>();
        recordings.set_can(device.is_some_and(|d| d.recordings().is_some()));
        recordings.set_showing(false);
        *self.recordings.borrow_mut() = RecordingState::default();
    }

    /// For the enlarged camera, from this month.
    fn open_recordings(self: &Rc<Self>) {
        let channel = self.player.borrow().enlarged_channel().map(|c| c.id);
        if let Some(window) = self.window.upgrade() {
            // As shown, with the new name if it was renamed.
            window.global::<Recordings>().set_camera(window.get_focused().name);
        }
        let today = chrono::Local::now().date_naive();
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
                year: today.year(),
                month: today.month(),
                asked: old.asked,
                days: old.days,
                found: old.found,
                ..Default::default()
            };
        }
        if let Some(window) = self.window.upgrade() {
            window.global::<Recordings>().set_day(0);
        }
        self.show_month();
    }

    fn step_month(self: &Rc<Self>, forward: bool) {
        {
            let mut state = self.recordings.borrow_mut();
            let months = state.year * 12 + state.month as i32 - 1 + if forward { 1 } else { -1 };
            state.year = months.div_euclid(12);
            state.month = months.rem_euclid(12) as u32 + 1;
        }
        if let Some(window) = self.window.upgrade() {
            window.global::<Recordings>().set_day(0);
        }
        self.show_month();
    }

    /// The calendar, then which days have recordings.
    fn show_month(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else { return };
        let (recordings, texts) = (window.global::<Recordings>(), window.global::<Texts>());
        let (year, month, channel, asked) = {
            let mut state = self.recordings.borrow_mut();
            state.asked += 1;
            (state.year, state.month, state.channel, state.asked)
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
        let run = self.platform.runtime.spawn(async move {
            let recordings = device.recordings().ok_or(Error::Unsupported)?;
            recordings.days(channel, year as u16, month as u8).await
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())));
            let Some(window) = this.window.upgrade() else { return };
            if this.recordings.borrow().asked != asked {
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
        let name = texts.invoke_month_name(month as i32);
        recordings.set_day_title(texts.invoke_day_title(day.into(), name, year));
        recordings.set_reading(true);
        recordings.set_problem("".into());
        recordings.set_files(ModelRc::default());
        recordings.set_spans(ModelRc::default());
        let at = |hour, minute, second| DateTime {
            year: year as u16,
            month: month as u8,
            day,
            hour,
            minute,
            second,
        };
        let (from, to) = (at(0, 0, 0), at(23, 59, 59));
        let key = (channel, year, month, day);
        let today = chrono::Local::now().date_naive();
        let past = NaiveDate::from_ymd_opt(year, month, day.into()).is_some_and(|d| d < today);
        let cached = self.recordings.borrow().found.get(&key).cloned();
        let run = self.platform.runtime.spawn(async move {
            if let Some(files) = cached {
                return Ok(files);
            }
            device.recordings().ok_or(Error::Unsupported)?.find(channel, from, to).await
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())));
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
                    let spans = spans(&files, from);
                    recordings.set_files(ModelRc::new(VecModel::from(rows)));
                    recordings.set_spans(ModelRc::new(VecModel::from(spans)));
                    this.recordings.borrow_mut().files = files;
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
    let time = |d: &DateTime| format!("{:02}:{:02}:{:02}", d.hour, d.minute, d.second);
    FileRow {
        when: format!("{} – {}", time(&f.from), time(&f.to)).into(),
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

/// Where each file is in the day, from 0 to 1. A file that began the day before starts at 0.
fn spans(files: &[Recording], day: DateTime) -> Vec<DaySpan> {
    let of_day = |t: &DateTime| {
        let same = (t.year, t.month, t.day) == (day.year, day.month, day.day);
        let before = (t.year, t.month, t.day) < (day.year, day.month, day.day);
        let seconds = u32::from(t.hour) * 3600 + u32::from(t.minute) * 60 + u32::from(t.second);
        if same {
            seconds as f32 / 86_400.0
        } else if before {
            0.0
        } else {
            1.0
        }
    };
    files
        .iter()
        .map(|f| DaySpan { from: of_day(&f.from), to: of_day(&f.to), kind: kind_number(f.kind) })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months_and_spans() {
        assert_eq!(days_in(2024, 2), 29);
        assert_eq!(days_in(2025, 12), 31);
        assert_eq!(days_in(2026, 4), 30);
        assert_eq!(size(10 << 20), "10 MB");
        assert_eq!(size(3 << 30), "3.0 GB");
        let at = |day, hour| DateTime { year: 2026, month: 1, day, hour, minute: 0, second: 0 };
        let file = |from, to| Recording {
            id: String::new(),
            from,
            to,
            kind: RecordingKind::Motion,
            bytes: None,
        };
        let spans = spans(&[file(at(1, 23), at(2, 1)), file(at(2, 6), at(2, 12))], at(2, 0));
        assert_eq!((spans[0].from, spans[0].to), (0.0, 1.0 / 24.0));
        assert_eq!((spans[1].from, spans[1].to, spans[1].kind), (0.25, 0.5, 1));
    }
}
