//! The process time zone, for the `localtime` / `utc` date modifiers (`std`
//! only).
//!
//! SQLite converts with the C library's `localtime_r`, which follows `TZ` and
//! `/etc/localtime`. This module reproduces glibc's behaviour without any
//! dependency or `unsafe`, by reading the system zoneinfo itself:
//!
//! * `TZ` unset: the zone in `/etc/localtime`;
//! * `TZ=""`: UTC;
//! * `TZ=:Area/City` or `TZ=Area/City`: the TZif file under `$TZDIR` (default
//!   `/usr/share/zoneinfo`), or that absolute path;
//! * otherwise a POSIX TZ string (`EST5EDT,M3.2.0,M11.1.0`, `<+0330>-3:30`);
//!   anything that is neither a readable zone file nor a valid string is UTC.
//!
//! TZif files of versions 1, 2 and 3 are understood, including the footer TZ
//! string used past the last transition, and glibc's choice of type for times
//! before the first transition (the first non-DST type). Leap-second records
//! (the `right/` zones) are ignored.
//!
//! A POSIX string naming a DST zone but no rules (`EST5EDT`) borrows the
//! transition times of `$TZDIR/posixrules`, remapped to the string's offsets,
//! exactly as glibc's `__tzfile_default` does (quirks included); without a
//! usable `posixrules` file it uses the US rules `M3.2.0,M11.1.0`.
//!
//! The parsed zone is cached per process and re-read whenever `TZ` or `TZDIR`
//! changes.

use alloc::string::String;
use alloc::vec::Vec;
use std::sync::Mutex;

const SECS_PER_DAY: i64 = 86_400;

/// When a POSIX rule's change date falls.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
enum RuleKind {
    /// `n`: zero-based day of the year, counting Feb 29.
    #[default]
    J0,
    /// `Jn`: one-based day of the year, never counting Feb 29.
    J1,
    /// `Mm.n.d`: day `d` of week `n` of month `m`.
    M,
}

/// One of glibc's `tz_rule`s: an offset, and when it starts.
#[derive(Clone, Copy, Default, Debug)]
struct Rule {
    /// Seconds east of UTC.
    offset: i64,
    kind: RuleKind,
    m: u32,
    n: u32,
    d: u32,
    /// Time of day of the change, in seconds (may be negative or > 24h).
    secs: i64,
}

/// A parsed POSIX TZ string: `[0]` is standard time (its rule is the start of
/// DST), `[1]` daylight time (its rule is the end of DST), as in glibc.
#[derive(Clone, Copy, Default, Debug)]
struct Posix {
    rules: [Rule; 2],
}

#[derive(Clone, Debug)]
struct TzFile {
    /// Transition times (Unix seconds), ascending.
    transitions: Vec<i64>,
    /// The local-time type in effect from each transition.
    idx: Vec<u8>,
    /// Local-time types: (UT offset, is DST).
    types: Vec<(i64, bool)>,
    /// Per type: whether its transition times are standard time, and UT.
    std_ut: Vec<(bool, bool)>,
    /// The footer TZ string, for times at or past the last transition.
    footer: Option<Posix>,
}

#[derive(Clone, Debug)]
enum Zone {
    Posix(Posix),
    File(TzFile),
}

/// The cache key: the `TZ` and `TZDIR` values the zone was loaded for.
type Key = (Option<String>, Option<String>);

static CACHE: Mutex<Option<(Key, Zone)>> = Mutex::new(None);

/// The offset of local time from UTC, in seconds east, at Unix time `t`
/// (`localtime_r(t)->tm_gmtoff`).
pub(crate) fn utc_offset(t: i64) -> i64 {
    let env = |k: &str| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned());
    let key = (env("TZ"), env("TZDIR"));
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_none_or(|(k, _)| *k != key) {
        let zone = load(key.0.as_deref(), key.1.as_deref());
        *guard = Some((key, zone));
    }
    match guard.as_ref() {
        Some((_, zone)) => zone_offset(zone, t),
        None => 0,
    }
}

/// glibc's `tzset_internal` zone resolution.
fn load(tz: Option<&str>, tzdir: Option<&str>) -> Zone {
    let tz = match tz {
        None => "/etc/localtime",
        Some("") => "Universal",
        Some(s) => s.strip_prefix(':').unwrap_or(s),
    };
    if let Some(f) = read_tzfile(tz, tzdir) {
        return Zone::File(f);
    }
    if tz == "/etc/localtime" {
        return Zone::Posix(Posix::default());
    }
    let (p, ok, no_rule) = parse_posix(tz.as_bytes());
    if ok
        && no_rule
        && let Some(f) = tzfile_default(p.rules[0].offset, p.rules[1].offset, tzdir)
    {
        return Zone::File(f);
    }
    Zone::Posix(p)
}

/// glibc's `__tzfile_default`: the zone for a TZ string with a DST name but
/// no rules. The `posixrules` file's transitions are kept, each pointing at
/// the user's standard (type 0) or DST (type 1) offset after its original
/// type's flavour, and its wall-clock times are shifted by the difference
/// between the user's offset and the file's. Its footer is kept unchanged.
fn tzfile_default(stdoff: i64, dstoff: i64, tzdir: Option<&str>) -> Option<TzFile> {
    let mut f = read_tzfile("posixrules", tzdir)?;
    if f.types.len() < 2 {
        return None;
    }
    // `__tzfile_read`'s `rule_stdoff`: the offset of the last standard-time
    // transition (or of the only type). `rule_dstoff` is only ever set there
    // when the file has no transitions; otherwise it keeps its static value,
    // 0 in a process that has not loaded a zone before (what the `sqlite3`
    // CLI sees), and glibc subtracts that 0 from DST wall-clock times.
    let (rule_stdoff, rule_dstoff) = if f.transitions.is_empty() {
        (f.types[0].0, f.types[0].0)
    } else {
        let std = f
            .idx
            .iter()
            .rev()
            .map(|&i| f.types[i as usize])
            .find(|ty| !ty.1)
            .map_or(0, |ty| ty.0);
        (std, 0)
    };
    let mut isdst = false;
    for (t, i) in f.transitions.iter_mut().zip(f.idx.iter_mut()) {
        let ty = *i as usize;
        let ((_, dst), (isstd, isut)) = (f.types[ty], f.std_ut[ty]);
        *i = u8::from(dst);
        if isut {
            // Already UT.
        } else if isdst && !isstd {
            *t += dstoff - rule_dstoff;
        } else {
            *t += stdoff - rule_stdoff;
        }
        isdst = dst;
    }
    f.types = alloc::vec![(stdoff, false), (dstoff, true)];
    f.std_ut = alloc::vec![(false, false); 2];
    Some(f)
}

/// `__tzfile_read`: the zone file named `name` (relative to `TZDIR`).
fn read_tzfile(name: &str, tzdir: Option<&str>) -> Option<TzFile> {
    if name.is_empty() {
        return None;
    }
    let path = if name.starts_with('/') {
        String::from(name)
    } else {
        let dir = match tzdir {
            Some(d) if !d.is_empty() => d,
            _ => "/usr/share/zoneinfo",
        };
        alloc::format!("{dir}/{name}")
    };
    let data = std::fs::read(path).ok()?;
    parse_tzif(&data)
}

fn be32(b: &[u8], at: usize) -> Option<i64> {
    let s = b.get(at..at + 4)?;
    Some(i32::from_be_bytes([s[0], s[1], s[2], s[3]]) as i64)
}

fn be64(b: &[u8], at: usize) -> Option<i64> {
    let s = b.get(at..at + 8)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Some(i64::from_be_bytes(a))
}

/// The six counts of a TZif header at `at`: (isut, isstd, leap, time, type,
/// char).
fn tzif_header(b: &[u8], at: usize) -> Option<(u8, [usize; 6])> {
    if b.get(at..at + 4)? != b"TZif" {
        return None;
    }
    let version = *b.get(at + 4)?;
    let mut c = [0usize; 6];
    for (i, n) in c.iter_mut().enumerate() {
        *n = usize::try_from(be32(b, at + 20 + 4 * i)?).ok()?;
    }
    Some((version, c))
}

/// Bytes of a data block with counts `c` and `w`-byte times.
fn block_len(c: &[usize; 6], w: usize) -> usize {
    let [isut, isstd, leap, time, typ, chr] = *c;
    time * w + time + typ * 6 + chr + leap * (w + 4) + isstd + isut
}

/// Parse a TZif (v1, v2, v3 or later) file the way glibc does: with a 64-bit
/// `time_t`, a v2+ file's second (64-bit) block and its footer are used.
fn parse_tzif(b: &[u8]) -> Option<TzFile> {
    let (version, c1) = tzif_header(b, 0)?;
    let (mut at, c, w) = if version >= b'2' {
        let second = 44 + block_len(&c1, 4);
        let (_, c2) = tzif_header(b, second)?;
        (second + 44, c2, 8)
    } else {
        (44, c1, 4)
    };
    let [isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt] = c;
    if isutcnt > typecnt || isstdcnt > typecnt {
        return None;
    }
    if typecnt == 0 {
        return None;
    }
    let end = at.checked_add(block_len(&c, w))?;
    if end > b.len() {
        return None;
    }
    let mut transitions = Vec::with_capacity(timecnt);
    for i in 0..timecnt {
        transitions.push(if w == 8 {
            be64(b, at + 8 * i)?
        } else {
            be32(b, at + 4 * i)?
        });
    }
    at += timecnt * w;
    let idx = b[at..at + timecnt].to_vec();
    if idx.iter().any(|&i| i as usize >= typecnt) {
        return None;
    }
    at += timecnt;
    let mut types = Vec::with_capacity(typecnt);
    for i in 0..typecnt {
        let o = at + 6 * i;
        let abbr = b[o + 5] as usize;
        if b[o + 4] > 1 || abbr > charcnt {
            return None;
        }
        types.push((be32(b, o)?, b[o + 4] != 0));
    }
    // The standard/wall and UT/local indicators, after the abbreviations
    // and leap-second records; missing ones are false.
    let at = at + 6 * typecnt + charcnt + leapcnt * (w + 4);
    let std_ut = (0..typecnt)
        .map(|i| {
            (
                i < isstdcnt && b[at + i] != 0,
                i < isutcnt && b[at + isstdcnt + i] != 0,
            )
        })
        .collect();
    // The footer: `\n<TZ string>\n` after a v2+ block. An empty string means
    // "no rule"; glibc then keeps the last type.
    let footer = if w == 8 {
        let rest = &b[end..];
        rest.strip_prefix(b"\n")
            .and_then(|r| r.iter().position(|&c| c == b'\n').map(|n| &r[..n]))
            .filter(|s| !s.is_empty())
            .map(|s| parse_posix(s).0)
    } else {
        None
    };
    Some(TzFile {
        transitions,
        idx,
        types,
        std_ut,
        footer,
    })
}

/// `__tzfile_compute`'s choice of local-time type for `t`.
fn zone_offset(zone: &Zone, t: i64) -> i64 {
    let f = match zone {
        Zone::Posix(p) => return posix_offset(p, t),
        Zone::File(f) => f,
    };
    let n = f.transitions.len();
    if n == 0 || t < f.transitions[0] {
        // Before any transition: the first non-DST type (or the first type
        // if they all are DST).
        let i = f.types.iter().position(|ty| !ty.1).unwrap_or(0);
        return f.types[i].0;
    }
    if t >= f.transitions[n - 1]
        && let Some(p) = &f.footer
    {
        return posix_offset(p, t);
    }
    // The last transition at or before `t`.
    let i = f.transitions.partition_point(|&x| x <= t);
    f.types[f.idx[i - 1] as usize].0
}

fn is_leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

/// Days since 1970-01-01 of `y`-`m`-`d` (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The UTC (proleptic Gregorian) year containing Unix time `t`.
fn utc_year(t: i64) -> i64 {
    let days = t.div_euclid(SECS_PER_DAY);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    yoe + era * 400 + i64::from(m <= 2)
}

/// Cumulative days before each month (`__mon_yday`), plain and leap.
const MON_YDAY: [[i64; 13]; 2] = [
    [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334, 365],
    [0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335, 366],
];

/// glibc's `compute_change`: the UTC time `rule` takes effect in `year`.
fn compute_change(rule: &Rule, year: i64) -> i64 {
    // January 1st, 00:00:00 UTC (glibc clamps years before 1971 to 1970).
    let mut t = if year > 1970 {
        days_from_civil(year, 1, 1) * SECS_PER_DAY
    } else {
        0
    };
    let leap = usize::from(is_leap(year));
    match rule.kind {
        RuleKind::J1 => {
            t += (rule.d as i64 - 1) * SECS_PER_DAY;
            if rule.d >= 60 && leap == 1 {
                t += SECS_PER_DAY;
            }
        }
        RuleKind::J0 => t += rule.d as i64 * SECS_PER_DAY,
        RuleKind::M => {
            let m = rule.m as usize;
            let myday = &MON_YDAY[leap];
            t += myday[m - 1] * SECS_PER_DAY;
            // Zeller's congruence: the weekday of the month's first day.
            let m1 = (rule.m as i64 + 9) % 12 + 1;
            let yy0 = if rule.m <= 2 { year - 1 } else { year };
            let (yy1, yy2) = (yy0 / 100, yy0 % 100);
            let mut dow = ((26 * m1 - 2) / 10 + 1 + yy2 + yy2 / 4 + yy1 / 4 - 2 * yy1) % 7;
            if dow < 0 {
                dow += 7;
            }
            let mut d = rule.d as i64 - dow;
            if d < 0 {
                d += 7;
            }
            for _ in 1..rule.n {
                if d + 7 >= myday[m] - myday[m - 1] {
                    break;
                }
                d += 7;
            }
            t += d * SECS_PER_DAY;
        }
    }
    t - rule.offset + rule.secs
}

/// glibc's `__tz_compute`: the offset a POSIX zone gives Unix time `t`.
fn posix_offset(p: &Posix, t: i64) -> i64 {
    let year = utc_year(t);
    let c0 = compute_change(&p.rules[0], year);
    let c1 = compute_change(&p.rules[1], year);
    // In the southern hemisphere DST ends in the following year.
    let isdst = if c0 > c1 {
        t < c1 || t >= c0
    } else {
        t >= c0 && t < c1
    };
    p.rules[usize::from(isdst)].offset
}

/// A cursor over a TZ string.
struct Cur<'a> {
    s: &'a [u8],
    i: usize,
}

impl Cur<'_> {
    fn peek(&self) -> u8 {
        self.s.get(self.i).copied().unwrap_or(0)
    }

    /// `%hu`: an unsigned decimal number (wrapping like a C `unsigned short`).
    fn num(&mut self) -> Option<i64> {
        let start = self.i;
        let mut v: u16 = 0;
        while self.peek().is_ascii_digit() {
            v = v.wrapping_mul(10).wrapping_add((self.peek() - b'0') as u16);
            self.i += 1;
        }
        (self.i > start).then_some(v as i64)
    }

    /// `sscanf("%hu%n:%hu%n:%hu%n")`: `hh[:mm[:ss]]`, consuming only the
    /// parts that parsed. Returns how many numbers were read.
    fn hms(&mut self, out: &mut [i64; 3]) -> usize {
        let Some(h) = self.num() else {
            return 0;
        };
        out[0] = h;
        for (k, slot) in out.iter_mut().enumerate().skip(1) {
            let save = self.i;
            if self.peek() != b':' {
                return k;
            }
            self.i += 1;
            match self.num() {
                Some(v) => *slot = v,
                None => {
                    self.i = save;
                    return k;
                }
            }
        }
        3
    }
}

/// glibc's `parse_tzname`: an alphabetic name of 3+ letters, or a `<…>`
/// quoted name of 3+ alphanumerics, `+` or `-`.
fn parse_tzname(c: &mut Cur) -> bool {
    let start = c.i;
    let mut p = start;
    while c.s.get(p).is_some_and(|b| b.is_ascii_alphabetic()) {
        p += 1;
    }
    if p - start < 3 {
        if c.s.get(start) != Some(&b'<') {
            return false;
        }
        p = start + 1;
        while c
            .s
            .get(p)
            .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-')
        {
            p += 1;
        }
        if c.s.get(p) != Some(&b'>') || p - (start + 1) < 3 {
            return false;
        }
        p += 1;
    }
    c.i = p;
    true
}

/// glibc's `parse_offset` for rule `which` (0 = standard, 1 = DST).
fn parse_offset(c: &mut Cur, p: &mut Posix, which: usize) -> bool {
    let b = c.peek();
    if which == 0 && b != b'+' && b != b'-' && !b.is_ascii_digit() {
        return false;
    }
    // POSIX offsets are west of UTC; glibc stores seconds east.
    let sign = if b == b'+' || b == b'-' {
        c.i += 1;
        if b == b'-' { 1 } else { -1 }
    } else {
        -1
    };
    let mut hms = [0i64; 3];
    if c.hms(&mut hms) > 0 {
        let [hh, mm, ss] = hms;
        p.rules[which].offset = sign * (ss.min(59) + mm.min(59) * 60 + hh.min(24) * 3600);
    } else if which == 0 {
        p.rules[0].offset = 0;
        return false;
    } else {
        p.rules[1].offset = p.rules[0].offset + 3600;
    }
    true
}

/// glibc's `parse_rule` for rule `which`.
fn parse_rule(c: &mut Cur, p: &mut Posix, which: usize) -> bool {
    let r = &mut p.rules[which];
    if c.peek() == b',' {
        c.i += 1;
    }
    let b = c.peek();
    if b == b'J' || b.is_ascii_digit() {
        r.kind = if b == b'J' {
            RuleKind::J1
        } else {
            RuleKind::J0
        };
        if r.kind == RuleKind::J1 {
            c.i += 1;
            if !c.peek().is_ascii_digit() {
                return false;
            }
        }
        // `strtoul`
        let mut d: u64 = 0;
        while c.peek().is_ascii_digit() {
            d = d
                .saturating_mul(10)
                .saturating_add((c.peek() - b'0') as u64);
            c.i += 1;
        }
        if d > 365 || (r.kind == RuleKind::J1 && d == 0) {
            return false;
        }
        r.d = d as u32;
    } else if b == b'M' {
        r.kind = RuleKind::M;
        c.i += 1;
        let save = c.i;
        let m = c.num();
        let n = if m.is_some() && c.peek() == b'.' {
            c.i += 1;
            c.num()
        } else {
            None
        };
        let d = if n.is_some() && c.peek() == b'.' {
            c.i += 1;
            c.num()
        } else {
            None
        };
        let (Some(m), Some(n), Some(d)) = (m, n, d) else {
            c.i = save;
            return false;
        };
        (r.m, r.n, r.d) = (m as u32, n as u32, d as u32);
        if !(1..=12).contains(&m) || !(1..=5).contains(&n) || d > 6 {
            return false;
        }
    } else if b == 0 {
        // The US rules, `M3.2.0,M11.1.0`.
        r.kind = RuleKind::M;
        (r.m, r.n, r.d) = if which == 0 { (3, 2, 0) } else { (11, 1, 0) };
    } else {
        return false;
    }
    match c.peek() {
        0 | b',' => r.secs = 2 * 3600,
        b'/' => {
            c.i += 1;
            if c.peek() == 0 {
                return false;
            }
            let neg = c.peek() == b'-';
            if neg {
                c.i += 1;
            }
            let mut hms = [2i64, 0, 0];
            c.hms(&mut hms);
            let [hh, mm, ss] = hms;
            r.secs = (if neg { -1 } else { 1 }) * (hh * 3600 + mm * 60 + ss);
        }
        _ => return false,
    }
    true
}

/// glibc's `__tzset_parse_tz`. Returns the rules, whether the string named
/// a standard time with an offset (otherwise it is unnamed UTC), and whether
/// it named a DST zone without rules (glibc then tries `__tzfile_default`;
/// the rules returned are the US fallback used when that fails).
fn parse_posix(s: &[u8]) -> (Posix, bool, bool) {
    let mut p = Posix::default();
    let mut c = Cur { s, i: 0 };
    if !(parse_tzname(&mut c) && parse_offset(&mut c, &mut p, 0)) {
        return (p, false, false);
    }
    let mut no_rule = false;
    if c.peek() != 0 {
        if parse_tzname(&mut c) {
            parse_offset(&mut c, &mut p, 1);
            let rest = &c.s[c.i.min(c.s.len())..];
            no_rule = rest.is_empty() || rest == b",";
        }
        if parse_rule(&mut c, &mut p, 0) {
            parse_rule(&mut c, &mut p, 1);
        }
    } else {
        p.rules[1].offset = p.rules[0].offset;
    }
    (p, true, no_rule)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn posix(s: &str) -> Posix {
        let (p, ok, _) = parse_posix(s.as_bytes());
        assert!(ok, "{s}");
        p
    }

    fn unix(y: i64, m: i64, d: i64, h: i64, min: i64) -> i64 {
        days_from_civil(y, m, d) * SECS_PER_DAY + h * 3600 + min * 60
    }

    #[test]
    fn us_eastern_rules() {
        let p = posix("EST5EDT,M3.2.0,M11.1.0");
        // 2024-03-10 02:00 EST = 07:00 UTC starts DST.
        assert_eq!(posix_offset(&p, unix(2024, 3, 10, 6, 59)), -5 * 3600);
        assert_eq!(posix_offset(&p, unix(2024, 3, 10, 7, 0)), -4 * 3600);
        // 2024-11-03 02:00 EDT = 06:00 UTC ends it.
        assert_eq!(posix_offset(&p, unix(2024, 11, 3, 5, 59)), -4 * 3600);
        assert_eq!(posix_offset(&p, unix(2024, 11, 3, 6, 0)), -5 * 3600);
        // No rule: the US default.
        let q = posix("EST5EDT");
        assert_eq!(posix_offset(&q, unix(2024, 7, 1, 0, 0)), -4 * 3600);
    }

    #[test]
    fn southern_and_odd_rules() {
        let p = posix("<+1030>-10:30<+11>-11,M10.1.0,M4.1.0");
        assert_eq!(posix_offset(&p, unix(2024, 1, 1, 0, 0)), 11 * 3600);
        assert_eq!(posix_offset(&p, unix(2024, 7, 1, 0, 0)), 10 * 3600 + 1800);
        let p = posix("JST-9");
        assert_eq!(posix_offset(&p, 0), 9 * 3600);
        let p = posix("IST-1GMT0,M10.5.0,M3.5.0/1");
        assert_eq!(posix_offset(&p, unix(2024, 1, 1, 0, 0)), 0);
        assert_eq!(posix_offset(&p, unix(2024, 7, 1, 0, 0)), 3600);
        assert!(!parse_posix(b"Foo/Bar").1 || posix_offset(&parse_posix(b"Foo/Bar").0, 0) == 0);
        assert!(!parse_posix(b"").1);
    }

    #[test]
    fn civil_helpers() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(utc_year(-1), 1969);
        assert_eq!(utc_year(unix(2000, 12, 31, 23, 59)), 2000);
        assert_eq!(utc_year(unix(2001, 1, 1, 0, 0)), 2001);
    }
}
