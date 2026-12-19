//! What the device recorded from the enlarged camera.

use std::collections::HashMap;
use std::rc::Rc;

use chrono::{Datelike, NaiveDate, Timelike};
use nvr_core::{Clip, seconds, time_at};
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
    asked_month: u64,
    asked_event: u64,
    /// Of the chosen day.
    files: Vec<Recording>,
    /// What past months and days had, while the device is open: they only change when the
    /// device makes room, and asking again costs the device.
    days: HashMap<(ChannelId, i32, u32), Vec<u8>>,
    found: HashMap<(ChannelId, i32, u32, u8), Vec<Recording>>,
    /// Where taps on skip go, and how many there were.
    skipping: Option<(i64, u32)>,
    played: Played,
}

/// The day that plays, which may not be the one shown.
#[derive(Default)]
struct Played {
    day: Option<DateTime>,
    files: Vec<Recording>,
    /// Where each motion starts.
    motions: Vec<i64>,
}

impl RecordingState {
    pub(super) fn channel(&self) -> Option<ChannelId> {
        self.channel
    }

    /// Of the day shown.
    pub(super) fn file(&self, i: usize) -> Option<&Recording> {
        self.files.get(i)
    }

    /// What was recorded between two times of the day that plays, from 0 to 1.
    pub(super) fn cut(&self, from: f32, to: f32) -> Option<Clip> {
        let day = self.played.day?;
        // Not `in_day`, as the day may be needed to its end.
        let at = |part: f32| time_at(seconds(day) + (f64::from(part) * 86_400.0).round() as i64);
        Clip::cut(&self.played.files, at(from), at(to))
    }
}

/// Seconds shown of what comes before an event.
const BEFORE: i64 = 5;
/// Motion that stops for less is still the same: cameras split it in many files.
const SAME_MOTION: i64 = 30;
/// Seconds the recording of an event may take to start.
const LATE: i64 = 30;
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
        let (day, files) = self.day_shown();
        if let Some(from) = files.get(i).map(|f| f.from) {
            self.play_day(day, files, i, from, false);
        }
    }

    fn day_shown(&self) -> (DateTime, Vec<Recording>) {
        let day = self.window.upgrade().map_or(0, |w| w.global::<Recordings>().get_day());
        let state = self.recordings.borrow();
        (start_of(state.year, state.month, day as u32), state.files.clone())
    }

    /// The files of a day, from one of them on, from a time in it.
    fn play_day(
        &self,
        day: DateTime,
        files: Vec<Recording>,
        first: usize,
        from: DateTime,
        paused: bool,
    ) {
        let Some(window) = self.window.upgrade() else { return };
        // Without what the files before already cover.
        let mut queue: Vec<Recording> = vec![];
        for file in files.iter().skip(first) {
            if queue.last().is_none_or(|last| file.to > last.to) {
                queue.push(file.clone());
            }
        }
        if queue.is_empty() {
            return;
        }
        let mut replay = Replay::new(day, queue, from);
        replay.paused = paused;
        self.show_played(&window, day, files);
        self.player.borrow_mut().set_replay(&window, Some(replay));
        let playing = self.playing().map_or(-1, |i| i as i32);
        window.global::<Recordings>().set_playing(playing);
    }

    /// The timeline under the picture.
    fn show_played(&self, window: &Main, day: DateTime, files: Vec<Recording>) {
        let recordings = window.global::<Recordings>();
        let mut state = self.recordings.borrow_mut();
        state.skipping = None;
        if state.played.day != Some(day) || state.played.files != files {
            recordings.set_track(ModelRc::new(VecModel::from(spans(&files, day))));
            recordings.set_cutting(false);
            let motions = motions(&files);
            let start = seconds(day);
            let place = |at: Option<&i64>| {
                at.map_or(-1.0, |at| ((at - start) as f32 / 86_400.0).clamp(0.0, 1.0))
            };
            recordings.set_first_motion(place(motions.first()));
            recordings.set_last_motion(place(motions.last()));
            state.played = Played { day: Some(day), files, motions };
        }
        drop(state);
        self.sync_day(window);
    }

    /// Whether the day that plays is the one chosen in the calendar.
    fn sync_day(&self, window: &Main) {
        let (shown, _) = self.day_shown();
        let recordings = window.global::<Recordings>();
        let same = recordings.get_day() > 0 && self.recordings.borrow().played.day == Some(shown);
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
            let files = &state.played.files;
            let (Some(first), Some(last)) = (files.first(), files.iter().map(|f| f.to).max())
            else {
                return;
            };
            let first = first.from;
            let base = state.skipping.map_or(seconds(clock), |(to, _)| to);
            let to = (base + i64::from(by)).clamp(seconds(first), seconds(last));
            let count = state.skipping.map_or(0, |(_, n)| n) + 1;
            state.skipping = Some((to, count));
            let t = time_at(to);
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
            this.play_at(time_at(to), by > 0);
        });
    }

    /// To a time of the day that plays. Where nothing was recorded, to what comes after it,
    /// or to the end of what comes before.
    fn play_at(&self, time: DateTime, forward: bool) {
        let Some(window) = self.window.upgrade() else { return };
        let (Some(day), files) = ({
            let played = &self.recordings.borrow().played;
            (played.day, played.files.clone())
        }) else {
            return;
        };
        let mut player = self.player.borrow_mut();
        let Some(replay) = player.replay() else { return };
        let (current, paused) = (replay.recording(), replay.paused);
        if current.from <= time && time < current.to {
            return player.seek(&window, time);
        }
        drop(player);
        let found = find_at(&files, time).or_else(|| {
            if forward {
                return None;
            }
            let i = files.iter().rposition(|f| f.to <= time)?;
            Some((i, files[i].from.max(time_at(seconds(files[i].to) - BEFORE))))
        });
        let after = || Some(files.iter().position(|f| f.from > time)).flatten();
        let found = found.or_else(|| after().map(|i| (i, files[i].from)));
        if let Some((i, from)) = found {
            self.play_day(day, files, i, from, paused);
        }
    }

    /// To a time of the day that plays, from 0 to 1.
    fn go(&self, at: f32) {
        let day = self.recordings.borrow().played.day;
        if let Some(day) = day {
            self.play_at(in_day(day, at), true);
        }
    }

    /// To a time of the day shown, from 0 to 1: in the file recorded then, or the next one.
    fn jump(&self, at: f32) {
        let (day, files) = self.day_shown();
        let time = in_day(day, at);
        let after = || files.iter().position(|f| f.from > time).map(|i| (i, files[i].from));
        if let Some((i, from)) = find_at(&files, time).or_else(after) {
            self.play_day(day, files, i, from, false);
        }
    }

    /// To where the next one starts, or the one before.
    fn motion(&self, forward: bool) {
        let Some(now) = self.player.borrow().replay_clock().map(seconds) else { return };
        let to = {
            let state = self.recordings.borrow();
            let motions = &state.played.motions;
            if forward {
                motions.iter().find(|at| **at > now).copied()
            } else {
                // Soon after the start of one, the one before it.
                motions.iter().rfind(|at| **at < now - BEFORE).copied()
            }
        };
        if let Some(to) = to {
            self.play_at(time_at(to), forward);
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
        let time = alarm.at.unwrap_or_else(|| {
            let start = chrono::DateTime::<chrono::Local>::from(alarm.start);
            DateTime {
                hour: start.hour() as u8,
                minute: start.minute() as u8,
                second: start.second() as u8,
                ..start_of(start.year(), start.month(), start.day())
            }
        });
        let Some(id) = alarm.channel else { return };
        let day = DateTime { hour: 0, minute: 0, second: 0, ..time };
        let asked = {
            let mut state = self.recordings.borrow_mut();
            state.asked_event += 1;
            state.asked_event
        };
        let run = self.platform.runtime.spawn(async move {
            let end = DateTime { hour: 23, minute: 59, second: 59, ..day };
            device.recordings().ok_or(Error::Unsupported)?.find(id, day, end).await
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())));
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
                Ok(files) => match around(&files, time) {
                    Some((i, from)) => this.play_day(day, files, i, from, false),
                    None => window.invoke_show_notice(texts.invoke_not_recorded()),
                },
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
        // From the day that plays, if so.
        let playing = self.player.borrow().replay().is_some();
        let played = self.recordings.borrow().played.day.filter(|_| playing);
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
                ..Default::default()
            };
        }
        if let Some(window) = self.window.upgrade() {
            window.global::<Recordings>().set_day(0);
            self.sync_day(&window);
        }
        self.show_month();
        if let Some(day) = played {
            self.choose_day(day.day.into());
        }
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
        let run = self.platform.runtime.spawn(async move {
            let recordings = device.recordings().ok_or(Error::Unsupported)?;
            recordings.days(channel, year as u16, month as u8).await
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())));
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

fn start_of(year: i32, month: u32, day: u32) -> DateTime {
    DateTime {
        year: year as u16,
        month: month as u8,
        day: day as u8,
        hour: 0,
        minute: 0,
        second: 0,
    }
}

/// From 0 to 1.
fn in_day(day: DateTime, at: f32) -> DateTime {
    time_at(seconds(day) + (f64::from(at.clamp(0.0, 1.0)) * 86_399.0) as i64)
}

/// The file recorded at a time, and that time.
fn find_at(files: &[Recording], time: DateTime) -> Option<(usize, DateTime)> {
    files.iter().position(|f| f.from <= time && time < f.to).map(|i| (i, time))
}

/// The file to play for an event, from a few seconds before it. `None` if the device has no
/// recording of it, or is still making it.
fn around(files: &[Recording], event: DateTime) -> Option<(usize, DateTime)> {
    let (last, before) = (time_at(seconds(event) + LATE), time_at(seconds(event) - BEFORE));
    let during = files.iter().position(|f| f.to > event && f.from <= last)?;
    if files[during].from <= before {
        return Some((during, before));
    }
    // The seconds before are in the file before, if it was recorded all along.
    let joined = |i: &usize| seconds(files[*i].to) >= seconds(files[during].from) - 1;
    let earlier = find_at(&files[..during], before).filter(|(i, _)| joined(i));
    Some(earlier.unwrap_or((during, files[during].from)))
}

/// Where each motion starts.
fn motions(files: &[Recording]) -> Vec<i64> {
    let mut starts = vec![];
    let mut end = i64::MIN;
    for file in
        files.iter().filter(|f| matches!(f.kind, RecordingKind::Motion | RecordingKind::Alarm))
    {
        let from = seconds(file.from);
        if from > end.saturating_add(SAME_MOTION) {
            starts.push(from);
        }
        end = end.max(seconds(file.to));
    }
    starts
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

    fn file(from: i64, to: i64, kind: RecordingKind) -> Recording {
        let start = seconds(start_of(2026, 1, 2));
        let (from, to) = (time_at(start + from), time_at(start + to));
        Recording { id: format!("{from:?}"), from, to, kind, bytes: None }
    }

    #[test]
    fn events_and_motion() {
        use RecordingKind::*;
        let start = seconds(start_of(2026, 1, 2));
        let files = [
            file(0, 100, Continuous),
            file(100, 120, Motion),
            file(120, 140, Continuous),
            file(140, 150, Motion),
            file(300, 310, Motion),
        ];
        let found = |at| around(&files, time_at(start + at)).map(|(i, t)| (i, seconds(t) - start));
        assert_eq!(found(50), Some((0, 45)));
        assert_eq!(found(2), Some((0, 0)), "nothing before it");
        assert_eq!(found(101), Some((0, 96)), "from the file before");
        assert_eq!(found(290), Some((4, 300)), "a late start");
        assert_eq!(found(200), None);
        assert_eq!(found(310), None, "still being recorded");
        let starts: Vec<_> = motions(&files).iter().map(|at| at - start).collect();
        assert_eq!(starts, [100, 300]);
    }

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
