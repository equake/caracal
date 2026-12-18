//! What the device recorded from the enlarged camera.

use std::rc::Rc;

use chrono::{Datelike, NaiveDate};
use nvr_device::{ChannelId, DateTime, Error, Recording, RecordingKind};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::Devices;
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
}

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
        recordings.on_play(|_| {});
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
            let asked = state.asked;
            *state = RecordingState {
                channel,
                year: today.year(),
                month: today.month(),
                asked,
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
                    let marked: Vec<bool> =
                        (1..=length).map(|d| days.contains(&(d as u8))).collect();
                    window
                        .global::<Recordings>()
                        .set_recorded(ModelRc::new(VecModel::from(marked)));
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
        let run = self.platform.runtime.spawn(async move {
            device.recordings().ok_or(Error::Unsupported)?.find(channel, from, to).await
        });
        let this = self.clone();
        self.show(async move {
            let result = run.await.unwrap_or_else(|e| Err(Error::Protocol(e.to_string())));
            let Some(window) = this.window.upgrade() else { return };
            if this.recordings.borrow().asked != asked {
                return;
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
