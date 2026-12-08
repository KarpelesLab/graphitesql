//! Window aggregates over sliding frames, against the sqlite3 CLI:
//!
//! * `min`/`max` over a frame whose start moves use SQLite's ephemeral index
//!   (the latest-added of equal values wins; `xInverse` deletes the oldest),
//!   while an `UNBOUNDED PRECEDING` start or an `EXCLUDE` keeps the first of
//!   equal values — and both compare under the argument's collation;
//! * `group_concat` / `string_agg` put each row's own separator before its
//!   value and model `groupConcatInverse` byte for byte (empty values, NULL
//!   and varying separators included).

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn run(bin: &str, script: &str) -> String {
    let mut child = Command::new(bin)
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

const SETUP: &str = "CREATE TABLE w(id INTEGER PRIMARY KEY, g, v, s, sep);\n\
INSERT INTO w VALUES(1,1,1,'a',','),(2,1,1.0,'B','-'),(3,1,3,'c',NULL),(4,1,'1','D','+'),(5,1,NULL,NULL,'*'),(6,2,2.0,'e','/'),(7,2,2,'F',''),(8,2,-1,'g',':'),(9,2,x'01','h',';'),(10,2,2,'I','|');\n\
CREATE TABLE e(id INTEGER PRIMARY KEY, s, sep);\n\
INSERT INTO e VALUES(1,'',','),(2,'1',NULL),(3,'',''),(4,'x','::'),(5,NULL,'-'),(6,'',','),(7,'y','é'),(8,'','');\n";

const QUERIES: &[&str] = &[
    "SELECT id, min(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING), max(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM w;",
    "SELECT id, min(v) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW), typeof(min(v) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW)) FROM w;",
    "SELECT id, max(v) OVER (PARTITION BY g ORDER BY id ROWS BETWEEN 1 PRECEDING AND 2 FOLLOWING), typeof(max(v) OVER (PARTITION BY g ORDER BY id ROWS BETWEEN 1 PRECEDING AND 2 FOLLOWING)) FROM w;",
    "SELECT id, min(s) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING), min(s COLLATE NOCASE) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING), max(s COLLATE NOCASE) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM w;",
    "SELECT id, max(s) OVER (ORDER BY id), min(s COLLATE NOCASE) OVER (ORDER BY id) FROM w;",
    "SELECT id, group_concat(s) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM w;",
    "SELECT id, group_concat(s, sep) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM w;",
    "SELECT id, group_concat(s, sep) OVER (ORDER BY id) FROM w;",
    "SELECT id, group_concat(s, sep) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM w;",
    "SELECT id, string_agg(s, sep) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND 2 FOLLOWING) FROM w;",
    "SELECT id, group_concat(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM w;",
    "SELECT id, group_concat(s, sep) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM w;",
    "SELECT id, group_concat(s, sep) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW) FROM w;",
    "SELECT id, min(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW), max(v) OVER (ORDER BY g RANGE BETWEEN CURRENT ROW AND CURRENT ROW EXCLUDE TIES) FROM w;",
    "SELECT id, min(v) OVER (ORDER BY g GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW EXCLUDE GROUP), sum(v) OVER (ORDER BY g ROWS BETWEEN 2 PRECEDING AND 2 FOLLOWING EXCLUDE TIES) FROM w;",
    "SELECT id, count(*) OVER (ORDER BY g RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW), group_concat(id) OVER (ORDER BY g GROUPS CURRENT ROW EXCLUDE CURRENT ROW) FROM w;",
    "SELECT id, min(v) FILTER (WHERE id%2=1) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING), group_concat(s, sep) FILTER (WHERE id<>3) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM w;",
    "SELECT id, max(v) OVER (ORDER BY v RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM w WHERE typeof(v) IN ('integer','real');",
    "SELECT id, group_concat(s, '') OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW), group_concat(s, NULL) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM w;",
    "SELECT id, group_concat(DISTINCT s) OVER (ORDER BY id) FROM w;",
    "SELECT id, max(v) OVER win, min(v) OVER win, group_concat(v, '.') OVER win FROM w WINDOW win AS (ORDER BY id DESC ROWS BETWEEN 3 PRECEDING AND 1 PRECEDING);",
    "SELECT id, min(v) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 3 FOLLOWING), max(v) OVER (ORDER BY id ROWS BETWEEN 3 PRECEDING AND 2 PRECEDING) FROM w;",
    "SELECT id, quote(group_concat(s) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)) FROM e;",
    "SELECT id, quote(group_concat(s, sep) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW)) FROM e;",
    "SELECT id, quote(group_concat(s, sep) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND 1 FOLLOWING)) FROM e;",
    "SELECT id, quote(string_agg(s, '') OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING)) FROM e;",
    "SELECT id, quote(group_concat(s, sep) OVER (ORDER BY id RANGE BETWEEN 1 PRECEDING AND CURRENT ROW)) FROM e;",
    "SELECT id, quote(group_concat(s, sep) OVER (ORDER BY id GROUPS BETWEEN 2 PRECEDING AND 1 PRECEDING EXCLUDE CURRENT ROW)) FROM e;",
];

#[test]
fn sliding_window_aggregates_match_sqlite() {
    if !sqlite3_available() {
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    for q in QUERIES {
        let script = format!("{SETUP}{q}\n");
        assert_eq!(run("sqlite3", &script), run(g, &script), "{q}");
    }
}
