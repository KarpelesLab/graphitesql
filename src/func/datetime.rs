//! Date/time functions and `printf`/`format`.
//!
//! This is a faithful, dependency-free port of SQLite's `date.c` (3.55). Time
//! values are represented internally as an integer Julian Day number scaled to
//! milliseconds (`ijd = JD * 86_400_000`), exactly as upstream does, so the
//! arithmetic — and therefore the formatted output — matches `sqlite3`.
//!
//! Values are UTC. The `localtime` / `utc` modifiers convert with the process
//! time zone exactly as SQLite's `toLocaltime` does with `localtime_r`: with
//! the `std` feature the zone follows `TZ` and `/etc/localtime` the way glibc
//! resolves them, read from the system zoneinfo (TZif files and POSIX `TZ`
//! strings; see the `tz` module), including SQLite's mapping of years outside
//! 1970..2037 into an equivalent year. Without `std` there is no zone
//! database, and they behave as SQLite does in a UTC process (the value is
//! renormalized but not shifted). All other behavior mirrors SQLite, and the
//! results are verified differentially against the real `sqlite3` CLI.
//!
//! The current time (`'now'`, the no-argument forms) needs a clock, which a
//! `no_std` crate has no portable access to; those forms return `NULL` rather
//! than a wrong answer. With the `std` feature a real clock is wired in.

use super::ops as eval;
use crate::value::Value;
use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;

/// The largest Julian-day value (in ms) SQLite will represent: the end of year
/// 9999 (`INT_464269060799999`). A computation that pushes `ijd` past this (or
/// below 0) yields SQL NULL, mirroring SQLite's `validJulianDay`.
const JD_MAX: i64 = 464_269_060_799_999;

/// `iJD` of the Unix epoch, 1970-01-01 00:00:00.
const UNIX_EPOCH_IJD: i64 = 210_866_760_000_000;

/// A parsed date/time, mirroring SQLite's `DateTime` struct.
#[derive(Clone, Copy, Default)]
struct DateTime {
    ijd: i64, // Julian day number * 86_400_000 (ms)
    y: i32,   // year
    m: i32,   // month (1-12)
    d: i32,   // day (1-31)
    h: i32,   // hour (0-24)
    min: i32, // minute (0-59)
    tz: i32,  // timezone offset in minutes
    s: f64,   // seconds, including fractional part
    valid_jd: bool,
    valid_ymd: bool,
    valid_hms: bool,
    n_floor: i32,   // days the day-of-month overflowed (for the `floor` modifier)
    raw_s: bool,    // raw numeric value stored in `s`
    is_error: bool, // an overflow has occurred (permanently NULL)
    subsec: bool,   // display subsecond precision (`useSubsec`)
    is_utc: bool,   // time is known to be UTC
    is_local: bool, // time is known to be localtime
}

/// `validJulianDay`.
fn valid_julian_day(ijd: i64) -> bool {
    (0..=JD_MAX).contains(&ijd)
}

/// `sqlite3Isspace`: ASCII space and `\t\n\v\f\r`.
fn is_space(b: u8) -> bool {
    b == b' ' || (0x09..=0x0d).contains(&b)
}

/// Byte at `i`, or 0 past the end (C NUL-terminated string semantics).
fn at(z: &[u8], i: usize) -> u8 {
    z.get(i).copied().unwrap_or(0)
}

/// Read exactly `n` ASCII digits at `i` (one `getDigits` field) and check the
/// value is within `[min, max]`.
fn digits(z: &[u8], i: usize, n: usize, min: i32, max: i32) -> Option<i32> {
    let mut val = 0i32;
    for k in 0..n {
        let b = at(z, i + k);
        if !b.is_ascii_digit() {
            return None;
        }
        val = val * 10 + (b - b'0') as i32;
    }
    (min..=max).contains(&val).then_some(val)
}

/// `daysOfMonth`.
fn days_of_month(y: i32, m: i32) -> i32 {
    if (1u32.wrapping_shl(m as u32)) & 0x15aa != 0 {
        31
    } else if m != 2 {
        30
    } else if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) {
        29
    } else {
        28
    }
}

/// Port of `sqlite3AtoF`, returning the value only when the whole string is a
/// valid number (the C function's "positive return" case). Leading and trailing
/// whitespace is ignored; `Inf` (optionally signed, no trailing text) is
/// accepted as infinity.
fn ato_f(s: &str) -> Option<f64> {
    let z = s.as_bytes();
    let mut i = 0;
    while i < z.len() && is_space(z[i]) {
        i += 1;
    }
    let start = i;
    let mut neg = false;
    if at(z, i) == b'-' || at(z, i) == b'+' {
        neg = at(z, i) == b'-';
        i += 1;
    }
    let int_start = i;
    while at(z, i).is_ascii_digit() {
        i += 1;
    }
    let seen_digit = i > int_start;
    if at(z, i) == b'.' {
        i += 1;
        let frac_start = i;
        while at(z, i).is_ascii_digit() {
            i += 1;
        }
        if i == frac_start && !seen_digit {
            return None;
        }
    } else if !seen_digit {
        return if z[i..].eq_ignore_ascii_case(b"Inf") {
            Some(if neg {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            })
        } else {
            None
        };
    }
    if at(z, i) == b'e' || at(z, i) == b'E' {
        let mut j = i + 1;
        if at(z, j) == b'-' || at(z, j) == b'+' {
            j += 1;
        }
        if !at(z, j).is_ascii_digit() {
            return None;
        }
        while at(z, j).is_ascii_digit() {
            j += 1;
        }
        i = j;
    }
    let end = i;
    while i < z.len() && is_space(z[i]) {
        i += 1;
    }
    if i != z.len() {
        return None;
    }
    // Strip the sign and reapply it; the magnitude converts exactly like
    // `sqlite3AtoF` (via `sqlite3Fp10Convert2`).
    let body = &s[if end > start && (z[start] == b'+' || z[start] == b'-') {
        start + 1
    } else {
        start
    }..end];
    let v = crate::util::fpdecode::parse_f64(body)?;
    Some(if neg { -v } else { v })
}

impl DateTime {
    /// Port of `datetimeError`: mark the value permanently invalid. SQLite
    /// `memset`s the struct and sets `isError`; once set nothing clears it
    /// (other than the `utc` modifier's own reset), so the value renders NULL.
    fn datetime_error(&mut self) {
        *self = DateTime {
            is_error: true,
            ..DateTime::default()
        };
    }

    /// `clearYMD_HMS_TZ`.
    fn clear_ymd_hms_tz(&mut self) {
        self.valid_ymd = false;
        self.valid_hms = false;
        self.tz = 0;
    }

    /// Port of `computeJD`: derive `ijd` from Y/M/D (+ H/M/S/TZ).
    fn compute_jd(&mut self) {
        if self.valid_jd {
            return;
        }
        let (mut y, mut m, d);
        if self.valid_ymd {
            y = self.y;
            m = self.m;
            d = self.d;
        } else {
            // No YMD specified: assume 2000-01-01; a bare `24:00` time is
            // the start of the following day.
            y = 2000;
            m = 1;
            if self.valid_hms && self.h == 24 {
                self.h = 0;
                d = 2;
            } else {
                d = 1;
            }
        }
        if !(-4713..=9999).contains(&y) || self.raw_s {
            self.datetime_error();
            return;
        }
        if m <= 2 {
            y -= 1;
            m += 12;
        }
        let (y, m, d) = (y as i64, m as i64, d as i64);
        let a = (y + 4800) / 100;
        let b = 38 - a + a / 4;
        let x1 = 36525 * (y + 4716) / 100;
        let x2 = 306_001 * (m + 1) / 10000;
        self.ijd = (((x1 + x2 + d + b) as f64 - 1524.5) * 86_400_000.0) as i64;
        self.valid_jd = true;
        if self.valid_hms {
            self.ijd += self.h as i64 * 3_600_000
                + self.min as i64 * 60_000
                + (self.s * 1000.0 + 0.5) as i64;
            if self.tz != 0 {
                self.ijd -= self.tz as i64 * 60_000;
                self.valid_ymd = false;
                self.valid_hms = false;
                self.tz = 0;
                self.is_utc = true;
                self.is_local = false;
            }
        }
    }

    /// Port of `computeFloor`: how many days the day-of-month overflows the
    /// month's length (consumed by the `floor` modifier).
    fn compute_floor(&mut self) {
        let mx = days_of_month(self.y, self.m);
        self.n_floor = if self.d > mx { self.d - mx } else { 0 };
    }

    /// Port of `computeYMD`.
    fn compute_ymd(&mut self) {
        if self.valid_ymd {
            return;
        }
        if !self.valid_jd {
            self.y = 2000;
            self.m = 1;
            self.d = 1;
        } else if !valid_julian_day(self.ijd) {
            self.datetime_error();
            return;
        } else {
            let z = ((self.ijd + 43_200_000) / 86_400_000) as i32;
            let alpha = ((z as f64 + 32044.75) / 36524.25) as i32 - 52;
            let a = z + 1 + alpha - ((alpha + 100) / 4) + 25;
            let b = a + 1524;
            let c = ((b as f64 - 122.1) / 365.25) as i32;
            let d = (36525 * (c & 32767)) / 100;
            let e = ((b - d) as f64 / 30.6001) as i32;
            let x1 = (30.6001 * e as f64) as i32;
            self.d = b - d - x1;
            self.m = if e < 14 { e - 1 } else { e - 13 };
            self.y = if self.m > 2 { c - 4716 } else { c - 4715 };
        }
        self.valid_ymd = true;
    }

    /// Port of `computeHMS`.
    fn compute_hms(&mut self) {
        if self.valid_hms {
            return;
        }
        self.compute_jd();
        let day_ms = ((self.ijd + 43_200_000) % 86_400_000) as i32;
        self.s = (day_ms % 60000) as f64 / 1000.0;
        let day_min = day_ms / 60000;
        self.min = day_min % 60;
        self.h = day_min / 60;
        self.raw_s = false;
        self.valid_hms = true;
    }

    fn compute_ymd_hms(&mut self) {
        self.compute_ymd();
        self.compute_hms();
    }

    /// `daysAfterJan01`.
    fn days_after_jan01(&self) -> i32 {
        let mut jan01 = *self;
        jan01.valid_jd = false;
        jan01.m = 1;
        jan01.d = 1;
        jan01.compute_jd();
        ((self.ijd - jan01.ijd + 43_200_000) / 86_400_000) as i32
    }

    /// `daysAfterMonday`: 0 = Monday … 6 = Sunday.
    fn days_after_monday(&self) -> i32 {
        (((self.ijd + 43_200_000) / 86_400_000) % 7) as i32
    }

    /// `daysAfterSunday`: 0 = Sunday … 6 = Saturday.
    fn days_after_sunday(&self) -> i32 {
        (((self.ijd + 129_600_000) / 86_400_000) % 7) as i32
    }

    /// The Thursday of the ISO week containing `self` (for `%G`/`%g`/`%V`).
    fn iso_thursday(&self) -> DateTime {
        let mut y = *self;
        y.ijd += (3 - self.days_after_monday()) as i64 * 86_400_000;
        y.valid_ymd = false;
        y.compute_ymd();
        y
    }
}

/// Port of `parseTimezone`. Returns `true` on success.
fn parse_timezone(z: &[u8], mut i: usize, p: &mut DateTime) -> bool {
    while is_space(at(z, i)) {
        i += 1;
    }
    p.tz = 0;
    let sgn = match at(z, i) {
        b'-' => -1,
        b'+' => 1,
        b'Z' | b'z' => {
            i += 1;
            p.is_local = false;
            p.is_utc = true;
            while is_space(at(z, i)) {
                i += 1;
            }
            return at(z, i) == 0;
        }
        c => return c == 0,
    };
    i += 1;
    let Some(hr) = digits(z, i, 2, 0, 14) else {
        return false;
    };
    if at(z, i + 2) != b':' {
        return false;
    }
    let Some(mn) = digits(z, i + 3, 2, 0, 59) else {
        return false;
    };
    i += 5;
    p.tz = sgn * (mn + hr * 60);
    if p.tz == 0 {
        p.is_local = false;
        p.is_utc = true;
    }
    while is_space(at(z, i)) {
        i += 1;
    }
    at(z, i) == 0
}

/// Port of `parseHhMmSs`: `HH:MM[:SS[.FFFF]]`, optionally followed by a
/// timezone when `allow_tz`. Returns `true` on success.
fn parse_hh_mm_ss(z: &[u8], p: &mut DateTime, allow_tz: bool) -> bool {
    let Some(h) = digits(z, 0, 2, 0, 24) else {
        return false;
    };
    if at(z, 2) != b':' {
        return false;
    }
    let Some(m) = digits(z, 3, 2, 0, 59) else {
        return false;
    };
    let mut i = 5;
    let mut s = 0;
    let mut ms = 0.0;
    if at(z, i) == b':' {
        i += 1;
        let Some(sv) = digits(z, i, 2, 0, 59) else {
            return false;
        };
        s = sv;
        i += 2;
        if at(z, i) == b'.' && at(z, i + 1).is_ascii_digit() {
            let mut scale = 1.0;
            i += 1;
            while at(z, i).is_ascii_digit() {
                ms = ms * 10.0 + (z[i] - b'0') as f64;
                scale *= 10.0;
                i += 1;
            }
            ms /= scale;
            // Truncate to avoid sub-millisecond rounding into the next second.
            if ms > 0.999 {
                ms = 0.999;
            }
        }
    }
    // `24:00[:00]` is the only valid time with hour 24.
    if h == 24 && (m != 0 || s != 0 || ms != 0.0) {
        return false;
    }
    p.valid_jd = false;
    p.raw_s = false;
    p.valid_hms = true;
    p.h = h;
    p.min = m;
    p.s = s as f64 + ms;
    if !allow_tz {
        // Whitespace may follow a time shift, but no timezone.
        while is_space(at(z, i)) {
            i += 1;
        }
        return at(z, i) == 0;
    }
    parse_timezone(z, i, p)
}

/// Port of `parseYyyyMmDd`: `YYYY-MM-DD[( |T)HH:MM[:SS[.FFF]]][tz]`.
fn parse_yyyy_mm_dd(z: &[u8], p: &mut DateTime) -> bool {
    let (neg, mut i) = if at(z, 0) == b'-' {
        (true, 1)
    } else {
        (false, 0)
    };
    let Some(mut y) = digits(z, i, 4, 0, 14712) else {
        return false;
    };
    if at(z, i + 4) != b'-' {
        return false;
    }
    let Some(mut m) = digits(z, i + 5, 2, 1, 12) else {
        return false;
    };
    if at(z, i + 7) != b'-' {
        return false;
    }
    let Some(mut d) = digits(z, i + 8, 2, 1, 31) else {
        return false;
    };
    if neg {
        y = -y;
    }
    i += 10;
    while is_space(at(z, i)) || at(z, i) == b'T' {
        i += 1;
    }
    if parse_hh_mm_ss(&z[i.min(z.len())..], p, true) {
        if p.h == 24 {
            // `YYYY-MM-DD 24:00` is midnight at the start of the next day.
            let mx = days_of_month(y, m);
            p.h = 0;
            d += 1;
            if d > mx {
                d -= mx;
                m += 1;
                if m > 12 {
                    m = 1;
                    y += 1;
                }
            }
        }
    } else if at(z, i) == 0 {
        p.valid_hms = false;
    } else {
        return false;
    }
    p.valid_jd = false;
    p.valid_ymd = true;
    p.y = y;
    p.m = m;
    p.d = d;
    p.compute_floor();
    if p.tz != 0 {
        p.compute_jd();
    }
    true
}

/// Set `p` to the current UTC time (`setDateTimeToCurrent`). Requires a clock,
/// available only with the `std` feature; returns `false` (=> NULL) otherwise.
fn set_to_now(p: &mut DateTime) -> bool {
    match current_ijd() {
        Some(ijd) if ijd > 0 => {
            p.ijd = ijd;
            p.valid_jd = true;
            p.is_utc = true;
            p.is_local = false;
            p.clear_ymd_hms_tz();
            true
        }
        _ => false,
    }
}

#[cfg(feature = "std")]
fn current_ijd() -> Option<i64> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis() as i64;
    Some(ms + UNIX_EPOCH_IJD)
}

#[cfg(not(feature = "std"))]
fn current_ijd() -> Option<i64> {
    None
}

/// Port of `setRawDateNumber`: a bare number, a Julian day if in range.
fn set_raw_date_number(p: &mut DateTime, r: f64) {
    p.s = r;
    p.raw_s = true;
    if (0.0..5_373_484.5).contains(&r) {
        p.ijd = (r * 86_400_000.0 + 0.5) as i64;
        p.valid_jd = true;
    }
}

/// Port of `parseDateOrTime`. Returns `true` on success.
fn parse_date_or_time(z: &str, p: &mut DateTime) -> bool {
    let b = z.as_bytes();
    if parse_yyyy_mm_dd(b, p) || parse_hh_mm_ss(b, p, true) {
        true
    } else if z.eq_ignore_ascii_case("now") {
        set_to_now(p)
    } else if let Some(r) = ato_f(z) {
        set_raw_date_number(p, r);
        true
    } else if z.eq_ignore_ascii_case("subsec") || z.eq_ignore_ascii_case("subsecond") {
        p.subsec = true;
        set_to_now(p)
    } else {
        false
    }
}

/// The broken-down local time of Unix time `t` (`localtime_r`): with `std`,
/// in the process time zone (see [`super::tz`]); without it, in UTC.
/// Returns `(year, month, day, hour, minute, second)`.
fn os_localtime(t: i64) -> (i64, i32, i32, i32, i32, i32) {
    #[cfg(feature = "std")]
    let t = t + super::tz::utc_offset(t);
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400) as i32;
    // Civil-from-days (proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as i32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as i32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, secs / 3600, secs / 60 % 60, secs % 60)
}

/// Port of `toLocaltime`: shift a UTC value to local time. Like SQLite, a
/// value outside 1970-01-01 .. 2038-01-18 is first mapped into an equivalent
/// year (`2000 + Y%4`), converted, and the year mapped back.
fn to_localtime(p: &mut DateTime) {
    p.compute_jd();
    if !valid_julian_day(p.ijd) {
        // There is no local time for a date that is out of range.
        p.datetime_error();
        return;
    }
    let (t, year_diff) = if p.ijd < 210_866_760_000_000 || p.ijd > 213_014_145_600_000 {
        let mut x = *p;
        x.compute_ymd_hms();
        let diff = (2000 + x.y % 4) - x.y;
        x.y += diff;
        x.valid_jd = false;
        x.compute_jd();
        (x.ijd / 1000 - 210_866_760_000, diff)
    } else {
        (p.ijd / 1000 - 210_866_760_000, 0)
    };
    let (y, m, d, h, min, s) = os_localtime(t);
    p.y = (y - year_diff as i64) as i32;
    p.m = m;
    p.d = d;
    p.h = h;
    p.min = min;
    p.s = s as f64 + (p.ijd % 1000) as f64 * 0.001;
    p.valid_ymd = true;
    p.valid_hms = true;
    p.valid_jd = false;
    p.raw_s = false;
    p.tz = 0;
    p.is_error = false;
}

/// Port of `autoAdjustDate`.
fn auto_adjust_date(p: &mut DateTime) {
    if !p.raw_s || p.valid_jd {
        p.raw_s = false;
    } else if p.s >= -210_866_760_000.0 && p.s <= 253_402_300_799.0 {
        let r = p.s * 1000.0 + UNIX_EPOCH_IJD as f64;
        p.clear_ymd_hms_tz();
        p.ijd = (r + 0.5) as i64;
        p.valid_jd = true;
        p.raw_s = false;
    }
}

/// `aXformType`: unit name, magnitude limit (a C `float`), ms-per-unit / 1000.
const XFORM: [(&str, f32, f32); 6] = [
    ("second", 4.6427e14, 1.0),
    ("minute", 7.7379e12, 60.0),
    ("hour", 1.2897e11, 3600.0),
    ("day", 5_373_485.0, 86400.0),
    ("month", 176_546.0, 2_592_000.0),
    ("year", 14713.0, 31_536_000.0),
];

/// Case-insensitive ASCII prefix test (`sqlite3_strnicmp(z, prefix, n)==0`).
fn has_prefix_ci(z: &str, prefix: &str) -> bool {
    z.len() >= prefix.len() && z.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Port of `parseModifier`. `idx` is the 1-based argument index of the
/// modifier (SQLite only allows `auto`/`julianday`/`unixepoch` at 1). Returns
/// `true` on success.
fn parse_modifier(p: &mut DateTime, z: &str, idx: usize) -> bool {
    let zb = z.as_bytes();
    match at(zb, 0).to_ascii_lowercase() {
        b'a' => {
            if z.eq_ignore_ascii_case("auto") {
                if idx > 1 {
                    return false;
                }
                auto_adjust_date(p);
                return true;
            }
            false
        }
        b'c' => {
            if z.eq_ignore_ascii_case("ceiling") {
                p.compute_jd();
                p.clear_ymd_hms_tz();
                p.n_floor = 0;
                return true;
            }
            false
        }
        b'e' => {
            // `end of day|month|year`: the last millisecond of the period.
            if !has_prefix_ci(z, "end of ") {
                return false;
            }
            if !p.valid_jd && !p.valid_ymd && !p.valid_hms {
                return false;
            }
            let unit = &z[7..];
            p.compute_ymd();
            p.valid_hms = true;
            p.h = 23;
            p.min = 59;
            p.s = 59.999;
            p.raw_s = false;
            p.tz = 0;
            p.valid_jd = false;
            if unit.eq_ignore_ascii_case("month") {
                p.d = days_of_month(p.y, p.m);
                p.n_floor = 0;
                true
            } else if unit.eq_ignore_ascii_case("year") {
                p.m = 12;
                p.d = 31;
                p.n_floor = 0;
                true
            } else {
                unit.eq_ignore_ascii_case("day")
            }
        }
        b'f' => {
            if z.eq_ignore_ascii_case("floor") {
                p.compute_jd();
                p.ijd -= p.n_floor as i64 * 86_400_000;
                p.n_floor = 0;
                p.clear_ymd_hms_tz();
                return true;
            }
            false
        }
        b'j' => {
            if z.eq_ignore_ascii_case("julianday") {
                if idx > 1 {
                    return false;
                }
                if p.valid_jd && p.raw_s {
                    p.raw_s = false;
                    return true;
                }
            }
            false
        }
        b'l' => {
            if z.eq_ignore_ascii_case("localtime") {
                if !p.is_local {
                    to_localtime(p);
                }
                p.is_utc = false;
                p.is_local = true;
                return true;
            }
            false
        }
        b'u' => {
            if z.eq_ignore_ascii_case("unixepoch") && p.raw_s {
                if idx > 1 {
                    return false;
                }
                let r = p.s * 1000.0 + UNIX_EPOCH_IJD as f64;
                if (0.0..464_269_060_800_000.0).contains(&r) {
                    p.clear_ymd_hms_tz();
                    p.ijd = (r + 0.5) as i64;
                    p.valid_jd = true;
                    p.raw_s = false;
                    return true;
                }
                false
            } else if z.eq_ignore_ascii_case("utc") {
                if !p.is_utc {
                    // Guess the UTC time whose local time is the value,
                    // refining the guess at most three times.
                    let subsec = p.subsec;
                    p.compute_jd();
                    let orig = p.ijd;
                    let mut guess = orig;
                    let mut err = 0i64;
                    let mut cnt = 0;
                    loop {
                        guess = guess.wrapping_sub(err);
                        let mut new = DateTime {
                            ijd: guess,
                            valid_jd: true,
                            ..DateTime::default()
                        };
                        to_localtime(&mut new);
                        if new.is_error {
                            p.datetime_error();
                            return true;
                        }
                        new.compute_jd();
                        err = new.ijd.wrapping_sub(orig);
                        if err == 0 || cnt >= 3 {
                            break;
                        }
                        cnt += 1;
                    }
                    *p = DateTime {
                        ijd: guess,
                        valid_jd: true,
                        is_utc: true,
                        subsec,
                        ..DateTime::default()
                    };
                }
                true
            } else {
                false
            }
        }
        b'w' => {
            // `weekday N` / `weekday -N`: move forward (or, with a `-`,
            // backward) to the next occurrence of weekday N (0 = Sunday); a
            // no-op if already on that weekday.
            if !has_prefix_ci(z, "weekday ") {
                return false;
            }
            let rest = &z[8..];
            let Some(r) = ato_f(rest) else {
                return false;
            };
            if !(-6.0..=6.0).contains(&r) {
                return false;
            }
            let n = r as i32;
            if !(r == 0.0 || r.to_bits() == (n as f64).to_bits()) {
                return false;
            }
            p.compute_ymd_hms();
            p.tz = 0;
            p.valid_jd = false;
            p.compute_jd();
            let mut zd = ((p.ijd + 129_600_000) / 86_400_000) % 7;
            let n = n.abs() as i64;
            if zd != n {
                if zd > n {
                    zd -= 7;
                }
                p.ijd += (n - zd) * 86_400_000;
                if rest.contains('-') {
                    p.ijd -= 7 * 86_400_000;
                }
            }
            p.clear_ymd_hms_tz();
            p.n_floor = 0;
            true
        }
        b's' => {
            if !has_prefix_ci(z, "start of ") {
                if z.eq_ignore_ascii_case("subsec") || z.eq_ignore_ascii_case("subsecond") {
                    p.subsec = true;
                    return true;
                }
                return false;
            }
            if !p.valid_jd && !p.valid_ymd && !p.valid_hms {
                return false;
            }
            let unit = &z[9..];
            p.compute_ymd();
            p.valid_hms = true;
            p.h = 0;
            p.min = 0;
            p.s = 0.0;
            p.raw_s = false;
            p.tz = 0;
            p.valid_jd = false;
            if unit.eq_ignore_ascii_case("month") {
                p.d = 1;
                p.n_floor = 0;
                true
            } else if unit.eq_ignore_ascii_case("year") {
                p.m = 1;
                p.d = 1;
                p.n_floor = 0;
                true
            } else {
                unit.eq_ignore_ascii_case("day")
            }
        }
        b'+' | b'-' | b'0'..=b'9' => parse_numeric_modifier(p, z),
        _ => false,
    }
}

/// The numeric branch of `parseModifier`: `±YYYY-MM-DD[ HH:MM[:SS]]`,
/// `[±]HH:MM[:SS[.FFF]]`, and `±NNN unit`.
fn parse_numeric_modifier(p: &mut DateTime, z: &str) -> bool {
    let zb = z.as_bytes();
    let z0 = zb[0];
    let mut n = 1;
    while n < zb.len() {
        let c = zb[n];
        if c == b':' || is_space(c) {
            break;
        }
        if c == b'-'
            && ((n == 5 && digits(zb, 1, 4, 0, 14712).is_some())
                || (n == 6 && digits(zb, 1, 5, 0, 14712).is_some()))
        {
            break;
        }
        n += 1;
    }
    let Some(r) = ato_f(&z[..n]) else {
        return false;
    };
    // `z` (as an index into `zb`) and `z2`, mirroring the C pointers.
    let mut zi = 0usize;
    let mut z2 = 0usize;
    if at(zb, n) == b'-' {
        // `(+|-)YYYY-MM-DD`: add/subtract years, months (0-11), days (0-30).
        if z0 != b'+' && z0 != b'-' {
            return false;
        }
        let yw = n - 1;
        let Some(y) = digits(zb, 1, yw, 0, 14712) else {
            return false;
        };
        if at(zb, n) != b'-' {
            return false;
        }
        let Some(mm) = digits(zb, n + 1, 2, 0, 12) else {
            return false;
        };
        if at(zb, n + 3) != b'-' {
            return false;
        }
        let Some(mut dd) = digits(zb, n + 4, 2, 0, 31) else {
            return false;
        };
        if n == 6 {
            zi += 1;
        }
        if mm >= 12 || dd >= 31 {
            return false;
        }
        p.compute_ymd_hms();
        p.valid_jd = false;
        if z0 == b'-' {
            p.y -= y;
            p.m -= mm;
            dd = -dd;
        } else {
            p.y += y;
            p.m += mm;
        }
        let x = if p.m > 0 {
            (p.m - 1) / 12
        } else {
            (p.m - 12) / 12
        };
        p.y += x;
        p.m -= x * 12;
        p.compute_floor();
        p.compute_jd();
        p.valid_hms = false;
        p.valid_ymd = false;
        p.ijd += dd as i64 * 86_400_000;
        if at(zb, zi + 11) == 0 {
            return true;
        }
        if is_space(at(zb, zi + 11))
            && digits(zb, zi + 12, 2, 0, 24).is_some()
            && at(zb, zi + 14) == b':'
            && digits(zb, zi + 15, 2, 0, 59).is_some()
        {
            z2 = zi + 12;
            n = 2;
        } else {
            return false;
        }
    }
    if at(zb, z2 + n) == b':' {
        // `[±]HH:MM[:SS[.FFF]]`: shift by the time of day; exactly `24:00`
        // shifts by a whole day.
        let time_only = z2 == zi;
        if !at(zb, z2).is_ascii_digit() {
            z2 += 1;
        }
        let mut tx = DateTime::default();
        if !parse_hh_mm_ss(&zb[z2.min(zb.len())..], &mut tx, false) {
            return false;
        }
        let is24hr = tx.h == 24;
        tx.compute_jd();
        tx.ijd -= 43_200_000;
        let day = tx.ijd / 86_400_000;
        tx.ijd -= day * 86_400_000;
        if is24hr {
            tx.ijd += 86_400_000;
        }
        if z0 == b'-' {
            tx.ijd = -tx.ijd;
        }
        p.compute_jd();
        p.clear_ymd_hms_tz();
        p.ijd += tx.ijd;
        if time_only {
            p.n_floor = 0;
        }
        return true;
    }

    // `±NNN unit`.
    let mut ui = zi + n;
    while is_space(at(zb, ui)) {
        ui += 1;
    }
    let unit = &zb[ui.min(zb.len())..];
    let mut un = unit.len();
    if !(3..=10).contains(&un) {
        return false;
    }
    if unit[un - 1].eq_ignore_ascii_case(&b's') {
        un -= 1;
    }
    p.compute_jd();
    let rounder = if r < 0.0 { -0.5 } else { 0.5 };
    p.n_floor = 0;
    let mut r = r;
    let mut ok = false;
    for (i, (name, limit, xform)) in XFORM.iter().enumerate() {
        let limit = *limit as f64;
        if name.len() == un
            && name.as_bytes().eq_ignore_ascii_case(&unit[..un])
            && r > -limit
            && r < limit
        {
            match i {
                4 => {
                    // Months: add whole months to M, then the fraction as days.
                    p.compute_ymd_hms();
                    p.m += r as i32;
                    let x = if p.m > 0 {
                        (p.m - 1) / 12
                    } else {
                        (p.m - 12) / 12
                    };
                    p.y += x;
                    p.m -= x * 12;
                    p.compute_floor();
                    p.valid_jd = false;
                    r -= (r as i32) as f64;
                }
                5 => {
                    p.compute_ymd_hms();
                    p.y += r as i32;
                    p.compute_floor();
                    p.valid_jd = false;
                    r -= (r as i32) as f64;
                }
                _ => {}
            }
            p.compute_jd();
            p.ijd += (r * 1000.0 * *xform as f64 + rounder) as i64;
            ok = true;
            break;
        }
    }
    p.clear_ymd_hms_tz();
    ok
}

/// SQLite reads text arguments as NUL-terminated C strings.
fn c_text(v: &Value) -> Option<String> {
    if matches!(v, Value::Null) {
        return None;
    }
    let mut s = eval::to_text(v);
    if let Some(nul) = s.find('\0') {
        s.truncate(nul);
    }
    Some(s)
}

/// Port of `isDate`: parse the `(timevalue, modifier, ...)` argument list into
/// a finished `DateTime`. Returns `None` if any part is NULL/invalid.
fn is_date(args: &[Value]) -> Option<DateTime> {
    let mut p = DateTime::default();
    let Some(first) = args.first() else {
        return set_to_now(&mut p).then_some(p);
    };
    match first {
        Value::Integer(i) => set_raw_date_number(&mut p, *i as f64),
        Value::Real(r) => set_raw_date_number(&mut p, *r),
        v => {
            let z = c_text(v)?;
            if !parse_date_or_time(&z, &mut p) {
                return None;
            }
        }
    }
    for (i, m) in args[1..].iter().enumerate() {
        let z = c_text(m)?;
        if !parse_modifier(&mut p, &z, i + 1) || p.is_error {
            return None;
        }
    }
    p.compute_jd();
    if p.is_error || !valid_julian_day(p.ijd) {
        return None;
    }
    if p.valid_ymd && p.d > 28 {
        // Normalize an overflowed YYYY-MM-DD (2023-02-31 -> 2023-03-03).
        p.valid_ymd = false;
    }
    Some(p)
}

// ---- output formatting ------------------------------------------------------

/// `YYYY-MM-DD` (or `-YYYY-MM-DD`), as `dateFunc`/`appendYear` render it.
fn fmt_date(p: &mut DateTime) -> String {
    p.compute_ymd();
    let y = p.y.abs();
    alloc::format!(
        "{}{}{}{}{}-{}{}-{}{}",
        if p.y < 0 { "-" } else { "" },
        (y / 1000) % 10,
        (y / 100) % 10,
        (y / 10) % 10,
        y % 10,
        (p.m / 10) % 10,
        p.m % 10,
        (p.d / 10) % 10,
        p.d % 10
    )
}

/// `HH:MM:SS` or, with `subsec`, `HH:MM:SS.SSS` (as `timeFunc` renders it).
fn fmt_time(p: &mut DateTime) -> String {
    p.compute_hms();
    if p.subsec {
        let s = (1000.0 * p.s + 0.5) as i32;
        alloc::format!(
            "{:02}:{:02}:{}{}.{}{}{}",
            p.h,
            p.min,
            (s / 10000) % 10,
            (s / 1000) % 10,
            (s / 100) % 10,
            (s / 10) % 10,
            s % 10
        )
    } else {
        alloc::format!("{:02}:{:02}:{:02}", p.h, p.min, p.s as i32)
    }
}

/// `date(...)` -> `YYYY-MM-DD`.
pub fn date(args: &[Value]) -> Value {
    match is_date(args) {
        Some(mut p) => Value::Text(fmt_date(&mut p).into()),
        None => Value::Null,
    }
}

/// `time(...)` -> `HH:MM:SS`.
pub fn time(args: &[Value]) -> Value {
    match is_date(args) {
        Some(mut p) => Value::Text(fmt_time(&mut p).into()),
        None => Value::Null,
    }
}

/// `datetime(...)` -> `YYYY-MM-DD HH:MM:SS`.
pub fn datetime(args: &[Value]) -> Value {
    match is_date(args) {
        Some(mut p) => {
            p.compute_ymd_hms();
            Value::Text(alloc::format!("{} {}", fmt_date(&mut p), fmt_time(&mut p)).into())
        }
        None => Value::Null,
    }
}

/// `julianday(...)` -> floating-point Julian day number.
pub fn julianday(args: &[Value]) -> Value {
    match is_date(args) {
        Some(p) => Value::Real(p.ijd as f64 / 86_400_000.0),
        None => Value::Null,
    }
}

/// `unixepoch(...)` -> seconds since 1970. Integer by default; with a
/// `subsec`/`subsecond` modifier, a real carrying the fractional (millisecond)
/// part, matching SQLite.
pub fn unixepoch(args: &[Value]) -> Value {
    match is_date(args) {
        Some(p) => {
            if p.subsec {
                Value::Real((p.ijd - UNIX_EPOCH_IJD) as f64 / 1000.0)
            } else {
                Value::Integer(p.ijd / 1000 - UNIX_EPOCH_IJD / 1000)
            }
        }
        None => Value::Null,
    }
}

/// `timediff(A, B)` -> the calendar time difference from B to A, formatted as
/// `(+|-)YYYY-MM-DD HH:MM:SS.SSS` (the amount of time to add to B to reach A).
///
/// Faithful port of SQLite's `timediffFunc`: parse both operands, choose the
/// sign by ordering them, then carry the calendar breakdown month-by-month so
/// that uneven month lengths and leap years come out exactly as upstream.
pub fn timediff(a: &Value, b: &Value) -> Value {
    let Some(mut d1) = is_date(core::slice::from_ref(a)) else {
        return Value::Null;
    };
    let Some(mut d2) = is_date(core::slice::from_ref(b)) else {
        return Value::Null;
    };
    d1.compute_ymd_hms();
    d2.compute_ymd_hms();

    // iJD of 0000-01-01 00:00:00, used to bias the residual so re-deriving Y/M/D
    // yields the day count (+1) and the clock fields directly.
    const BIAS: i64 = 148_699_540_800_000;
    let (sign, mut y, mut m);
    if d1.ijd >= d2.ijd {
        sign = '+';
        y = d1.y - d2.y;
        if y != 0 {
            d2.y = d1.y;
            d2.valid_jd = false;
            d2.compute_jd();
        }
        m = d1.m - d2.m;
        if m < 0 {
            y -= 1;
            m += 12;
        }
        if m != 0 {
            d2.m = d1.m;
            d2.valid_jd = false;
            d2.compute_jd();
        }
        while d1.ijd < d2.ijd {
            m -= 1;
            if m < 0 {
                m = 11;
                y -= 1;
            }
            d2.m -= 1;
            if d2.m < 1 {
                d2.m = 12;
                d2.y -= 1;
            }
            d2.valid_jd = false;
            d2.compute_jd();
        }
        d1.ijd -= d2.ijd;
        d1.ijd += BIAS;
    } else {
        sign = '-';
        y = d2.y - d1.y;
        if y != 0 {
            d2.y = d1.y;
            d2.valid_jd = false;
            d2.compute_jd();
        }
        m = d2.m - d1.m;
        if m < 0 {
            y -= 1;
            m += 12;
        }
        if m != 0 {
            d2.m = d1.m;
            d2.valid_jd = false;
            d2.compute_jd();
        }
        while d1.ijd > d2.ijd {
            m -= 1;
            if m < 0 {
                m = 11;
                y -= 1;
            }
            d2.m += 1;
            if d2.m > 12 {
                d2.m = 1;
                d2.y += 1;
            }
            d2.valid_jd = false;
            d2.compute_jd();
        }
        d1.ijd = d2.ijd - d1.ijd;
        d1.ijd += BIAS;
    }

    d1.clear_ymd_hms_tz();
    d1.compute_ymd_hms();

    Value::Text(
        alloc::format!(
            "{}{:04}-{:02}-{:02} {:02}:{:02}:{:06.3}",
            sign,
            y,
            m,
            d1.d - 1,
            d1.h,
            d1.min,
            d1.s
        )
        .into(),
    )
}

/// `strftime(format, timevalue, modifier, ...)`.
pub fn strftime(args: &[Value]) -> Value {
    let Some(fmt) = args.first() else {
        return Value::Null;
    };
    // SQLite coerces a non-text format to text (`strftime(123)` -> "123",
    // `strftime(x'41')` -> "A"); only a NULL format yields NULL.
    let Some(fmt) = c_text(fmt) else {
        return Value::Null;
    };
    let Some(mut p) = is_date(&args[1..]) else {
        return Value::Null;
    };
    // Non-UTF-8 format text: its bad bytes are copied as they are (no
    // conversion starts with one).
    let raw: &[u8] = match &args[0] {
        Value::Text(t) => t.as_bytes(),
        Value::Blob(b) => b,
        _ => b"",
    };
    let raw = &raw[..raw.iter().position(|&c| c == 0).unwrap_or(raw.len())];
    if core::str::from_utf8(raw).is_err() {
        let mut out = alloc::vec::Vec::with_capacity(raw.len());
        for chunk in raw.utf8_chunks() {
            match render_strftime(chunk.valid(), &mut p) {
                Some(s) => out.extend_from_slice(s.as_bytes()),
                None => return Value::Null,
            }
            out.extend_from_slice(chunk.invalid());
        }
        return Value::Text(crate::value::Text::from_bytes(out));
    }
    match render_strftime(&fmt, &mut p) {
        Some(s) => Value::Text(s.into()),
        None => Value::Null,
    }
}

/// `appendYear`: at least 4 digits, `-` prefixed when negative.
fn append_year(out: &mut String, y: i32) {
    if y < 0 {
        out.push_str(&alloc::format!("-{:04}", -y));
    } else {
        out.push_str(&alloc::format!("{y:04}"));
    }
}

/// Render an `strftime` format (port of `strftimeFunc`). Returns `None` (SQL
/// NULL) if the format contains any specifier SQLite does not recognize.
fn render_strftime(fmt: &str, x: &mut DateTime) -> Option<String> {
    x.compute_jd();
    x.compute_ymd_hms();
    let x = *x;
    let mut out = String::new();
    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let cf = chars.next()?;
        match cf {
            'd' => out.push_str(&alloc::format!("{:02}", x.d)),
            'e' => out.push_str(&alloc::format!("{:2}", x.d)),
            'f' => {
                let s = if x.s > 59.999 { 59.999 } else { x.s };
                out.push_str(&alloc::format!("{s:06.3}"));
            }
            'F' => {
                append_year(&mut out, x.y);
                out.push_str(&alloc::format!("-{:02}-{:02}", x.m, x.d));
            }
            'G' | 'g' => {
                let y = x.iso_thursday();
                if cf == 'g' {
                    out.push_str(&alloc::format!("{:02}", y.y.abs() % 100));
                } else {
                    append_year(&mut out, y.y);
                }
            }
            'H' => out.push_str(&alloc::format!("{:02}", x.h)),
            'k' => out.push_str(&alloc::format!("{:2}", x.h)),
            'I' | 'l' => {
                let mut h = x.h;
                if h > 12 {
                    h -= 12;
                }
                if h == 0 {
                    h = 12;
                }
                if cf == 'I' {
                    out.push_str(&alloc::format!("{h:02}"));
                } else {
                    out.push_str(&alloc::format!("{h:2}"));
                }
            }
            'j' => out.push_str(&alloc::format!("{:03}", x.days_after_jan01() + 1)),
            // `%J` renders the Julian day as `%.16g`.
            'J' => out.push_str(&crate::util::fpdecode::format(
                x.ijd as f64 / 86_400_000.0,
                16,
                crate::util::fpdecode::XType::Generic,
                false,
                false,
            )),
            'm' => out.push_str(&alloc::format!("{:02}", x.m)),
            'M' => out.push_str(&alloc::format!("{:02}", x.min)),
            'p' => out.push_str(if x.h >= 12 { "PM" } else { "AM" }),
            'P' => out.push_str(if x.h >= 12 { "pm" } else { "am" }),
            'R' => out.push_str(&alloc::format!("{:02}:{:02}", x.h, x.min)),
            's' => {
                if x.subsec {
                    let v = (x.ijd - UNIX_EPOCH_IJD) as f64 / 1000.0;
                    out.push_str(&alloc::format!("{v:.3}"));
                } else {
                    out.push_str(&alloc::format!("{}", x.ijd / 1000 - UNIX_EPOCH_IJD / 1000));
                }
            }
            'S' => out.push_str(&alloc::format!("{:02}", x.s as i32)),
            'T' => out.push_str(&alloc::format!("{:02}:{:02}:{:02}", x.h, x.min, x.s as i32)),
            'u' | 'w' => {
                let d = x.days_after_sunday();
                out.push_str(&alloc::format!(
                    "{}",
                    if d == 0 && cf == 'u' { 7 } else { d }
                ));
            }
            'U' => out.push_str(&alloc::format!(
                "{:02}",
                (x.days_after_jan01() - x.days_after_sunday() + 7) / 7
            )),
            'V' => {
                let y = x.iso_thursday();
                out.push_str(&alloc::format!("{:02}", y.days_after_jan01() / 7 + 1));
            }
            'W' => out.push_str(&alloc::format!(
                "{:02}",
                (x.days_after_jan01() - x.days_after_monday() + 7) / 7
            )),
            'Y' => append_year(&mut out, x.y),
            '%' => out.push('%'),
            _ => return None,
        }
    }
    Some(out)
}

// ---- printf / format --------------------------------------------------------

/// SQLite's total-output ceiling (`SQLITE_LIMIT_LENGTH`, default 1e9). Growing
/// the result to this many bytes (or allocating a conversion buffer larger than
/// it) is `SQLITE_TOOBIG`.
const PRINTF_LIMIT: i64 = 1_000_000_000;

/// SQLite caps the fractional precision of the floating-point conversions
/// (`%f`/`%e`/`%g`) at 1e8 (`SQLITE_FP_PRECISION_LIMIT`).
const PRINTF_FLOAT_PRECISION_LIMIT: i64 = 100_000_000;

/// `etBUFSIZE` (`SQLITE_PRINT_BUF_SIZE`).
const ET_BUFSIZE: i64 = 70;

/// The result of `printf` overflowed `SQLITE_LIMIT_LENGTH` (`SQLITE_TOOBIG`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrintfTooBig;

/// The output accumulator (`sqlite3_str` / `StrAccum`): once it overflows the
/// length limit it is in a sticky error state and further appends are dropped.
struct StrAccum {
    out: Vec<u8>,
    too_big: bool,
}

impl StrAccum {
    /// Room check for appending `n` more bytes (`sqlite3StrAccumEnlarge`).
    fn reserve(&mut self, n: i64) -> bool {
        if self.too_big {
            return false;
        }
        if self.out.len() as i64 + n + 1 > PRINTF_LIMIT {
            self.too_big = true;
            self.out.clear();
            return false;
        }
        true
    }

    fn append(&mut self, b: &[u8]) {
        if self.reserve(b.len() as i64) {
            self.out.extend_from_slice(b);
        }
    }

    fn append_char(&mut self, n: i64, c: u8) {
        if n > 0 && self.reserve(n) {
            self.out.resize(self.out.len() + n as usize, c);
        }
    }

    /// `printfTempBuf`: a conversion needing a scratch buffer of `n` bytes.
    fn temp_buf(&mut self, n: i64) -> bool {
        if self.too_big {
            return false;
        }
        if n > PRINTF_LIMIT {
            self.too_big = true;
            self.out.clear();
            return false;
        }
        true
    }
}

/// `printf` argument cursor (`PrintfArguments`): missing arguments read as
/// 0 / 0.0 / NULL.
struct PrintfArgs<'a> {
    args: &'a [Value],
    used: usize,
}

/// The arguments of SQL `printf()` (`PrintfArguments`: `getIntArg`,
/// `getDoubleArg`, `getTextArg`), each read once, in order; missing
/// arguments read as 0 / 0.0 / NULL.
pub(crate) trait PrintfArgSource<'a> {
    /// `sqlite3_value_int64` of the next argument.
    fn int(&mut self) -> i64;
    /// `sqlite3_value_double` of the next argument.
    fn double(&mut self) -> f64;
    /// `sqlite3_value_text` of the next argument as a C string: `None` for
    /// NULL, else the bytes up to the first NUL.
    fn text(&mut self) -> Option<Cow<'a, [u8]>>;
}

impl<'a> PrintfArgs<'a> {
    fn next(&mut self) -> Option<&'a Value> {
        let v = self.args.get(self.used);
        if v.is_some() {
            self.used += 1;
        }
        v
    }
}

impl<'a> PrintfArgSource<'a> for PrintfArgs<'a> {
    fn int(&mut self) -> i64 {
        self.next().map_or(0, eval::to_int_value)
    }
    fn double(&mut self) -> f64 {
        self.next().map_or(0.0, eval::to_f64)
    }
    fn text(&mut self) -> Option<Cow<'a, [u8]>> {
        match self.next() {
            None | Some(Value::Null) => None,
            Some(v) => Some(c_bytes(v)),
        }
    }
}

/// A value's text bytes, cut at the first NUL (C string semantics):
/// borrowed from a text or blob value.
fn c_bytes(v: &Value) -> Cow<'_, [u8]> {
    fn cut(b: &[u8]) -> &[u8] {
        match b.iter().position(|&c| c == 0) {
            Some(nul) => &b[..nul],
            None => b,
        }
    }
    match v {
        Value::Text(t) => Cow::Borrowed(cut(t.as_bytes())),
        Value::Blob(b) => Cow::Borrowed(cut(b)),
        other => {
            let mut b = eval::text_bytes(other);
            let n = cut(&b).len();
            b.truncate(n);
            Cow::Owned(b)
        }
    }
}

/// Count the UTF-8 continuation bytes in `b` (used to convert byte widths to
/// character widths under the `!` flag).
fn continuation_bytes(b: &[u8]) -> i64 {
    b.iter().filter(|&&c| (c & 0xc0) == 0x80).count() as i64
}

/// The conversion classes of `printf.c` that SQL's `printf()` can reach.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Conv {
    Decimal { signed: bool },
    Radix,
    Pointer,
    Ordinal,
    Float(crate::util::fpdecode::XType),
    Size,
    Percent,
    Char,
    Str,
    EscapeQ { quoted: bool },
    EscapeW,
    Json { quoted: bool },
}

/// SQLite's `printf`/`format`, a port of `sqlite3_str_vappendf` in its
/// `SQLITE_PRINTF_SQLFUNC` mode (SQLite 3.55). Overflowing the length limit
/// yields the empty string here; [`printf_checked`] reports it instead.
pub fn printf(args: &[Value]) -> Value {
    printf_checked(args).unwrap_or_else(|_| Value::Text(crate::value::Text::from_bytes(Vec::new())))
}

/// [`printf`], returning `Err(PrintfTooBig)` when the result would exceed
/// `SQLITE_LIMIT_LENGTH` (SQLite raises "string or blob too big").
pub fn printf_checked(args: &[Value]) -> Result<Value, PrintfTooBig> {
    let Some(fmt) = args.first() else {
        return Ok(Value::Null);
    };
    if matches!(fmt, Value::Null) {
        return Ok(Value::Null);
    }
    let f = c_bytes(fmt);
    let mut ap = PrintfArgs {
        args: &args[1..],
        used: 0,
    };
    let mut out = Vec::with_capacity(f.len() + 32);
    printf_into(&f, &mut ap, &mut out, &mut Vec::new())?;
    Ok(Value::Text(crate::value::Text::from_bytes(out)))
}

/// The text of SQL `printf()` of the format `f` (a C string, without its
/// NUL) and the arguments `ap`, appended to `out` (`scratch`: a buffer for
/// the conversions): `Err(PrintfTooBig)` (with `out` cleared) when it would
/// exceed `SQLITE_LIMIT_LENGTH`.
pub(crate) fn printf_into<'a>(
    f: &[u8],
    ap: &mut impl PrintfArgSource<'a>,
    out: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
) -> Result<(), PrintfTooBig> {
    let mut acc = StrAccum {
        out: core::mem::take(out),
        too_big: false,
    };
    vappendf(&mut acc, f, ap, scratch);
    if scratch.capacity() > 4096 {
        *scratch = Vec::new();
    }
    *out = acc.out;
    if acc.too_big {
        return Err(PrintfTooBig);
    }
    Ok(())
}

/// The body of `sqlite3_str_vappendf`.
fn vappendf<'a>(
    acc: &mut StrAccum,
    f: &[u8],
    ap: &mut impl PrintfArgSource<'a>,
    scratch: &mut Vec<u8>,
) {
    use crate::util::fpdecode::XType;
    let mut i = 0usize;
    while i < f.len() {
        if f[i] != b'%' {
            let start = i;
            while i < f.len() && f[i] != b'%' {
                i += 1;
            }
            acc.append(&f[start..i]);
            if i >= f.len() {
                break;
            }
        }
        // `f[i]` is '%'.
        i += 1;
        let mut c = at(f, i);
        if c == 0 {
            acc.append(b"%");
            break;
        }
        let mut flag_leftjustify = false;
        let mut flag_prefix = 0u8;
        let mut flag_alternateform = false;
        let mut flag_altform2 = false;
        let mut flag_zeropad = false;
        let mut c_thousand = false;
        let mut width: i64 = 0;
        let mut precision: i64 = -1;
        loop {
            let mut done = false;
            match c {
                b'-' => flag_leftjustify = true,
                b'+' => flag_prefix = b'+',
                b' ' => flag_prefix = b' ',
                b'#' => flag_alternateform = true,
                b'!' => flag_altform2 = true,
                b'0' => flag_zeropad = true,
                b',' => c_thousand = true,
                b'l' => {
                    i += 1;
                    c = at(f, i);
                    if c == b'l' {
                        i += 1;
                        c = at(f, i);
                    }
                    done = true;
                }
                b'1'..=b'9' => {
                    let mut wx = (c - b'0') as u32;
                    loop {
                        i += 1;
                        c = at(f, i);
                        if !c.is_ascii_digit() {
                            break;
                        }
                        wx = wx.wrapping_mul(10).wrapping_add((c - b'0') as u32);
                    }
                    width = (wx & 0x7fff_ffff) as i64;
                    if c != b'.' && c != b'l' {
                        done = true;
                    } else {
                        i -= 1;
                    }
                }
                b'*' => {
                    width = ap.int() as i32 as i64;
                    if width < 0 {
                        flag_leftjustify = true;
                        width = if width >= -2_147_483_647 { -width } else { 0 };
                    }
                    let nc = at(f, i + 1);
                    if nc != b'.' && nc != b'l' {
                        i += 1;
                        c = at(f, i);
                        done = true;
                    }
                }
                b'.' => {
                    i += 1;
                    c = at(f, i);
                    if c == b'*' {
                        precision = ap.int() as i32 as i64;
                        if precision < 0 {
                            precision = if precision >= -2_147_483_647 {
                                -precision
                            } else {
                                -1
                            };
                        }
                        i += 1;
                        c = at(f, i);
                    } else {
                        let mut px = 0u32;
                        while c.is_ascii_digit() {
                            px = px.wrapping_mul(10).wrapping_add((c - b'0') as u32);
                            i += 1;
                            c = at(f, i);
                        }
                        precision = (px & 0x7fff_ffff) as i64;
                    }
                    if c == b'l' {
                        i -= 1;
                    } else {
                        done = true;
                    }
                }
                _ => done = true,
            }
            if done {
                break;
            }
            i += 1;
            c = at(f, i);
            if c == 0 {
                break;
            }
        }
        // `i` now indexes the conversion character `c`.
        i += 1;
        // (base, uppercase digits, `#` prefix, prefix size)
        let (conv, base, upper, alt_prefix): (Conv, u64, bool, &[u8]) = match c {
            b'd' | b'i' => (Conv::Decimal { signed: true }, 10, false, b""),
            b'u' => (Conv::Decimal { signed: false }, 10, false, b""),
            b'x' => (Conv::Radix, 16, false, b"0x"),
            b'X' => (Conv::Radix, 16, true, b"0X"),
            b'o' => (Conv::Radix, 8, false, b"0"),
            b'p' => (Conv::Pointer, 16, true, b"0x"),
            b'r' => (Conv::Ordinal, 10, false, b""),
            b'f' => (Conv::Float(XType::Float), 0, false, b""),
            b'e' => (Conv::Float(XType::Exp), 0, false, b""),
            b'E' => (Conv::Float(XType::Exp), 0, true, b""),
            b'g' => (Conv::Float(XType::Generic), 0, false, b""),
            b'G' => (Conv::Float(XType::Generic), 0, true, b""),
            b'n' => (Conv::Size, 0, false, b""),
            b'%' => (Conv::Percent, 0, false, b""),
            b'c' => (Conv::Char, 0, false, b""),
            b's' | b'z' => (Conv::Str, 0, false, b""),
            b'q' => (Conv::EscapeQ { quoted: false }, 0, false, b""),
            b'Q' => (Conv::EscapeQ { quoted: true }, 0, false, b""),
            b'w' => (Conv::EscapeW, 0, false, b""),
            b'j' => (Conv::Json { quoted: false }, 0, false, b""),
            b'J' => (Conv::Json { quoted: true }, 0, false, b""),
            // `%T`/`%S` are internal-only, and anything else is invalid: SQLite
            // stops formatting here, keeping what was rendered so far.
            _ => return,
        };
        // The rendered field (`bufpt`/`length`), padded to `width` below:
        // built in `scratch` (one buffer for the whole call) or borrowed.
        scratch.clear();
        let text_arg: Option<Cow<'a, [u8]>>;
        let mut chr = [0u8; 4];
        let field: &[u8] = match conv {
            Conv::Decimal { .. } | Conv::Radix | Conv::Pointer | Conv::Ordinal => {
                if !matches!(conv, Conv::Decimal { .. }) {
                    c_thousand = false;
                }
                let signed = matches!(conv, Conv::Decimal { signed: true } | Conv::Ordinal);
                let (mut longvalue, prefix): (u64, u8) = if signed {
                    let v = ap.int();
                    if v < 0 {
                        (v.unsigned_abs(), b'-')
                    } else {
                        (v as u64, flag_prefix)
                    }
                } else {
                    (ap.int() as u64, 0)
                };
                if longvalue == 0 {
                    flag_alternateform = false;
                }
                if flag_zeropad {
                    if flag_alternateform {
                        // Since 3.55 the `0`/`0x` prefix counts toward the width.
                        width -= alt_prefix.len() as i64;
                    }
                    let adj = i64::from(prefix != 0);
                    if precision < width - adj {
                        precision = width - adj;
                    }
                }
                if precision >= ET_BUFSIZE - 10 - ET_BUFSIZE / 3 {
                    let mut n = precision + 10;
                    if c_thousand {
                        n += precision / 3;
                    }
                    if !acc.temp_buf(n) {
                        return;
                    }
                }
                let cset: &[u8; 16] = if upper {
                    b"0123456789ABCDEF"
                } else {
                    b"0123456789abcdef"
                };
                let suffix: &[u8] = if conv == Conv::Ordinal {
                    let mut x = (longvalue % 10) as usize;
                    if x >= 4 || (longvalue / 10) % 10 == 1 {
                        x = 0;
                    }
                    &b"thstndrd"[x * 2..x * 2 + 2]
                } else {
                    b""
                };
                // The digits, last first, at the end of `dbuf`.
                let mut dbuf = [0u8; 24];
                let mut d0 = dbuf.len();
                loop {
                    d0 -= 1;
                    dbuf[d0] = cset[(longvalue % base) as usize];
                    longvalue /= base;
                    if longvalue == 0 {
                        break;
                    }
                }
                let digits = &dbuf[d0..];
                let unpadded = (digits.len() + suffix.len()) as i64;
                let zeros = if precision > unpadded {
                    (precision - unpadded) as usize
                } else {
                    0
                };
                let length = zeros + digits.len() + suffix.len();
                scratch.reserve(length + length / 3 + 3);
                if flag_alternateform {
                    scratch.extend_from_slice(alt_prefix);
                }
                if prefix != 0 {
                    scratch.push(prefix);
                }
                if c_thousand {
                    let byte = |k: usize| {
                        if k < zeros {
                            b'0'
                        } else if k < zeros + digits.len() {
                            digits[k - zeros]
                        } else {
                            suffix[k - zeros - digits.len()]
                        }
                    };
                    for k in 0..length {
                        if k > 0 && (length - k) % 3 == 0 {
                            scratch.push(b',');
                        }
                        scratch.push(byte(k));
                    }
                } else {
                    scratch.resize(scratch.len() + zeros, b'0');
                    scratch.extend_from_slice(digits);
                    scratch.extend_from_slice(suffix);
                }
                &scratch[..]
            }
            Conv::Float(xtype) => {
                let realvalue = ap.double();
                if precision < 0 {
                    precision = 6;
                }
                if precision > PRINTF_FLOAT_PRECISION_LIMIT {
                    precision = PRINTF_FLOAT_PRECISION_LIMIT;
                }
                crate::util::fpdecode::printf_float_into(
                    realvalue,
                    precision as i32,
                    xtype,
                    flag_altform2,
                    flag_alternateform,
                    c_thousand,
                    flag_zeropad,
                    scratch,
                );
                if upper {
                    for b in scratch.iter_mut() {
                        if *b == b'e' {
                            *b = b'E';
                        }
                    }
                }
                if realvalue.is_nan() {
                    // "NaN" / "null": plain text, space-justified only.
                    &scratch[..]
                } else if realvalue.is_infinite() && !flag_zeropad {
                    // "-Inf", or "Inf" with any `+`/space prefix flag.
                    if !scratch.starts_with(b"-") && flag_prefix != 0 {
                        scratch.insert(0, flag_prefix);
                    }
                    &scratch[..]
                } else {
                    let neg = scratch.first() == Some(&b'-');
                    let body = if neg { &scratch[1..] } else { &scratch[..] };
                    let prefix = if neg {
                        // `%#f` suppresses the minus sign of a value that
                        // displays as zero (unless `+` is also given).
                        let shows_zero = body.iter().all(|&b| matches!(b, b'0' | b'.' | b','));
                        if flag_alternateform
                            && flag_prefix == 0
                            && xtype == XType::Float
                            && shows_zero
                        {
                            0
                        } else {
                            b'-'
                        }
                    } else {
                        flag_prefix
                    };
                    // The conversion renders straight into the accumulator,
                    // which must first grow to hold the whole field.
                    let int_digits = body
                        .iter()
                        .take_while(|b| b.is_ascii_digit() || **b == b',')
                        .filter(|b| b.is_ascii_digit())
                        .count() as i64;
                    let is_exp = body.contains(&b'e') || body.contains(&b'E');
                    let e2 = if is_exp { 0 } else { int_digits - 1 };
                    let mut need = e2.max(0) + precision + width + 10;
                    if c_thousand && e2 > 0 {
                        need += (e2 + 2) / 3;
                    }
                    if !acc.reserve(need) {
                        return;
                    }
                    let length = body.len() as i64 + i64::from(prefix != 0);
                    let pad = (width - length).max(0);
                    if pad > 0 && !flag_leftjustify && !flag_zeropad {
                        acc.append_char(pad, b' ');
                    }
                    if prefix != 0 {
                        acc.append(&[prefix]);
                    }
                    if pad > 0 && !flag_leftjustify && flag_zeropad {
                        acc.append_char(pad, b'0');
                    }
                    acc.append(body);
                    if pad > 0 && flag_leftjustify {
                        acc.append_char(pad, b' ');
                    }
                    continue;
                }
            }
            Conv::Size => {
                // `%n` stores nothing from SQL and consumes no argument.
                continue;
            }
            Conv::Percent => b"%",
            Conv::Char => {
                let n = match ap.text() {
                    Some(t) => {
                        let first = at(&t, 0);
                        chr[0] = first;
                        let mut n = 1;
                        if (first & 0xc0) == 0xc0 {
                            while n < 4 && (at(&t, n) & 0xc0) == 0x80 {
                                chr[n] = t[n];
                                n += 1;
                            }
                        }
                        n
                    }
                    None => 1,
                };
                let one = &chr[..n];
                if precision > 1 {
                    width -= precision - 1;
                    if width > 1 && !flag_leftjustify {
                        acc.append_char(width - 1, b' ');
                        width = 0;
                    }
                    let copies = precision - 1;
                    if !acc.reserve(one.len() as i64 * copies) {
                        return;
                    }
                    for _ in 0..copies {
                        acc.out.extend_from_slice(one);
                    }
                }
                // `%c` always measures its width in characters.
                if width > 0 {
                    width += continuation_bytes(one);
                }
                one
            }
            Conv::Str => {
                text_arg = ap.text();
                let s: &[u8] = text_arg.as_deref().unwrap_or_default();
                let length = if precision >= 0 {
                    if flag_altform2 {
                        // `precision` characters (SQLITE_SKIP_UTF8 steps).
                        let mut k = 0usize;
                        let mut p = precision;
                        while p > 0 && k < s.len() {
                            p -= 1;
                            let lead = s[k];
                            k += 1;
                            if lead >= 0xc0 {
                                while k < s.len() && (s[k] & 0xc0) == 0x80 {
                                    k += 1;
                                }
                            }
                        }
                        k
                    } else {
                        (precision as usize).min(s.len())
                    }
                } else {
                    s.len()
                };
                let field = &s[..length];
                if flag_altform2 && width > 0 {
                    width += continuation_bytes(field);
                }
                field
            }
            Conv::EscapeQ { .. } | Conv::EscapeW => {
                let q = if conv == Conv::EscapeW { b'"' } else { b'\'' };
                let is_q = conv == (Conv::EscapeQ { quoted: false });
                let is_cap_q = conv == (Conv::EscapeQ { quoted: true });
                text_arg = ap.text();
                let mut need_quote = 0;
                let escarg: &[u8] = match text_arg.as_deref() {
                    None => {
                        if is_cap_q {
                            b"NULL"
                        } else {
                            b"(NULL)"
                        }
                    }
                    Some(t) => {
                        if is_cap_q {
                            need_quote = 1;
                        }
                        t
                    }
                };
                if conv == Conv::EscapeW {
                    flag_alternateform = false;
                }
                // The precision is the number of input bytes (characters
                // under `!`) to consume.
                let mut k = precision;
                let mut n: i64 = 0;
                let mut ii = 0usize;
                while k != 0 && ii < escarg.len() {
                    let ch = escarg[ii];
                    if ch == q {
                        n += 1;
                    }
                    if flag_altform2 && (ch & 0xc0) == 0xc0 {
                        while (at(escarg, ii + 1) & 0xc0) == 0x80 {
                            ii += 1;
                        }
                    }
                    ii += 1;
                    k -= 1;
                }
                let consumed = ii.min(escarg.len());
                if flag_alternateform {
                    // `%#q`: unistr()-style backslash escapes for control
                    // characters and backslash; `%#Q` only if a control
                    // character is present (then wrapped in `unistr('...')`).
                    let src = &escarg[..consumed];
                    let n_back = src.iter().filter(|&&b| b == b'\\').count() as i64;
                    let n_ctrl = src.iter().filter(|&&b| b <= 0x1f).count() as i64;
                    if n_ctrl != 0 || is_q {
                        n += n_back + 5 * n_ctrl;
                        if is_cap_q {
                            n += 10;
                            need_quote = 2;
                        }
                    } else {
                        flag_alternateform = false;
                    }
                }
                n += consumed as i64 + 3;
                if n > ET_BUFSIZE && !acc.temp_buf(n) {
                    return;
                }
                let b = &mut *scratch;
                b.reserve(n as usize);
                if need_quote == 2 {
                    b.extend_from_slice(b"unistr('");
                } else if need_quote == 1 {
                    b.push(b'\'');
                }
                let src = &escarg[..consumed];
                if flag_alternateform {
                    for &ch in src {
                        if ch == q {
                            b.push(ch);
                            b.push(ch);
                        } else if ch == b'\\' {
                            b.extend_from_slice(b"\\\\");
                        } else if ch <= 0x1f {
                            b.extend_from_slice(b"\\u00");
                            b.push(if ch >= 0x10 { b'1' } else { b'0' });
                            b.push(b"0123456789abcdef"[(ch & 0xf) as usize]);
                        } else {
                            b.push(ch);
                        }
                    }
                } else {
                    // Runs without a quote character are copied whole.
                    let mut rest = src;
                    while let Some(at_q) = rest.iter().position(|&c| c == q) {
                        b.extend_from_slice(&rest[..=at_q]);
                        b.push(q);
                        rest = &rest[at_q + 1..];
                    }
                    b.extend_from_slice(rest);
                }
                if need_quote != 0 {
                    b.push(b'\'');
                    if need_quote == 2 {
                        b.push(b')');
                    }
                }
                if flag_altform2 && width > 0 {
                    width += continuation_bytes(b);
                }
                &scratch[..]
            }
            Conv::Json { quoted } => {
                // `%j`/`%J`: the argument as a JSON string literal (without /
                // with the surrounding quotes; `%J` of NULL is `null`).
                let i_start = acc.out.len();
                let j = &mut *scratch;
                match ap.text() {
                    None => {
                        if quoted {
                            j.extend_from_slice(b"null");
                        }
                    }
                    Some(esc) => {
                        if quoted {
                            j.push(b'"');
                        }
                        let mut px: i64 = precision;
                        if px < 0 {
                            px = 0x7fff_ffff;
                        } else if flag_altform2 {
                            // Convert the precision from code points to bytes.
                            let mut k: i64 = 0;
                            while k < px && at(&esc, k as usize) != 0 {
                                if (esc[k as usize] & 0xc0) == 0x80 {
                                    px += 1;
                                }
                                k += 1;
                            }
                            if k == px {
                                while (at(&esc, px as usize) & 0xc0) == 0x80 {
                                    px += 1;
                                }
                            }
                        }
                        let end = (px.min(esc.len() as i64)) as usize;
                        for &ch in &esc[..end] {
                            if ch <= 0x1f || ch == b'"' || ch == b'\\' {
                                j.push(b'\\');
                                if ch > 0x1f {
                                    j.push(ch);
                                } else if ((1u32 << ch) & 0x3700) != 0 {
                                    j.push(b"btn?fr"[(ch - 8) as usize]);
                                } else {
                                    j.extend_from_slice(b"u00");
                                    j.push(b"0123456789abcdef"[(ch >> 4) as usize]);
                                    j.push(b"0123456789abcdef"[(ch & 0xf) as usize]);
                                }
                            } else {
                                j.push(ch);
                            }
                        }
                        if quoted {
                            j.push(b'"');
                        }
                    }
                }
                acc.append(scratch);
                if width > 0 && !acc.too_big {
                    let n = (acc.out.len() - i_start) as i64;
                    let mut len = n;
                    if flag_altform2 && n > 0 {
                        len -= continuation_bytes(&acc.out[i_start..]);
                    }
                    if width > len {
                        let sp = width - len;
                        acc.append_char(sp, b' ');
                        if !flag_leftjustify && n > 0 && !acc.too_big {
                            acc.out[i_start..].rotate_right(sp as usize);
                        }
                    }
                }
                continue;
            }
        };
        // Pad the field to `width` bytes.
        let pad = width - field.len() as i64;
        if pad > 0 {
            if !flag_leftjustify {
                acc.append_char(pad, b' ');
            }
            acc.append(field);
            if flag_leftjustify {
                acc.append_char(pad, b' ');
            }
        } else {
            acc.append(field);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn t(v: &str) -> Value {
        Value::Text(String::from(v).into())
    }

    #[test]
    fn basic_date() {
        assert_eq!(date(&[t("2000-01-01")]), t("2000-01-01"));
        assert_eq!(
            datetime(&[t("2000-01-01 12:34:56")]),
            t("2000-01-01 12:34:56")
        );
        assert_eq!(time(&[t("2000-01-01 12:34:56")]), t("12:34:56"));
    }

    #[test]
    fn modifiers() {
        assert_eq!(date(&[t("2000-01-01"), t("+1 day")]), t("2000-01-02"));
        assert_eq!(date(&[t("2000-01-31"), t("+1 month")]), t("2000-03-02"));
        assert_eq!(date(&[t("2000-01-01"), t("+1 year")]), t("2001-01-01"));
        assert_eq!(
            date(&[t("2000-01-15"), t("start of month")]),
            t("2000-01-01")
        );
    }

    #[test]
    fn unixepoch_modifier() {
        // 0 unix epoch = 1970-01-01.
        assert_eq!(
            datetime(&[Value::Integer(0), t("unixepoch")]),
            t("1970-01-01 00:00:00")
        );
        assert_eq!(unixepoch(&[t("1970-01-01 00:00:00")]), Value::Integer(0));
    }

    #[test]
    fn timediff_basic() {
        let td = |a: &str, b: &str| timediff(&t(a), &t(b));
        // amount to add to B to reach A
        assert_eq!(
            td("2020-01-02 00:00:00", "2020-01-01 00:00:00"),
            t("+0000-00-01 00:00:00.000")
        );
        assert_eq!(
            td("2024-03-01", "2024-02-01"),
            t("+0000-01-00 00:00:00.000")
        );
        // negative sign when A < B
        assert_eq!(
            td("2020-01-01", "2020-03-01"),
            t("-0000-02-00 00:00:00.000")
        );
        assert_eq!(
            td("2025-06-15", "2020-01-01"),
            t("+0005-05-14 00:00:00.000")
        );
        // sub-second
        assert_eq!(
            td("2020-01-01 12:30:45.5", "2020-01-01 12:00:00"),
            t("+0000-00-00 00:30:45.500")
        );
        // equal inputs
        assert_eq!(
            td("2020-01-01", "2020-01-01"),
            t("+0000-00-00 00:00:00.000")
        );
        // leap-day month boundary (the back-off loop)
        assert_eq!(
            td("2024-03-31", "2024-02-29"),
            t("+0000-01-02 00:00:00.000")
        );
        // forward/backward asymmetry around uneven months
        assert_eq!(
            td("2159-10-07", "2156-03-17"),
            t("+0003-06-20 00:00:00.000")
        );
        assert_eq!(
            td("2156-03-17", "2159-10-07"),
            t("-0003-06-21 00:00:00.000")
        );
        // invalid / NULL operands -> NULL
        assert_eq!(timediff(&t("not a date"), &t("2020-01-01")), Value::Null);
        assert_eq!(timediff(&Value::Null, &t("2020-01-01")), Value::Null);
    }

    #[test]
    fn strftime_codes() {
        assert_eq!(strftime(&[t("%Y/%m/%d"), t("2000-01-02")]), t("2000/01/02"));
        assert_eq!(
            strftime(&[t("%H:%M:%S"), t("2000-01-02 03:04:05")]),
            t("03:04:05")
        );
    }

    #[test]
    fn printf_basic() {
        assert_eq!(
            printf(&[t("%d-%d"), Value::Integer(1), Value::Integer(2)]),
            t("1-2")
        );
        assert_eq!(printf(&[t("%05d"), Value::Integer(42)]), t("00042"));
        assert_eq!(printf(&[t("%.2f"), Value::Real(3.567)]), t("3.57"));
        assert_eq!(printf(&[t("%-5d|"), Value::Integer(7)]), t("7    |"));
        assert_eq!(printf(&[t("%x"), Value::Integer(255)]), t("ff"));
        assert_eq!(printf(&[t("%s and %s"), t("a"), t("b")]), t("a and b"));
    }

    #[cfg(feature = "std")]
    #[test]
    fn now_returns_current_date() {
        // With the std clock, date('now') is a valid YYYY-MM-DD in a sane range.
        let Value::Text(s) = date(&[t("now")]) else {
            panic!("date('now') should not be NULL with std");
        };
        assert_eq!(s.len(), 10, "got {s:?}");
        let year: i32 = s[..4].parse().unwrap();
        assert!(year >= 2024, "implausible year {year}");
        // No-arg form is equivalent.
        assert_eq!(date(&[]), date(&[t("now")]));
    }

    #[test]
    fn null_propagation() {
        assert_eq!(date(&[Value::Null]), Value::Null);
        assert_eq!(date(&[t("not a date")]), Value::Null);
        let _ = vec![1];
    }
}
