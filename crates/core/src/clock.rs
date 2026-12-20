//! The clock of this computer, as devices tell theirs.

use std::time::SystemTime;

use chrono::{DateTime as Told, Datelike, Local, Timelike};
use nvr_device::DateTime;

pub fn local(at: SystemTime) -> DateTime {
    let at = Told::<Local>::from(at);
    DateTime {
        year: at.year().clamp(0, 9999) as u16,
        month: at.month() as u8,
        day: at.day() as u8,
        hour: at.hour() as u8,
        minute: at.minute() as u8,
        second: at.second() as u8,
    }
}

/// Sorts well, and has no characters that file names do not take.
pub(crate) fn stamp() -> String {
    Local::now().format("%Y-%m-%d %H-%M-%S%.3f").to_string()
}
