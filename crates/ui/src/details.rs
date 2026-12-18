//! Turns what the device tells about itself into texts.

use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeDelta, Timelike};
use nvr_device::{Change, ChannelId, DateTime, Edit, Field, Group, Item, Span, Topic, Value, Word};
use slint::{Model, ModelRc, SharedString, VecModel};

use crate::week::Draft;
use crate::{DetailGroup, DetailRow, EditKind, Texts};

/// `now` is the clock of this computer when the answer came.
pub fn show(texts: &Texts, groups: &[Group], now: NaiveDateTime) -> ModelRc<DetailGroup> {
    let group = |g: &Group| {
        let mut rows = vec![];
        for (i, item) in g.items.iter().enumerate() {
            rows.push(DetailRow { item: i as i32, ..row(texts, item) });
            if let Value::Time(time) = &item.value {
                rows.extend(drift(texts, time, now));
            }
        }
        DetailGroup { title: title(texts, g.topic), rows: ModelRc::new(VecModel::from(rows)) }
    };
    ModelRc::new(VecModel::from_iter(groups.iter().map(group)))
}

/// Shows the new texts in the place of the old ones, so that the list does not scroll back.
/// Returns whether that was possible: it must have the same lines.
pub fn refresh(old: &ModelRc<DetailGroup>, new: &ModelRc<DetailGroup>) -> bool {
    let labels = |groups: &ModelRc<DetailGroup>| -> Vec<(SharedString, Vec<SharedString>)> {
        groups.iter().map(|g| (g.title, g.rows.iter().map(|r| r.label).collect())).collect()
    };
    let same = labels(old) == labels(new);
    if same {
        for (old, new) in old.iter().zip(new.iter()) {
            for (i, row) in new.rows.iter().enumerate() {
                old.rows.set_row_data(i, row);
            }
        }
    }
    same
}

fn row(texts: &Texts, item: &Item) -> DetailRow {
    let mut row = DetailRow {
        label: label(texts, item.field),
        value: text(texts, &item.value),
        ..Default::default()
    };
    match &item.edit {
        None => {}
        Some(Edit::Text(limit)) => {
            row.edit = EditKind::Text;
            row.limit = *limit as i32;
        }
        Some(Edit::Choice(values)) => {
            row.edit = EditKind::Choice;
            let current = values.iter().position(|v| *v == item.value);
            row.choice = current.map_or(-1, |i| i as i32);
            let values = values.iter().map(|v| text(texts, v));
            row.choices = ModelRc::new(VecModel::from_iter(values));
        }
        Some(Edit::Range(from, to)) => {
            if let Some((n, unit)) = amount(&item.value) {
                row.edit = EditKind::Number;
                row.number = n.to_string().into();
                row.unit = unit.into();
                row.from = *from as i32;
                row.limit = *to as i32;
            }
        }
        Some(Edit::Week(_)) => row.edit = EditKind::Week,
        Some(Edit::Clock) => row.edit = EditKind::Clock,
    }
    row
}

/// The number in a value, and its unit.
fn amount(value: &Value) -> Option<(u64, &'static str)> {
    Some(match value {
        Value::Number(n) => (*n, ""),
        Value::PerSecond(n) => (*n, "fps"),
        Value::Kbps(n) => (*n, "kbps"),
        Value::Seconds(n) => (*n, "s"),
        Value::Minutes(n) => (*n, "min"),
        _ => return None,
    })
}

/// What the user asks for, or `None` if it makes no sense. `typed` is for texts and numbers,
/// `chosen` for choices and `week` for schedules. `channel` is whose `groups` are, or else the device's.
pub fn change(
    groups: &[Group],
    channel: Option<ChannelId>,
    (group, item): (i32, i32),
    typed: &str,
    chosen: i32,
    week: &Draft,
) -> Option<Change> {
    let group = groups.get(usize::try_from(group).ok()?)?;
    let item = group.items.get(usize::try_from(item).ok()?)?;
    let to = match item.edit.as_ref()? {
        Edit::Text(limit) => {
            let text = typed.trim();
            let fits = !text.is_empty() && text.chars().count() <= *limit;
            Value::Text(fits.then(|| text.to_owned())?)
        }
        Edit::Choice(values) => values.get(usize::try_from(chosen).ok()?)?.clone(),
        Edit::Range(from, to) => {
            let n = typed.trim().parse().ok().filter(|n| (*from..=*to).contains(n))?;
            match item.value {
                Value::Number(_) => Value::Number(n),
                Value::PerSecond(_) => Value::PerSecond(n),
                Value::Kbps(_) => Value::Kbps(n),
                Value::Seconds(_) => Value::Seconds(n),
                Value::Minutes(_) => Value::Minutes(n),
                _ => return None,
            }
        }
        Edit::Week(_) => Value::Week(Box::new(week.week()?)),
        Edit::Clock => Value::Time(now()),
    };
    let (topic, field, from) = (group.topic, item.field, item.value.clone());
    (from != to).then_some(Change { channel, topic, field, from, to })
}

/// On the clock of this computer.
fn now() -> DateTime {
    let now = chrono::Local::now();
    DateTime {
        year: now.year() as u16,
        month: now.month() as u8,
        day: now.day() as u8,
        hour: now.hour() as u8,
        minute: now.minute() as u8,
        second: now.second() as u8,
    }
}

pub fn title(t: &Texts, topic: Topic) -> SharedString {
    match topic {
        Topic::Device => t.invoke_topic_device(),
        Topic::Camera => t.invoke_topic_camera(),
        Topic::Clock => t.invoke_topic_clock(),
        Topic::Disk(n) => t.invoke_topic_disk(n.into()),
        Topic::Recordings => t.invoke_topic_recordings(),
        Topic::MainStream => t.invoke_topic_main_stream(),
        Topic::SubStream => t.invoke_topic_sub_stream(),
        Topic::Motion => t.invoke_topic_motion(),
        Topic::People => t.invoke_topic_people(),
    }
}

fn label(t: &Texts, field: Field) -> SharedString {
    match field {
        Field::Name => t.invoke_field_name(),
        Field::Model => t.invoke_field_model(),
        Field::Firmware => t.invoke_field_firmware(),
        Field::FirmwareDate => t.invoke_field_firmware_date(),
        Field::Running => t.invoke_field_running(),
        Field::Channels => t.invoke_field_channels(),
        Field::Time => t.invoke_field_time(),
        Field::Size => t.invoke_field_size(),
        Field::Free => t.invoke_field_free(),
        Field::WhenFull => t.invoke_field_when_full(),
        Field::Enabled => t.invoke_field_enabled(),
        Field::Codec => t.invoke_field_codec(),
        Field::Resolution => t.invoke_field_resolution(),
        Field::FrameRate => t.invoke_field_frame_rate(),
        Field::BitRate => t.invoke_field_bit_rate(),
        Field::BitRateControl => t.invoke_field_bit_rate_control(),
        Field::Quality => t.invoke_field_quality(),
        Field::KeyframeInterval => t.invoke_field_keyframe_interval(),
        Field::Sound => t.invoke_field_sound(),
        Field::Sensitivity => t.invoke_field_sensitivity(),
        Field::RecordMode => t.invoke_field_record_mode(),
        Field::PreRecord => t.invoke_field_pre_record(),
        Field::FileLength => t.invoke_field_file_length(),
        Field::Schedule => t.invoke_field_schedule(),
    }
}

fn text(t: &Texts, value: &Value) -> SharedString {
    match value {
        Value::Text(text) => text.into(),
        Value::On(true) => t.invoke_yes(),
        Value::On(false) => t.invoke_no(),
        Value::Number(n) => n.to_string().into(),
        Value::PerSecond(n) => format!("{n} fps").into(),
        Value::Kbps(n) => format!("{n} kbps").into(),
        Value::Seconds(n) => format!("{n} s").into(),
        Value::Minutes(n) => elapsed(*n).into(),
        Value::Bytes(n) => bytes(*n).into(),
        Value::Time(time) => time_text(time).into(),
        Value::Word(word) => match word {
            Word::ConstantBitRate => t.invoke_word_constant(),
            Word::VariableBitRate => t.invoke_word_variable(),
            Word::RecordNever => t.invoke_word_never(),
            Word::RecordAlways => t.invoke_word_always(),
            Word::RecordOnSchedule => t.invoke_word_on_schedule(),
            Word::Overwrite => t.invoke_word_overwrite(),
            Word::StopRecording => t.invoke_word_stop_recording(),
        },
        Value::Week(days) => week(t, days).into(),
    }
}

/// How far the clock of the device is from this one, when it matters.
fn drift(t: &Texts, device: &DateTime, now: NaiveDateTime) -> Option<DetailRow> {
    let day = NaiveDate::from_ymd_opt(device.year.into(), device.month.into(), device.day.into())?;
    let time = day.and_hms_opt(device.hour.into(), device.minute.into(), device.second.into())?;
    let ahead = time - now;
    // Reading it takes a while.
    if ahead.abs() < TimeDelta::minutes(1) {
        return None;
    }
    let amount = elapsed(ahead.num_minutes().unsigned_abs()).into();
    let value =
        if ahead > TimeDelta::zero() { t.invoke_ahead(amount) } else { t.invoke_behind(amount) };
    Some(DetailRow { label: t.invoke_field_drift(), value, ..Default::default() })
}

fn time_text(t: &DateTime) -> String {
    let DateTime { year, month, day, hour, minute, second } = t;
    format!("{year}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// In units that every language writes alike.
fn elapsed(minutes: u64) -> String {
    let (days, hours, rest) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours) {
        (0, 0) => format!("{rest} min"),
        (0, _) if rest == 0 => format!("{hours} h"),
        (0, _) => format!("{hours} h {rest} min"),
        _ => format!("{days} d {hours} h"),
    }
}

/// As disks are sold: in powers of 1000.
fn bytes(n: u64) -> String {
    match n {
        1_000_000_000_000.. => {
            let tenths = n / 100_000_000_000;
            format!("{}.{} TB", tenths / 10, tenths % 10)
        }
        _ => format!("{} GB", n / 1_000_000_000),
    }
}

/// Of minutes since midnight.
pub fn clock(m: u16) -> String {
    format!("{:02}:{:02}", m / 60, m % 60)
}

/// One line for each run of equal days.
pub fn week(t: &Texts, days: &[Vec<Span>; 7]) -> String {
    let day = |spans: &[Span]| {
        if spans.is_empty() {
            return t.invoke_word_never().to_string();
        }
        let span = |s: &Span| {
            let what = match (s.always, s.motion, s.sensor) {
                (true, _, _) => t.invoke_word_always(),
                (_, true, true) => t.invoke_on_motion_or_sensor(),
                (_, true, _) => t.invoke_on_motion(),
                _ => t.invoke_on_sensor(),
            };
            format!("{}–{} {what}", clock(s.from), clock(s.to))
        };
        spans.iter().map(span).collect::<Vec<_>>().join(", ")
    };
    if days.iter().all(|d| *d == days[0]) {
        return format!("{}: {}", t.invoke_every_day(), day(&days[0]));
    }
    let mut lines = vec![];
    let mut first = 0;
    for next in 1..=7 {
        if next == 7 || days[next] != days[first] {
            let (from, to) = (t.invoke_day(first as i32), t.invoke_day(next as i32 - 1));
            let name = if next - first == 1 { from.to_string() } else { format!("{from}–{to}") };
            lines.push(format!("{name}: {}", day(&days[first])));
            first = next;
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts() {
        for (minutes, text) in [
            (0, "0 min"),
            (59, "59 min"),
            (120, "2 h"),
            (125, "2 h 5 min"),
            (1744330, "1211 d 8 h"),
        ] {
            assert_eq!(elapsed(minutes), text);
        }
        assert_eq!(bytes(1_999_000_000_000), "1.9 TB");
        assert_eq!(bytes(128_000_000_000), "128 GB");
        assert_eq!(bytes(u64::MAX), "18446744.0 TB");
    }

    #[test]
    fn asked() {
        let item = |field, value, edit| Item { field, value, edit: Some(edit) };
        let choice = Edit::Choice(vec![Value::On(true), Value::On(false)]);
        let groups = [Group {
            topic: Topic::MainStream,
            items: vec![
                item(Field::BitRate, Value::Kbps(4096), Edit::Range(32, 16384)),
                item(Field::Sound, Value::On(true), choice),
            ],
        }];
        let to = |item, typed, chosen| {
            change(&groups, Some(ChannelId(0)), (0, item), typed, chosen, &Draft::default())
                .map(|c| c.to)
        };
        assert_eq!(to(0, " 2048 ", 0), Some(Value::Kbps(2048)));
        for bad in ["", "31", "16385", "4096", "-5", "20.5", "2k", "99999999999999999999999"] {
            assert_eq!(to(0, bad, 0), None, "{bad}");
        }
        assert_eq!(to(1, "", 1), Some(Value::On(false)));
        for bad in [-1, 0, 2] {
            assert_eq!(to(1, "", bad), None, "{bad}");
        }
    }
}
