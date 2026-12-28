//! The message and result codes of corruption errors, differential against
//! the `sqlite3` 3.55.0 shell: a damaged b-tree page reports SQLite's bare
//! `database disk image is malformed` (the engine's diagnostic of where it
//! found the damage stays in `Error::corrupt_detail` / `Debug`), and
//! virtual-table corruption carries `SQLITE_CORRUPT_VTAB` (267).

#![cfg(feature = "std")]

use graphitesql::Connection;
use std::process::Command;

fn scratch(name: &str) -> String {
    let d = std::env::temp_dir().join(format!("gsql-corrupt-msg-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join(name);
    for suffix in ["", "-journal", "-wal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", p.display()));
    }
    p.to_string_lossy().into_owned()
}

/// A database whose table `t` spans several 512-byte pages, with the cell
/// pointers of page 2 overwritten to point past the end of the page.
fn corrupt_db(path: &str) {
    {
        let mut c = Connection::create(path).unwrap();
        c.execute("PRAGMA page_size=512").unwrap();
        c.execute_batch(
            "CREATE TABLE t(a);
             INSERT INTO t WITH RECURSIVE c(x) AS
               (VALUES(1) UNION ALL SELECT x + 1 FROM c WHERE x < 40)
             SELECT randomblob(100) FROM c;",
        )
        .unwrap();
    }
    let mut b = std::fs::read(path).unwrap();
    b[512 + 8..512 + 16].fill(0xff);
    std::fs::write(path, b).unwrap();
}

#[test]
fn corrupt_page_reports_sqlites_message() {
    let path = scratch("page.db");
    corrupt_db(&path);
    let c = Connection::open(&path).unwrap();
    let e = c.query("SELECT * FROM t").unwrap_err();
    assert_eq!(e.to_string(), "database disk image is malformed");
    assert_eq!(e.message(), "database disk image is malformed");
    assert_eq!((e.code(), e.extended_code()), (11, 11));
    assert!(e.is_corrupt());
    // The diagnostic is kept for debugging.
    let detail = e.corrupt_detail().expect("a diagnostic");
    assert!(format!("{e:?}").contains(detail), "{e:?}");
}

#[test]
fn corrupt_vtab_extended_code() {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(
        "CREATE VIRTUAL TABLE f USING fts4(x);
         INSERT INTO f VALUES('hello world'), ('abc def');
         UPDATE f_segments SET block = x'0000000000';
         UPDATE f_segdir SET root = x'05ffffff';",
    )
    .unwrap();
    let e = c
        .query("SELECT * FROM f WHERE f MATCH 'hello'")
        .unwrap_err();
    assert_eq!(e.to_string(), "database disk image is malformed");
    assert_eq!((e.code(), e.extended_code()), (11, 267));
    assert_eq!(e.corrupt_detail(), None);
}

fn shell(bin: &str, db: &str, sql: &str) -> (String, String) {
    let out = Command::new(bin).arg(db).arg(sql).output().unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The shell prints the same error for a damaged page as `sqlite3`.
#[test]
fn corrupt_page_shell_message() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = scratch("shell-g.db");
    let s = scratch("shell-s.db");
    corrupt_db(&g);
    std::fs::copy(&g, &s).unwrap();
    for sql in [
        "SELECT * FROM t",
        "SELECT count(*) FROM t",
        "SELECT a FROM t ORDER BY a",
    ] {
        let want = shell("sqlite3", &s, sql);
        let got = shell(env!("CARGO_BIN_EXE_graphitesql"), &g, sql);
        assert!(
            want.1.contains("database disk image is malformed"),
            "{want:?}"
        );
        assert_eq!(want, got, "{sql}");
    }
}
