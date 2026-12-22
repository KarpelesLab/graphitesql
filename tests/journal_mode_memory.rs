//! `PRAGMA journal_mode = OFF` on an in-memory database: SQLite's pager
//! allows `MEMORY` and `OFF` there, so the pragma answers `off` — unless the
//! connection is in defensive mode, where `OFF` is refused and the pragma
//! reports the current mode (`memory`). The sqlite3 shell runs defensive by
//! default (`.dbconfig defensive off` lifts it).
//!
//! The shell half is differential against `sqlite3`; the API literals were
//! checked against SQLite 3.55.0 through the C API (`sqlite3_open(":memory:")`,
//! `sqlite3_exec("PRAGMA journal_mode=OFF")` → `off`; with
//! `SQLITE_DBCONFIG_DEFENSIVE` → `memory`).

#![cfg(feature = "std")]

use graphitesql::{Connection, Params, Value};
use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn shell(bin: &str, script: &str) -> String {
    let mut child = Command::new(bin)
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run shell");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

#[test]
fn shell_matches_sqlite() {
    let script = ".dbconfig defensive\n\
        PRAGMA journal_mode=OFF;\n\
        .dbconfig defensive off\n\
        .dbconfig defensive\n\
        PRAGMA journal_mode=OFF;\n\
        PRAGMA journal_mode;\n\
        PRAGMA journal_mode=wal;\n\
        PRAGMA journal_mode=delete;\n\
        PRAGMA journal_mode=memory;\n\
        PRAGMA main.journal_mode=off;\n\
        .dbconfig defensive on\n\
        PRAGMA journal_mode=memory;\n\
        PRAGMA journal_mode=OFF;\n\
        PRAGMA journal_mode;\n";
    let got = shell(env!("CARGO_BIN_EXE_graphitesql"), script);
    assert_eq!(
        got,
        "          defensive on\nmemory\n          defensive off\n          defensive off\n\
         off\noff\noff\noff\nmemory\noff\n          defensive on\nmemory\nmemory\nmemory\n"
    );
    if sqlite3_available() {
        assert_eq!(got, shell("sqlite3", script));
    }
}

fn mode(c: &mut Connection, sql: &str) -> Value {
    c.execute_pragma(sql, &Params::default()).unwrap().rows[0][0].clone()
}

#[test]
fn api_matches_sqlite() {
    let text = |s: &str| Value::Text(s.into());
    let mut c = Connection::open_memory().unwrap();
    assert_eq!(mode(&mut c, "PRAGMA journal_mode=OFF"), text("off"));
    assert_eq!(mode(&mut c, "PRAGMA journal_mode"), text("off"));
    assert_eq!(mode(&mut c, "PRAGMA journal_mode=wal"), text("off"));
    assert_eq!(mode(&mut c, "PRAGMA journal_mode=memory"), text("memory"));
    c.set_defensive(true);
    assert_eq!(mode(&mut c, "PRAGMA journal_mode=OFF"), text("memory"));
    assert_eq!(mode(&mut c, "PRAGMA journal_mode"), text("memory"));
}
