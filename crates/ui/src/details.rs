//! Turns what the device tells about itself into texts.

use chrono::{NaiveDate, NaiveDateTime, TimeDelta};
use nvr_device::{DateTime, Field, Group, Span, Topic, Value, Word};
use slint::{ModelRc, SharedString, VecModel};

use crate::{DetailGroup, DetailRow, Texts};

/// `now` is the clock of this computer when the answer came.
pub fn show(texts: &Texts, groups: &[Group], now: NaiveDateTime) -> ModelRc<DetailGroup> {
    let group = |g: &Group| {
        let mut rows = vec![];
        for (field, value) in &g.items {
            rows.push(DetailRow { label: label(texts, *field), value: text(texts, value) });
            if let Value::Time(time) = value {
                rows.extend(drift(texts, time, now));
            }
        }
        DetailGroup { title: title(texts, g.topic), rows: ModelRc::new(VecModel::from(rows)) }
    };
    ModelRc::new(VecModel::from_iter(groups.iter().map(group)))
}

fn title(t: &Texts, topic: Topic) -> SharedString {
    match topic {
        Topic::Device => t.invoke_topic_device(),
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
    Some(DetailRow { label: t.invoke_field_drift(), value })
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

/// One line for each run of equal days.
fn week(t: &Texts, days: &[Vec<Span>; 7]) -> String {
    let clock = |m: u16| format!("{:02}:{:02}", m / 60, m % 60);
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
}
