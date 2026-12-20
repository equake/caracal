//! The times a device tells, which are by its own clock: without a time zone.

use crate::DateTime;

/// Seconds since 1970, as if the device's clock were in UTC.
pub fn seconds(t: DateTime) -> i64 {
    // Howard Hinnant's days from civil.
    let (m, d) = (i64::from(t.month), i64::from(t.day));
    let y = i64::from(t.year) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + i64::from(t.hour) * 3600 + i64::from(t.minute) * 60 + i64::from(t.second)
}

/// The reverse of [`seconds`].
pub fn time_at(seconds: i64) -> DateTime {
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    DateTime {
        year: year.clamp(0, 9999) as u16,
        month: month as u8,
        day: day as u8,
        hour: (rest / 3600) as u8,
        minute: (rest / 60 % 60) as u8,
        second: (rest % 60) as u8,
    }
}

/// The time of day, as `14:05:09`.
pub fn time_of_day(t: DateTime) -> String {
    format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_back_and_forth() {
        let at = DateTime { year: 2024, month: 2, day: 29, hour: 23, minute: 59, second: 58 };
        assert_eq!(seconds(at), 1_709_251_198);
        for s in [0, -1, 951_782_399, 951_782_400, 1_709_251_198, 4_102_444_800] {
            assert_eq!(seconds(time_at(s)), s);
        }
        let next = time_at(seconds(at) + 3);
        assert_eq!((next.month, next.day, next.hour, next.second), (3, 1, 0, 1));
    }
}
