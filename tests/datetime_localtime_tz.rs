//! The `localtime` / `utc` modifiers follow the process time zone, as SQLite's
//! `localtime_r`-based `toLocaltime` does: both CLIs run with the same `TZ`
//! (and, for the TZif v1 case, `TZDIR`), and their output must be identical.
//!
//! Covered: UTC (unset-equivalent `TZ=""`, `UTC`, an unknown zone), fixed
//! offsets (Asia/Tokyo, `JST-9`, `<+0330>-3:30`), DST zones in both
//! hemispheres with the transition instants, the nonexistent and the
//! ambiguous local hours (America/New_York, Australia/Lord_Howe's 30-minute
//! DST, Europe/Dublin's negative DST, POSIX rule strings), SQLite's mapping of
//! years outside 1970..2037 into an equivalent year, and the NULL cases at the
//! ends of the Julian-day range (date-6.35).

#![cfg(feature = "std")]

use std::path::Path;
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn run(bin: &str, envs: &[(&str, &str)], sql: &str) -> String {
    let mut c = Command::new(bin);
    c.env_remove("TZ").env_remove("TZDIR");
    for (k, v) in envs {
        c.env(k, v);
    }
    let o = c.arg(":memory:").arg(sql).output().unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

const CASES: &[&str] = &[
    // date.test 6.x
    "datetime('2000-10-29 12:00:00','localtime')",
    "datetime('2000-10-29 12:30:00','utc')",
    "datetime('2000-10-30 12:00:00','localtime')",
    "datetime('2000-10-28 23:59:59','localtime')",
    "datetime('2022-02-10 23:59:59','localtime')",
    "datetime('2022-02-11 00:15:00','utc')",
    "datetime('2000-10-29 12:00:00Z','utc','localtime','utc','localtime')",
    "datetime('2000-10-29 12:00:00Z','localtime','localtime')",
    "datetime('2000-10-29 12:00:00Z','utc','localtime','utc')",
    "quote(datetime('9999-12-31','+1 month','localtime'))",
    "quote(datetime('9999-12-31','+1 day','utc'))",
    "quote(datetime('9999-12-31 23:45','utc','localtime'))",
    "datetime('9999-12-31','+1 day','-1 day','utc')",
    "datetime('9999-12-31 12:00','localtime')",
    "datetime('9999-12-31 23:59:59','localtime')",
    "quote(datetime('-4713-11-24 12:00','-1 day','localtime'))",
    "datetime('-4713-11-24 12:00','localtime')",
    "datetime('-4713-11-24 12:00','utc')",
    "datetime('-4713-11-25 12:00','utc')",
    // US DST 2024: starts 03-10 07:00 UTC, ends 11-03 06:00 UTC
    "datetime('2024-03-10 06:59:59','localtime')",
    "datetime('2024-03-10 07:00:00','localtime')",
    "datetime('2024-11-03 05:59:59','localtime')",
    "datetime('2024-11-03 06:00:00','localtime')",
    "datetime('2024-03-10 02:30:00','utc')",
    "datetime('2024-11-03 01:30:00','utc')",
    // southern hemisphere (Lord Howe / NZ) and EU transitions
    "datetime('2024-04-07 02:30:00','utc')",
    "datetime('2024-04-06 14:59:59','localtime')",
    "datetime('2024-04-06 15:00:00','localtime')",
    "datetime('2024-10-06 02:15:00','utc')",
    "datetime('2024-10-05 15:29:59','localtime')",
    "datetime('2024-10-05 15:30:00','localtime')",
    "datetime('2024-03-31 01:30:00','utc')",
    "datetime('2024-10-27 01:30:00','utc')",
    "datetime('2024-03-31 00:59:59','localtime')",
    "datetime('2024-10-27 00:59:59','localtime')",
    "datetime('2024-10-27 01:00:00','localtime')",
    // the edges of the directly-converted range
    "datetime('1969-12-31 23:59:59','localtime')",
    "datetime('1970-01-01 00:00:00','localtime')",
    "datetime('1970-01-01 00:00','utc')",
    "datetime('2038-01-18 23:59:59','localtime')",
    "datetime('2038-01-19 00:00:00','localtime')",
    "datetime('2038-07-01 12:00','utc')",
    // far past and future: mapped into 2000..2003
    "datetime('1800-10-29 12:00:00','localtime')",
    "datetime('1800-10-29 12:30:00','utc')",
    "datetime('1900-02-28 23:00','localtime')",
    "datetime('1950-06-01 00:00','localtime')",
    "datetime('3000-10-30 12:00:00','localtime')",
    "datetime('3000-07-30 11:30:00','utc')",
    "datetime('2100-03-01 01:00','utc')",
    "datetime('2399-12-31 23:00','localtime')",
    "datetime('-4000-07-30 11:30:00','localtime')",
    "datetime('-4000-01-30 11:30:00','utc')",
    "datetime('0000-02-29 12:00','localtime')",
    // other entry points and flags
    "datetime(1e10,'utc')",
    "datetime(1e10,'localtime')",
    "datetime(0,'unixepoch','localtime')",
    "strftime('%Y-%m-%d %H:%M:%f %s %j %W','2024-06-15 12:34:56.789','localtime')",
    "datetime(2461358.5789389121,'subsec','localtime','utc')",
    "datetime('2024-06-15 12:34:56.789','subsec','localtime')",
    "unixepoch('2024-07-01','utc')",
    "julianday('2024-07-01 12:00','localtime')",
    "datetime('2024-01-01','localtime','start of day','utc')",
    "datetime('2024-01-31','localtime','+1 month','utc')",
    "time('12:00','localtime')",
    "time('12:00','utc')",
    "date('2024-02-30','localtime')",
    "datetime('2024-06-15 24:00:00','utc')",
];

const ZONES: &[&str] = &[
    "",
    "UTC",
    "Foo/Bar",
    "Asia/Tokyo",
    ":Asia/Tokyo",
    "America/New_York",
    "Australia/Lord_Howe",
    "Europe/Dublin",
    "Pacific/Auckland",
    "America/St_Johns",
    "JST-9",
    "<+0330>-3:30",
    "EST5EDT,M3.2.0,M11.1.0",
    "EST5EDT",
    "CET-1CEST,M3.5.0,M10.5.0/3",
    "<+1030>-10:30<+11>-11,M10.1.0,M4.1.0",
    "IST-1GMT0,M10.5.0,M3.5.0/1",
    "NZST-12NZDT,J60/2,300/3",
    "AAA3BBB,M3.2.0/-1,M11.1.0/26",
];

fn sql() -> String {
    CASES
        .iter()
        .map(|c| format!("SELECT '{}', {c};\n", c.replace('\'', "''")))
        .collect()
}

fn compare(envs: &[(&str, &str)]) {
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let sql = sql();
    let want = run("sqlite3", envs, &sql);
    let got = run(g, envs, &sql);
    if want != got {
        let diff: Vec<String> = want
            .lines()
            .zip(got.lines())
            .filter(|(a, b)| a != b)
            .map(|(a, b)| format!("  sqlite3:  {a}\n  graphite: {b}"))
            .collect();
        panic!("{envs:?} diverges:\n{}", diff.join("\n"));
    }
}

fn zone_available(z: &str) -> bool {
    !z.contains('/')
        || Path::new("/usr/share/zoneinfo")
            .join(z.trim_start_matches(':'))
            .exists()
}

#[test]
fn localtime_follows_tz() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    for z in ZONES {
        if z.contains('/') && !z.starts_with("Foo") && !zone_available(z) {
            eprintln!("zone {z} not installed; skipping it");
            continue;
        }
        compare(&[("TZ", z)]);
    }
    if Path::new("/etc/localtime").exists() {
        compare(&[]);
    }
}

/// A TZif version-1 file (the 32-bit block alone, no footer), found through
/// `TZDIR`, converts like the full v2+ file.
#[test]
fn localtime_tzif_v1_via_tzdir() {
    let src = Path::new("/usr/share/zoneinfo/America/New_York");
    if !sqlite3_available() || !src.exists() {
        eprintln!("sqlite3 CLI or zoneinfo not found; skipping");
        return;
    }
    let b = std::fs::read(src).unwrap();
    let cnt = |i: usize| u32::from_be_bytes(b[20 + 4 * i..24 + 4 * i].try_into().unwrap()) as usize;
    let (isut, isstd, leap, time, typ, chr) = (cnt(0), cnt(1), cnt(2), cnt(3), cnt(4), cnt(5));
    let n = 44 + time * 5 + typ * 6 + chr + leap * 8 + isstd + isut;
    let mut v1 = b[..n].to_vec();
    v1[4] = 0;
    let dir = std::env::temp_dir().join(format!("graphitesql-tzif-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("NY1"), &v1).unwrap();
    std::fs::write(dir.join("NY2"), &b).unwrap();
    let d = dir.to_str().unwrap().to_string();
    compare(&[("TZDIR", &d), ("TZ", "NY1")]);
    compare(&[("TZDIR", &d), ("TZ", "NY2")]);
    // An absolute path ignores TZDIR.
    let abs = dir.join("NY1").to_str().unwrap().to_string();
    compare(&[("TZ", &abs)]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A DST string without rules (`EST5EDT`) that is not itself a zone file
/// borrows `$TZDIR/posixrules`' transitions, remapped to its own offsets
/// (glibc's `__tzfile_default`), and falls back to the US rules when there is
/// no `posixrules`. This is the layout of e.g. Ubuntu 24.04, where the legacy
/// `EST5EDT` file moved to tzdata-legacy but `posixrules` remains.
#[test]
fn localtime_rule_less_dst_uses_posixrules() {
    let src = Path::new("/usr/share/zoneinfo/America/New_York");
    if !sqlite3_available() || !src.exists() {
        eprintln!("sqlite3 CLI or zoneinfo not found; skipping");
        return;
    }
    let base = std::env::temp_dir().join(format!("graphitesql-posixrules-{}", std::process::id()));
    let (with, without) = (base.join("with"), base.join("without"));
    std::fs::create_dir_all(&with).unwrap();
    std::fs::create_dir_all(&without).unwrap();
    std::fs::copy(src, with.join("posixrules")).unwrap();
    for dir in [&with, &without] {
        let d = dir.to_str().unwrap();
        for z in [
            "EST5EDT",
            "EST5EDT,",
            "CST6CDT",
            "AAA3BBB",
            "XXX-3YYY-5",
            "<+1030>-10:30<+11>",
            "JST-9",
        ] {
            compare(&[("TZDIR", d), ("TZ", z)]);
        }
    }
    let _ = std::fs::remove_dir_all(&base);
}
