//! SQLite 3.55: on a rowid table, `ALTER TABLE` refuses to add, drop, or rename
//! (from or to) a column named like the implicit rowid — `rowid`, `oid`,
//! `_rowid_`, any case — with `cannot add rowid alias: X` / `cannot drop rowid
//! alias: X` / `cannot rename from rowid alias: X` / `cannot rename to rowid
//! alias: X` (alter.c `isRowidAlias`). WITHOUT ROWID tables are unaffected.
//!
//! Each case runs through graphitesql (library) and the sqlite3 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

const DUMP: &str = "SELECT sql FROM sqlite_master ORDER BY rowid";

fn sqlite3(script: &str) -> String {
    let o = Command::new("sqlite3")
        .arg(":memory:")
        .arg(format!("{script}; {DUMP};"))
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    if let Some(line) = err.lines().next() {
        return line
            .strip_prefix("Parse error in 2nd command line argument: ")
            .or_else(|| line.strip_prefix("Error in 2nd command line argument: "))
            .or_else(|| line.strip_prefix("Error: "))
            .unwrap_or(line)
            .to_string();
    }
    String::from_utf8_lossy(&o.stdout).trim_end().to_string()
}

fn graphite(script: &str) -> String {
    let mut c = Connection::open_memory().unwrap();
    for stmt in script.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        if let Err(e) = c.execute(stmt) {
            let m = e.to_string();
            return m.strip_prefix("error: ").unwrap_or(&m).to_string();
        }
    }
    c.query(DUMP)
        .unwrap()
        .rows
        .iter()
        .map(|r| match &r[0] {
            Value::Text(t) => t.as_str().to_string(),
            _ => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn rowid_alias_columns_cannot_be_altered() {
    let cases = [
        (
            "CREATE TABLE t(a,b); ALTER TABLE t ADD COLUMN rowid INT",
            "cannot add rowid alias: rowid",
        ),
        (
            "CREATE TABLE t(a,b); ALTER TABLE t ADD COLUMN _ROWID_",
            "cannot add rowid alias: _ROWID_",
        ),
        (
            "CREATE TABLE t(a,b); ALTER TABLE t RENAME COLUMN a TO oid",
            "cannot rename to rowid alias: oid",
        ),
        (
            "CREATE TABLE t(a,b); ALTER TABLE t RENAME COLUMN a TO \"ROWID\"",
            "cannot rename to rowid alias: ROWID",
        ),
        (
            "CREATE TABLE t(a,RowId); ALTER TABLE t RENAME COLUMN rowid TO x",
            "cannot rename from rowid alias: rowid",
        ),
        (
            "CREATE TABLE t(a,rowid); ALTER TABLE t DROP COLUMN ROWID",
            "cannot drop rowid alias: ROWID",
        ),
        // PRIMARY KEY is still reported first.
        (
            "CREATE TABLE t(a,b); ALTER TABLE t ADD COLUMN rowid INT PRIMARY KEY",
            "Cannot add a PRIMARY KEY column",
        ),
        // WITHOUT ROWID tables have no implicit rowid to shadow.
        (
            "CREATE TABLE t(a PRIMARY KEY,b) WITHOUT ROWID; ALTER TABLE t ADD COLUMN rowid; \
             ALTER TABLE t RENAME COLUMN b TO oid; ALTER TABLE t RENAME COLUMN oid TO _rowid_",
            "CREATE TABLE t(a PRIMARY KEY,_rowid_, rowid) WITHOUT ROWID",
        ),
    ];
    for (script, want) in cases {
        let got = graphite(script);
        assert_eq!(got, want, "for {script}");
        if sqlite3_available() {
            assert_eq!(sqlite3(script), got, "oracle mismatch for {script}");
        }
    }
}
