//! Dependency-free timestamp helpers.
//!
//! The TS source stores `Date` objects, which serialise to ISO-8601 strings via
//! `Date.prototype.toISOString()`. To stay wire-compatible without pulling in
//! `chrono`, we format the current time the same way the sibling Rust ports do
//! (`memory-store`, `artifact-store`).

use std::time::{SystemTime, UNIX_EPOCH};

/// Current time as an ISO-8601 / RFC-3339 UTC string with millisecond
/// precision, e.g. `2026-06-11T09:21:00.000Z` — matching JS
/// `new Date().toISOString()`.
pub(crate) fn now_iso8601() -> String {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = since_epoch.as_secs();
    let millis = since_epoch.subsec_millis();

    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let days = (total_secs / 86_400) as i64;
    let (year, month, day) = civil_from_days(days);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Convert a count of days since 1970-01-01 into a `(year, month, day)` civil
/// date. Port of Howard Hinnant's `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn is_leap(year: i64) -> bool {
        (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
    }

    fn days_in_month(year: i64, month: u32) -> u32 {
        match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            _ if is_leap(year) => 29,
            _ => 28,
        }
    }

    /// Reference calendar: step one day at a time from 1970-01-01, sharing no
    /// arithmetic with `civil_from_days`.
    #[test]
    fn civil_from_days_matches_a_day_by_day_calendar() {
        let (mut year, mut month, mut day) = (1970_i64, 1_u32, 1_u32);
        // 160_000 days is about 438 years: it crosses 2000 and 2400 (leap
        // centuries) and 2100, 2200, 2300 (non-leap centuries).
        for days in 0..=160_000_i64 {
            assert_eq!(civil_from_days(days), (year, month, day), "day {days}");
            day += 1;
            if day > days_in_month(year, month) {
                day = 1;
                month += 1;
                if month > 12 {
                    month = 1;
                    year += 1;
                }
            }
        }
    }

    #[test]
    fn civil_from_days_handles_dates_before_the_epoch() {
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(-365), (1969, 1, 1));
        assert_eq!(civil_from_days(-719_468), (0, 3, 1));
        // Year 0 is a leap year in the proleptic Gregorian calendar.
        assert_eq!(civil_from_days(-719_469), (0, 2, 29));
        assert_eq!(civil_from_days(-719_469 - 366), (-1, 2, 28));
        // 1600-03-01 is the start of a 400-year era.
        assert_eq!(civil_from_days(-135_080), (1600, 3, 1));
        // Shifted day -146_097 falls exactly on an era boundary: year -400 is
        // a leap year, so the day before 400-03-01 BC is its February 29.
        assert_eq!(civil_from_days(-865_565), (-400, 3, 1));
        assert_eq!(civil_from_days(-865_566), (-400, 2, 29));
    }

    fn epoch_millis(ts: &str) -> u128 {
        let num = |range: std::ops::Range<usize>| ts[range].parse::<u64>().unwrap();
        let (year, month, day) = (num(0..4) as i64, num(5..7) as u32, num(8..10));
        let mut days = 0_u64;
        for y in 1970..year {
            days += if is_leap(y) { 366 } else { 365 };
        }
        for m in 1..month {
            days += u64::from(days_in_month(year, m));
        }
        days += day - 1;
        let secs = days * 86_400 + num(11..13) * 3_600 + num(14..16) * 60 + num(17..19);
        u128::from(secs) * 1_000 + u128::from(num(20..23))
    }

    fn now_millis() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis()
    }

    #[test]
    fn now_iso8601_is_the_current_time_in_js_iso_format() {
        for _ in 0..50 {
            let before = now_millis();
            let ts = now_iso8601();
            let after = now_millis();

            assert_eq!(ts.len(), 24, "{ts}");
            assert!(ts.ends_with('Z'), "{ts}");
            let stamp = epoch_millis(&ts);
            assert!((before..=after).contains(&stamp), "{ts}: {before}..{after}");
            std::thread::sleep(Duration::from_millis(7));
        }
    }

    #[test]
    fn milliseconds_are_always_zero_padded_to_three_digits() {
        // Wait for a clock reading in the first ten milliseconds of a second,
        // where a missing pad would shorten the string.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let ts = now_iso8601();
            assert_eq!(ts.len(), 24, "{ts}");
            if ts[20..22] == *"00" {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "never observed a millisecond below 10"
            );
            std::thread::sleep(Duration::from_micros(300));
        }
    }
}
