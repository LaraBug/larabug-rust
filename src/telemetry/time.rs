//! Times in the formats the PHP SDK sends, which differ per stream. All in
//! UTC: the server reads each with its offset, or as UTC without one.

use std::time::{SystemTime, UNIX_EPOCH};

/// A moment split into its calendar parts, in UTC.
struct Parts {
    year: i64,
    month: i64,
    day: i64,
    hour: u64,
    minute: u64,
    second: u64,
    millisecond: u32,
}

fn parts(time: SystemTime) -> Parts {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = since_epoch.as_secs();
    let days = i64::try_from(seconds / 86_400).unwrap_or_default();
    let of_day = seconds % 86_400;

    // Howard Hinnant's `civil_from_days`, which turns a count of days since
    // 1970 into a date without any table.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let of_era = shifted.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let day_of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);

    Parts {
        year,
        month,
        day,
        hour: of_day / 3600,
        minute: of_day % 3600 / 60,
        second: of_day % 60,
        millisecond: since_epoch.subsec_millis(),
    }
}

/// `2026-12-08 10:00:00.123`, a request's `timestamp`.
pub(crate) fn with_milliseconds(time: SystemTime) -> String {
    let p = parts(time);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        p.year, p.month, p.day, p.hour, p.minute, p.second, p.millisecond
    )
}

/// `2026-12-08 10:00:00`, a command's `started_at` and a task's `ran_at`.
pub(crate) fn plain(time: SystemTime) -> String {
    let p = parts(time);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        p.year, p.month, p.day, p.hour, p.minute, p.second
    )
}

/// `2026-12-08T10:00:00+00:00`, the times of a job.
pub(crate) fn iso8601(time: SystemTime) -> String {
    let p = parts(time);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}+00:00",
        p.year, p.month, p.day, p.hour, p.minute, p.second
    )
}

/// `2026-12-08T10:00:00.123+00:00`, a log line's `timestamp`.
pub(crate) fn iso8601_with_milliseconds(time: SystemTime) -> String {
    let p = parts(time);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}+00:00",
        p.year, p.month, p.day, p.hour, p.minute, p.second, p.millisecond
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn formats_each_stream_s_times() {
        let time = UNIX_EPOCH + Duration::from_millis(1_796_400_000_123);

        assert_eq!(with_milliseconds(time), "2026-12-04 16:00:00.123");
        assert_eq!(plain(time), "2026-12-04 16:00:00");
        assert_eq!(iso8601(time), "2026-12-04T16:00:00+00:00");
        assert_eq!(
            iso8601_with_milliseconds(time),
            "2026-12-04T16:00:00.123+00:00"
        );
        assert_eq!(plain(UNIX_EPOCH), "1970-01-01 00:00:00");
        // A leap day.
        let leap = UNIX_EPOCH + Duration::from_secs(1_709_164_800);
        assert_eq!(plain(leap), "2024-02-29 00:00:00");
    }
}
