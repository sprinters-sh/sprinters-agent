//! Times as S3 writes them, always in UTC.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_millis() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(now.as_millis()).unwrap_or(u64::MAX)
}

/// The Unix time of e.g. `2026-12-29T23:11:48.000Z`, without fractions of a second.
pub fn parse(text: &str) -> Option<u64> {
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<u64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    if year < 1970 || !(1..=12).contains(&month) || !(1..=31).contains(&day) || !text.ends_with('Z') {
        return None;
    }
    // Years start in March, so that the leap day is their last one
    let (y, m) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day - 1 - 719_468;
    Some(((days * 24 + hour) * 60 + minute) * 60 + second)
}

/// The date and time of a signature, e.g. `20261229T231148Z`.
pub fn format_compact(unix_time: u64) -> String {
    let (days, seconds) = (unix_time / 86_400 + 719_468, unix_time % 86_400);
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let m = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * m + 2) / 5 + 1;
    let month = if m < 10 { m + 3 } else { m - 9 };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z", seconds / 3600, seconds / 60 % 60, seconds % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_times() {
        for (text, compact, unix_time) in [
            ("1970-01-01T00:00:00.000Z", "19700101T000000Z", 0),
            ("2024-02-29T23:59:59.000Z", "20240229T235959Z", 1_709_251_199),
            ("2026-12-29T23:11:48.000Z", "20261229T231148Z", 1_798_585_908),
            ("2100-03-01T00:00:00Z", "21000301T000000Z", 4_107_542_400),
        ] {
            assert_eq!(parse(text), Some(unix_time), "{text}");
            assert_eq!(format_compact(unix_time), compact);
        }
    }

    #[test]
    fn invalid_times() {
        for text in ["", "2026-12-29", "2026-13-29T23:11:48Z", "2026-12-29T23:11:48+01:00", "x026-12-29T23:11:48Z"] {
            assert_eq!(parse(text), None, "{text}");
        }
    }
}
