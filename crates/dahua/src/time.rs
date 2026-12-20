//! Civil date/time values used by the Dahua CGI and RTSP APIs.
//!
//! The recorder's CGI timestamps are local civil times, not UTC values.  This
//! module deliberately has no dependency on a system time-zone database: the
//! caller supplies the offset reported by the recorder when converting to or
//! from Unix time.

use std::fmt;
use std::str::FromStr;

/// A date and time as displayed by the recorder, without a time zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

/// The time-zone information exposed by the recorder.
///
/// `None` means that the recorder did not provide a usable value.  In
/// particular, an unknown NTP index must not be replaced with a guessed offset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimeZone {
    pub offset_seconds: Option<i32>,
    pub dst_enabled: Option<bool>,
}

impl DateTime {
    /// Builds a valid civil date/time.
    pub fn new(year: u16, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> Option<Self> {
        let value = Self { year, month, day, hour, minute, second };
        value.is_valid().then_some(value)
    }

    /// Parses `YYYY-M-D H:M:S`; all fields except the year may have one digit.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split_whitespace();
        let date = parts.next()?;
        let time = parts.next()?;
        if parts.next().is_some() {
            return None;
        }

        let mut date = date.split('-');
        let year = date.next()?;
        let month = date.next()?;
        let day = date.next()?;
        if date.next().is_some() || year.len() != 4 || !year.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut time = time.split(':');
        let hour = time.next()?;
        let minute = time.next()?;
        let second = time.next()?;
        if time.next().is_some() {
            return None;
        }

        Self::new(
            year.parse().ok()?,
            parse_small(month)?,
            parse_small(day)?,
            parse_small(hour)?,
            parse_small(minute)?,
            parse_small(second)?,
        )
    }

    /// Formats the timestamp used by RTSP playback query parameters.
    pub fn to_query(self) -> String {
        format!(
            "{:04}_{:02}_{:02}_{:02}_{:02}_{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// Formats the local timestamp accepted by `mediaFileFind` conditions.
    pub fn to_cgi_string(self) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// Converts this local civil time to Unix seconds using a fixed offset.
    ///
    /// The offset is the recorder's local offset east of UTC, in seconds.  A
    /// negative offset therefore moves the corresponding Unix value forward.
    pub fn to_unix(self, offset_seconds: i32) -> Option<i64> {
        if !self.is_valid() {
            return None;
        }
        let days =
            days_from_civil(i64::from(self.year), i64::from(self.month), i64::from(self.day));
        let seconds = days.checked_mul(86_400)?.checked_add(
            i64::from(self.hour) * 3_600 + i64::from(self.minute) * 60 + i64::from(self.second),
        )?;
        seconds.checked_sub(i64::from(offset_seconds))
    }

    /// Converts Unix seconds to a local civil time using a fixed offset.
    pub fn from_unix(timestamp: i64, offset_seconds: i32) -> Option<Self> {
        let local = timestamp.checked_add(i64::from(offset_seconds))?;
        let days = local.div_euclid(86_400);
        let seconds = local.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days)?;
        Self::new(
            year,
            month,
            day,
            u8::try_from(seconds / 3_600).ok()?,
            u8::try_from((seconds % 3_600) / 60).ok()?,
            u8::try_from(seconds % 60).ok()?,
        )
    }

    /// Returns whether the fields describe a real civil date and time.
    pub fn is_valid(self) -> bool {
        self.year != 0
            && self.hour <= 23
            && self.minute <= 59
            && self.second <= 59
            && days_in_month(self.year, self.month)
                .is_some_and(|days| self.day >= 1 && self.day <= days)
    }
}

impl fmt::Display for DateTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_cgi_string())
    }
}

impl FromStr for DateTime {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text).ok_or(())
    }
}

/// Number of days in a month, or `None` for an invalid month.
pub fn days_in_month(year: u16, month: u8) -> Option<u8> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if is_leap_year(year) { 29 } else { 28 }),
        _ => None,
    }
}

/// The first month after the supplied month, represented as `(year, month)`.
pub fn next_month(year: u16, month: u8) -> Option<(u16, u8)> {
    match month {
        1..=11 => Some((year, month + 1)),
        12 => year.checked_add(1).map(|year| (year, 1)),
        _ => None,
    }
}

pub const fn is_leap_year(year: u16) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn parse_small(text: &str) -> Option<u8> {
    if text.is_empty() || text.len() > 2 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

// Days since 1970-01-01, using the proleptic Gregorian calendar.  These are
// the civil-calendar algorithms from Howard Hinnant's public-domain chrono
// date algorithms, written with Euclidean division for pre-epoch values.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_prime = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> Option<(u16, u8, u8)> {
    let days = days.checked_add(719_468)?;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    Some((u16::try_from(year).ok()?, u8::try_from(month).ok()?, u8::try_from(day).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_cgi_dates() {
        let value = DateTime::parse("2024-2-3 4:5:6").unwrap();
        assert_eq!(value, DateTime { year: 2024, month: 2, day: 3, hour: 4, minute: 5, second: 6 });
        assert_eq!(value.to_query(), "2024_02_03_04_05_06");
        assert_eq!(value.to_cgi_string(), "2024-02-03 04:05:06");
        assert_eq!(DateTime::parse("2024-02-03 04:05:06"), Some(value));
        assert_eq!("2024-2-3 4:5:6".parse::<DateTime>(), Ok(value));
    }

    #[test]
    fn rejects_malformed_and_impossible_dates() {
        for text in [
            "",
            "2024-1-1",
            "2024-1-1 0:0:0 extra",
            "24-1-1 0:0:0",
            "2024-001-1 0:0:0",
            "2024-1-1 0:0",
            "2024-1-1 0:0:0:0",
            "2024-0-1 0:0:0",
            "2024-13-1 0:0:0",
            "2023-2-29 0:0:0",
            "2024-4-31 0:0:0",
            "2024-1-0 0:0:0",
            "2024-1-1 24:0:0",
            "2024-1-1 0:60:0",
            "2024-1-1 0:0:60",
            "0000-1-1 0:0:0",
        ] {
            assert_eq!(DateTime::parse(text), None, "{text}");
        }
    }

    #[test]
    fn converts_epoch_and_negative_offsets() {
        let epoch = DateTime::parse("1970-1-1 0:0:0").unwrap();
        assert_eq!(epoch.to_unix(0), Some(0));
        assert_eq!(DateTime::from_unix(0, 0), Some(epoch));
        assert_eq!(epoch.to_unix(-3 * 3_600), Some(10_800));
        assert_eq!(DateTime::from_unix(10_800, -3 * 3_600), Some(epoch));
        assert_eq!(DateTime::from_unix(-1, 0), DateTime::parse("1969-12-31 23:59:59"));
        assert_eq!(DateTime::from_unix(-1, 0).unwrap().to_unix(0), Some(-1));
    }

    #[test]
    fn converts_across_year_and_leap_day() {
        let end = DateTime::parse("2023-12-31 23:59:59").unwrap();
        let start = DateTime::parse("2024-1-1 0:0:0").unwrap();
        let timestamp = end.to_unix(0).unwrap();
        assert_eq!(DateTime::from_unix(timestamp + 1, 0), Some(start));
        assert_eq!(start.to_unix(0), Some(timestamp + 1));

        let february = DateTime::parse("2024-2-28 23:59:59").unwrap();
        let leap = DateTime::parse("2024-2-29 0:0:0").unwrap();
        assert_eq!(DateTime::from_unix(february.to_unix(0).unwrap() + 1, 0), Some(leap));
        assert_eq!(days_in_month(2024, 2), Some(29));
        assert_eq!(days_in_month(1900, 2), Some(28));
        assert_eq!(days_in_month(2000, 2), Some(29));
        assert_eq!(next_month(2024, 12), Some((2025, 1)));
        assert_eq!(next_month(2024, 2), Some((2024, 3)));
        assert_eq!(next_month(2024, 13), None);
    }

    #[test]
    fn time_zone_default_is_unknown() {
        let zone = TimeZone::default();
        assert_eq!(zone.offset_seconds, None);
        assert_eq!(zone.dst_enabled, None);
        let copied = zone;
        assert_eq!(copied, zone);
    }
}
