//! VACUUM's internal statements call the authorizer (`sqlite3RunVacuum`
//! runs them through `execSql`): the shell's `.auth on` lines of `VACUUM`,
//! `VACUUM <schema>` and `VACUUM INTO`, byte for byte against `sqlite3`
//! 3.55 — the random name of the transient database (`vacuum_%016llx`)
//! masked.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_355() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

/// Run `bin DB` on `script` in a fresh directory; stdout + stderr with the
/// transient database names masked.
fn run(bin: &str, tag: &str, script: &str) -> String {
    let dir = std::env::temp_dir().join(format!("gsql-vacauth-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = Command::new(bin)
        .arg("v.db")
        .current_dir(&dir)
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
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let s = format!(
        "{}--stderr--\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut r = String::new();
    let mut rest = s.as_str();
    while let Some(i) = rest.find("vacuum_") {
        r.push_str(&rest[..i + 7]);
        let tail = &rest[i + 7..];
        let hex = tail
            .bytes()
            .take_while(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            .count();
        if hex == 16 {
            r.push('X');
            rest = &tail[16..];
        } else {
            rest = tail;
        }
    }
    r.push_str(rest);
    r
}

fn check(tag: &str, script: &str) {
    if !sqlite3_355() {
        eprintln!("sqlite3 3.55 not on PATH; skipping");
        return;
    }
    let want = run("sqlite3", &format!("{tag}-s"), script);
    let got = run(
        env!("CARGO_BIN_EXE_graphitesql"),
        &format!("{tag}-g"),
        script,
    );
    if want != got {
        let w: Vec<&str> = want.lines().collect();
        let g: Vec<&str> = got.lines().collect();
        let i = w.iter().zip(&g).take_while(|(a, b)| a == b).count();
        panic!(
            "{tag}: output differs at line {}\n sqlite3:    {:?}\n graphitesql: {:?}",
            i + 1,
            w.get(i),
            g.get(i)
        );
    }
}

#[test]
fn vacuum_authorizer_calls() {
    check(
        "basic",
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT UNIQUE, c);
CREATE INDEX tc ON t(c);
CREATE VIEW vv AS SELECT * FROM t;
CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END;
CREATE TABLE s(x);
INSERT INTO t VALUES(1,'a',2);
.auth on
VACUUM;
VACUUM main;
VACUUM INTO 'v2.db';
VACUUM INTO 'v2.db';
.auth off
PRAGMA integrity_check;
",
    );
}

#[test]
fn vacuum_authorizer_calls_schema_kinds() {
    check(
        "kinds",
        "CREATE TABLE a(id INTEGER PRIMARY KEY AUTOINCREMENT, v CHECK(v>0), g AS (v*2));
CREATE TABLE w(k TEXT PRIMARY KEY, n) WITHOUT ROWID;
CREATE INDEX wp ON w(n) WHERE n>3;
CREATE INDEX we ON w(lower(k));
CREATE VIRTUAL TABLE f USING fts5(x);
CREATE VIEW vv AS SELECT * FROM a;
INSERT INTO a(v) VALUES(1),(2);
INSERT INTO w VALUES('x',5);
ANALYZE;
ATTACH 'aux.db' AS aux;
CREATE TABLE aux.z(q UNIQUE);
.auth on
VACUUM;
VACUUM aux;
VACUUM temp;
VACUUM INTO 'v3.db';
BEGIN;
VACUUM;
ROLLBACK;
.auth off
SELECT count(*) FROM a;
PRAGMA integrity_check;
",
    );
}

/// `.auth on --deny` / `--ignore` (shellAuth's globs): a denied internal
/// statement fails the VACUUM; an ignored one does not.
#[test]
fn vacuum_authorizer_denials() {
    for (tag, opt) in [
        ("deny-attach", "--deny 'ATTACH*'"),
        ("deny-begin", "--deny 'TRANSACTION*'"),
        ("deny-create", "--deny 'CREATE_TABLE*'"),
        ("deny-insert", "--deny 'INSERT ''t''*'"),
        ("deny-read", "--deny 'READ ''t'' ''b''*'"),
        (
            "deny-schema",
            "--deny 'INSERT ''sqlite_master'' NULL ''vacuum_*'",
        ),
        ("ignore-read", "--ignore 'READ ''sqlite_master''*'"),
        ("deny-select", "--deny 'SELECT*'"),
        ("deny-read-sql", "--deny 'READ ''sqlite_master'' ''sql''*'"),
        ("deny-function", "--deny 'FUNCTION*'"),
    ] {
        check(
            tag,
            &format!(
                "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT UNIQUE, c);
CREATE VIEW vv AS SELECT * FROM t;
INSERT INTO t VALUES(1,'a',2);
.auth on {opt}
VACUUM;
.auth off
SELECT * FROM t;
"
            ),
        );
    }
}
