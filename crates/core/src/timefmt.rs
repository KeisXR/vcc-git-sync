// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::time::{SystemTime, UNIX_EPOCH};

/// Format a Unix millisecond timestamp as UTC `YYYY-MM-DDTHH:MM:SSZ`.
pub fn format_unix_millis(ms: i64) -> String {
    // LiteDB uses these sentinels for DateTime.MinValue / MaxValue.
    if ms == 253_402_300_800_000 {
        return "9999-12-31T23:59:59Z".to_string();
    }
    if ms == -62_135_596_800_000 {
        return "0001-01-01T00:00:00Z".to_string();
    }
    let secs = div_floor(ms, 1000);
    let millis = ms - secs * 1000;
    let days = div_floor(secs, 86_400);
    let sod = secs - days * 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    if millis == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
    }
}

pub fn format_unix_seconds(secs: i64) -> String {
    if secs.abs() > 10_000_000_000 {
        format_unix_millis(secs)
    } else {
        format_unix_millis(secs.saturating_mul(1000))
    }
}

pub fn now_rfc3339() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    format_unix_millis(ms)
}

pub fn stamp_for_path() -> String {
    now_rfc3339().replace(['-', ':', '.'], "")
}

fn div_floor(a: i64, b: i64) -> i64 {
    let q = a / b;
    let r = a % b;
    if r != 0 && (a < 0) != (b < 0) {
        q - 1
    } else {
        q
    }
}

/// Howard Hinnant's `civil_from_days`. `z` is days since 1970-01-01.
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = div_floor(z, 146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (year as i32, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_and_known_dates() {
        assert_eq!(format_unix_millis(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_millis(1_000), "1970-01-01T00:00:01Z");
        assert_eq!(format_unix_millis(-1_000), "1969-12-31T23:59:59Z");
        // 2026-11-04T01:02:03Z
        assert_eq!(
            format_unix_millis(1_793_754_123_000),
            "2026-11-04T01:02:03Z"
        );
    }
}
