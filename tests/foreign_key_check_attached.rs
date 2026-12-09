//! `PRAGMA foreign_key_check` beside TEMP and attached databases: each
//! database's foreign keys are checked against the parents of their own
//! database, for the whole database or one table, with and without a schema
//! prefix. The `graphitesql` shell must print exactly what `sqlite3` prints.

#![cfg(feature = "std")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

/// A fresh directory of its own (relative ATTACH targets land there).
fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir()
        .join("graphitesql_fk_check_attached")
        .join(format!("{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run(cmd: &str, dir: &Path, script: &str) -> String {
    let out = Command::new(cmd)
        .arg("x.db")
        .arg(script)
        .current_dir(dir)
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

const SCRIPT: &str = "\
PRAGMA foreign_keys=OFF;
ATTACH 'aux.db' AS aux;
CREATE TABLE aux.p(id INTEGER PRIMARY KEY);
CREATE TABLE aux.c(pid REFERENCES p(id));
INSERT INTO aux.c VALUES(1),(NULL);
CREATE TEMP TABLE tp(a UNIQUE);
CREATE TEMP TABLE tc(x REFERENCES tp(a), y REFERENCES nope(z));
INSERT INTO tc VALUES(5,6);
CREATE TABLE mp(k PRIMARY KEY);
CREATE TABLE mc(k REFERENCES mp);
INSERT INTO mc VALUES(9);
PRAGMA foreign_key_check; SELECT '--';
PRAGMA aux.foreign_key_check; SELECT '--';
PRAGMA temp.foreign_key_check; SELECT '--';
PRAGMA foreign_key_check(c); SELECT '--';
PRAGMA foreign_key_check(tc); SELECT '--';
PRAGMA main.foreign_key_check(mc);
PRAGMA aux.foreign_key_check(mc);
";

#[test]
fn foreign_key_check_beside_temp_and_attached_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let (s, g) = (dir("s"), dir("g"));
    let want = run("sqlite3", &s, SCRIPT);
    let got = run(env!("CARGO_BIN_EXE_graphitesql"), &g, SCRIPT);
    let _ = std::fs::remove_dir_all(&s);
    let _ = std::fs::remove_dir_all(&g);
    assert!(
        want.contains("tc|1|tp|1"),
        "unexpected oracle output: {want}"
    );
    assert_eq!(got, want);
}
