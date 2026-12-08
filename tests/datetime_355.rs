//! SQLite 3.55 date/time semantics, compared byte-for-byte against the sqlite3
//! CLI (run with `TZ=UTC`, the only timezone graphitesql models):
//!
//! - `HH:MM` of `24:00[:00]` is midnight at the start of the next day
//!   (`datetime('2000-01-01 24:00')` -> `2000-01-02 00:00:00`,
//!   `time('24:00')` -> `00:00:00`); `24:MM`/`24:00:SS` with any nonzero
//!   minute/second is invalid (NULL), and a `'24:00'` time-shift modifier adds
//!   a whole day.
//! - New modifiers: `weekday -N` (move back to the previous weekday N) and
//!   `end of day|month|year` (the last millisecond of the period).
//! - The rest of `date.c`'s 3.55 behavior: the new `computeJD`/`computeYMD`
//!   arithmetic (negative years), `julianday` only valid on a raw in-range
//!   number, `utc`/`localtime` short-circuiting on already-UTC values, timezone
//!   trailing whitespace, `sqlite3AtoF` number parsing (`Inf`, `1.`, `.5`),
//!   `'subsec'` as a time value, non-text modifiers coerced to text, the
//!   `+-YYYY-MM-DD HH:MM` tail keeping its `floor` count, and `strftime`'s
//!   ISO-week/negative-year conversions.

#![cfg(feature = "std")]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn out(bin: &str, sql: &str) -> String {
    let o = Command::new(bin)
        .env("TZ", "UTC")
        .arg(":memory:")
        .arg(sql)
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).into_owned()
}

const CASES: &[&str] = &[
    "datetime('2000-01-01 24:00:00')",
    "time('24:00:00')",
    "time('24:00:30')",
    "time('24:00')",
    "datetime('24:00')",
    "datetime('24:00:00.000')",
    "datetime('24:00:00.001')",
    "datetime('2024-02-29 24:00')",
    "datetime('2024-12-31 24:00')",
    "datetime('9999-12-31 24:00')",
    "datetime('2024-02-30 24:00')",
    "datetime('2024-06-15 06:30:15','24:00')",
    "datetime('2024-06-15 06:30:15','-24:00')",
    "datetime('2024-06-15 06:30:15','24:30')",
    "datetime('2024-06-15 06:30:15','+24:00:00')",
    "datetime('2024-06-15 06:30:15','12:00 ')",
    "datetime('2024-06-15 06:30:15','12:00Z')",
    "datetime('2024-06-15 06:30:15','+0001-01-01 24:00')",
    "datetime('2024-06-15 06:30:15','+0001-01-01 12:30:15')",
    "datetime('2024-06-15 06:30:15','-0001-01-01 12:30')",
    "datetime('2024-01-31','+0000-01-00 01:00','floor')",
    "datetime('2024-01-31','+0000-01-00','floor')",
    "datetime('2024-01-31','+1 month','floor')",
    "datetime('2024-01-31','+1 month','12:00','floor')",
    "date('2024-06-15','weekday 1')",
    "date('2024-06-15','weekday -1')",
    "date('2024-06-15','weekday -6')",
    "date('2024-06-15','weekday 6')",
    "date('2024-06-15','weekday -0')",
    "date('2024-06-16','weekday -0')",
    "date('2024-06-15','weekday 7')",
    "date('2024-06-15','weekday -7')",
    "date('2024-06-15','weekday 1.5')",
    "date('2024-06-15','weekday  2')",
    "date('2024-06-15','weekday 2 ')",
    "date('2024-06-15','weekday +2')",
    "date('2024-06-15','weekday 1e0')",
    "date('2024-06-15','weekday 3e-0')",
    "date('2024-06-15','Weekday 3')",
    "datetime('2024-02-10 12:34:56','end of month')",
    "datetime('2024-02-10 12:34:56','end of year')",
    "datetime('2024-02-10 12:34:56','end of day')",
    "datetime('2024-02-10 12:34:56','end of week')",
    "datetime('2024-02-10 12:34:56','End Of Month')",
    "datetime('2024-02-10 12:34:56','end of month','subsec')",
    "datetime('9999-12-10','end of month')",
    "datetime('9999-12-10','end of year','subsec')",
    "datetime('2024-02-30','end of day')",
    "datetime('12:00','end of day')",
    "datetime(1e10,'end of day')",
    "datetime('2024-02-10 12:34:56','start of week')",
    "datetime('2024-01-01','julianday')",
    "datetime(2460000.5,'julianday')",
    "datetime(1700000000,'julianday')",
    "datetime(1700000000,'auto')",
    "datetime(2460000.5,'auto')",
    "datetime(-1700000000,'auto')",
    "datetime(1e12,'auto')",
    "datetime('2024-02-30','utc')",
    "datetime('2024-02-30Z','utc')",
    "datetime('2024-02-30+00:00','utc')",
    "datetime('2024-02-30','localtime')",
    "datetime(1e10,'utc')",
    "datetime(1e10,'localtime')",
    "datetime('2024-01-01 12:00:00Z ')",
    "datetime('2024-01-01 12:00:00 +01:00 ')",
    "datetime('2024-01-01t12:00')",
    "datetime('2024-01-01T12:00')",
    "datetime('2024-01-01\t12:00')",
    "datetime(' 2024-01-01')",
    "datetime('Inf')",
    "datetime('2460000.5 ')",
    "datetime(' 2460000.5')",
    "datetime('2460000.')",
    "datetime('.5e7')",
    "datetime('1e')",
    "datetime(x'323032342d30312d3031')",
    "datetime('2024-01-01', x'2b3120646179')",
    "datetime('2024-01-01', 5)",
    "datetime('2024-01-01','+1day')",
    "datetime('2024-01-01','+1 days ')",
    "datetime('2024-01-01','+1.5 months')",
    "datetime('2024-01-31','+1.5 months')",
    "datetime('2024-01-01','+2.25 years')",
    "datetime('2024-01-01','-1.3333 days')",
    "datetime('2024-01-01','+0.1 seconds','subsec')",
    "datetime('2024-01-01','+100000 hours')",
    "datetime('2024-01-01','1e3 minutes')",
    "datetime('2024-01-01','.5 days')",
    "datetime('2024-01-01','+.5 days')",
    "datetime('2024-01-01','5 dayss')",
    "datetime('2024-01-01','5 hrs')",
    "datetime('2024-01-01','+00001-01-01')",
    "datetime('2024-01-01','+10000-00-00')",
    "datetime('2024-01-01','-2024-00-00')",
    "datetime('2024-01-01','-2025-00-00')",
    "datetime('2024-01-01','+0001-12-00')",
    "datetime('2024-01-01','+0001-01-31')",
    "datetime('2024-01-01','+0001-01-01x')",
    "datetime('2024-01-01','0001-01-01')",
    "strftime('%G %g %V %U %W %j %u %w','2021-01-03')",
    "strftime('%G %g %V %U %W %j %u %w','2020-12-31')",
    "strftime('%G %g %V %U %W %j','2027-01-01')",
    "strftime('%Y %F %G %g','-0044-03-15')",
    "strftime('%Y %F','0005-03-15')",
    "strftime('%s','1969-12-31 23:59:59.5','subsec')",
    "strftime('%s','1969-12-31 23:59:59.5')",
    "strftime('%f %S %T','2024-01-01 12:00:59.9999')",
    "strftime('%I %l %p %P %k %H','2024-01-01 00:30')",
    "strftime('%I %l %p %P %k %H','2024-01-01 12:30')",
    "strftime('%I %l %p %P %k %H','2024-01-01 13:30')",
    "strftime('%J','2024-01-01 13:30')",
    "strftime('%e %d %m %M %R','2024-01-05 03:04')",
    "strftime('%','2024-01-05')",
    "strftime('%Q','2024-01-05')",
    "strftime('abc')",
    "timediff('2024-02-30','2024-01-01')",
    "timediff('2024-01-01 24:00','2024-01-01')",
    "timediff(2460000.5,'2024-01-01')",
    "timediff(1e10,'2024-01-01')",
    "timediff('-0044-03-15','2024-01-01')",
    "datetime('-0044-03-15 12:00')",
    "date('-4713-11-24')",
    "date('-4713-11-23')",
    "date(0)",
    "date(-1)",
    "datetime('0000-01-01')",
    "datetime('0000-03-01','-1 day')",
    "datetime('-0001-03-01','-1 day')",
    "datetime('-0100-03-01','-1 day')",
    "datetime('-0400-03-01','-1 day')",
    "datetime('2024-01-01 12:00:00.9995','subsec')",
    "time('12:00:00.12345','subsec')",
    "datetime('2024-01-01 12:00:00.123','subsec','localtime')",
    "datetime('2024-01-01 12:00:00.123','localtime','subsec')",
    "datetime('2024-01-01 12:00:00.123','utc','subsec')",
    "datetime('12:00+01:00')",
    "datetime('12:00-14:00')",
    "datetime('12:00+15:00')",
    "datetime('2024-01-01 12:00+00:00','localtime','utc')",
    "datetime('2024-02-30','floor')",
    "datetime('2024-02-30','ceiling')",
    "datetime('2024-02-30','+0 days','floor')",
    "datetime('2024-02-30','start of day','floor')",
    "datetime('2024-02-30','weekday 0','floor')",
    "datetime('2024-02-30','12:00','floor')",
    "datetime('2023-02-29 24:00','floor')",
    "datetime('2024-01-31','+1 month','end of day','floor')",
    "datetime('2024-03-31','-1 month')",
    "datetime('2024-03-31','-1 month','floor')",
    "datetime('2024-01-01','unixepoch')",
    "datetime(0,'unixepoch','unixepoch')",
    "datetime(1e15,'unixepoch')",
    "typeof(datetime('subsecond'))",
    "datetime('2024-01-01','subsec','start of day')",
    "datetime('12:00','start of month')",
    "datetime('24:00','start of day')",
    "datetime('24:00','+1 hour')",
    "time('24:00','subsec')",
    "datetime('2024-06-15 06:30:15','00:00:00.5')",
    "datetime('2024-06-15 06:30:15','-00:00:00.0005')",
    "datetime('2024-06-15 06:30:15','+23:59:59.9999','subsec')",
    "datetime('2024-06-15 06:30:15','1:00')",
    "datetime('2024-06-15 06:30:15','+1:00')",
];

#[test]
fn date_functions_match_sqlite_3_55() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let mut failures = Vec::new();
    for e in CASES {
        let sql = format!("SELECT quote({e});");
        let (want, got) = (out("sqlite3", &sql), out(g, &sql));
        if want != got {
            failures.push(format!("{sql}\n  sqlite3: {want:?}\n  graphite: {got:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
