//! Error routing between the VM and the legacy engine: a real SQL error the
//! VM code generator raises is SQLite's answer and is returned, instead of the
//! statement being retried on the legacy engine (which accepted some of these:
//! `nullif('a' COLLATE bogus, 'b')` returned 'a'). Only `Unsupported` (an
//! unported branch) — and errors whose VM wording/offset is not complete yet
//! (name resolution, objects the VM catalogue does not model) — fall back.
//! Every case is checked against the sqlite3 CLI with the VM forced on.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

fn sqlite3(sql: &str) -> Option<Result<String, String>> {
    let out = Command::new("sqlite3")
        .arg(":memory:")
        .arg(sql)
        .output()
        .ok()?;
    let err = String::from_utf8_lossy(&out.stderr);
    if let Some(line) = err.lines().next() {
        let msg = line
            .rsplit_once("command line argument: ")
            .map_or(line, |(_, m)| m);
        return Some(Err(msg.to_string()));
    }
    Some(Ok(String::from_utf8_lossy(&out.stdout)
        .trim_end()
        .to_string()))
}

fn ours(sql: &str) -> Result<String, String> {
    let mut c = Connection::open_memory().unwrap();
    c.set_use_vm(true);
    let stmts: Vec<&str> = sql
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let (last, setup) = stmts.split_last().unwrap();
    for s in setup {
        c.execute(s).map_err(|e| e.to_string())?;
    }
    let r = c.query(last).map_err(|e| {
        let s = e.to_string();
        s.strip_prefix("error: ").unwrap_or(&s).to_string()
    })?;
    Ok(r.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| match v {
                    Value::Null => String::new(),
                    Value::Integer(i) => i.to_string(),
                    Value::Text(t) => t.to_string(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

#[test]
fn vm_errors_surface_like_sqlite() {
    for sql in [
        // The VM's error is SQLite's (the legacy engine returned 'a').
        "SELECT nullif('a' COLLATE bogus, 'b')",
        "SELECT 'a' = 'b' COLLATE bogus",
        // ... and a list item's COLLATE is never consumed.
        "SELECT 'a' IN ('a' COLLATE bogus)",
        // Objects the VM catalogue does not model fall back.
        "SELECT count(*) FROM sqlite_schema",
        "CREATE TABLE t(a); SELECT name FROM sqlite_master",
        // Name-resolution errors keep SQLite's exact wording.
        "CREATE TABLE t(a); SELECT * FROM t, t",
        "CREATE TABLE t(a); SELECT nosuch FROM t",
        "CREATE TABLE t(a); SELECT abs(a, a) FROM t",
        "SELECT * FROM nosuch",
    ] {
        let Some(want) = sqlite3(sql) else {
            eprintln!("sqlite3 CLI not found; skipping");
            return;
        };
        assert_eq!(ours(sql), want, "{sql}");
    }
}
