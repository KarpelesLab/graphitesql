//! `sqlite_dbpage` writes past the end of the database, and its truncation,
//! differential against the `sqlite3` CLI (3.55 or later; skipped otherwise).
//!
//! A page written past the end grows the *file* but not the b-tree: the
//! in-header page count stays, and the next connection reads the database
//! at that size (`lockBtree`). `INSERT INTO sqlite_dbpage(pgno, data)
//! VALUES(N, NULL)` cuts the file to `N - 1` pages at commit only when that
//! is below the b-tree's size, and leaves the header alone — so cutting
//! below it leaves a database every statement reports corrupt. Each case runs
//! the same SQL through both CLIs (defensive mode off) and compares the
//! output, the database bytes, and what a fresh connection then reports.

#![cfg(feature = "std")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sqlite3_355() -> bool {
    let Ok(out) = Command::new("sqlite3").arg("--version").output() else {
        return false;
    };
    let v = String::from_utf8_lossy(&out.stdout);
    let mut it = v
        .split_whitespace()
        .next()
        .unwrap_or("")
        .split('.')
        .map(|p| p.parse::<u32>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0)) >= (3, 55)
}

/// Run `sql` on `db` with `bin`; stdout and stderr together.
fn run(bin: &str, db: &Path, sql: &str) -> String {
    let out = Command::new(bin)
        .arg("-unsafe-testing")
        .arg(db)
        .arg(sql)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("gsql-dbpage-extend-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The deterministic setup: 11 pages, in rollback or WAL mode.
fn setup(wal: bool) -> String {
    format!(
        "{}CREATE TABLE t(a,b); \
         INSERT INTO t SELECT value, zeroblob(1000) FROM generate_series(1,30); \
         CREATE TABLE u(x);",
        if wal { "PRAGMA journal_mode=wal; " } else { "" }
    )
}

/// What a fresh connection reports afterwards.
const AFTER: &str = "PRAGMA page_count; PRAGMA integrity_check; \
    SELECT count(*), max(pgno) FROM sqlite_dbpage; SELECT count(*) FROM t;";

fn case(name: &str, wal: bool, sql: &str) {
    let d = dir();
    let graphite = env!("CARGO_BIN_EXE_graphitesql");
    let mut res = Vec::new();
    for (tag, bin) in [("s", "sqlite3"), ("g", graphite)] {
        let db = d.join(format!("{name}-{tag}.db"));
        for ext in ["", "-journal", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", db.display()));
        }
        run(bin, &db, &setup(wal));
        let out = run(bin, &db, sql);
        let bytes = std::fs::read(&db).unwrap();
        let after = run(bin, &db, AFTER);
        res.push((out, bytes, after));
    }
    let (s, g) = (&res[0], &res[1]);
    assert_eq!(g.0, s.0, "{name}: output of `{sql}`");
    assert_eq!(g.1.len(), s.1.len(), "{name}: file size");
    assert!(g.1 == s.1, "{name}: database bytes differ");
    assert_eq!(g.2, s.2, "{name}: a fresh connection's view");
}

const CASES: &[(&str, &str)] = &[
    // One page far past the end: the file grows, the b-tree stays at 11.
    (
        "far",
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(50,zeroblob(4096));",
    ),
    (
        "copy",
        "INSERT INTO sqlite_dbpage(pgno,data) \
         VALUES(13,(SELECT data FROM sqlite_dbpage WHERE pgno=2));",
    ),
    (
        "schema",
        "INSERT INTO sqlite_dbpage(schema,pgno,data) VALUES('main',14,zeroblob(4096));",
    ),
    // ... and the next allocation takes page 12, not 51.
    (
        "then-grow",
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(50,zeroblob(4096)); \
         INSERT INTO u VALUES(zeroblob(9000));",
    ),
    (
        "same-txn",
        "BEGIN; INSERT INTO sqlite_dbpage(pgno,data) VALUES(50,zeroblob(4096)); \
         SELECT count(*), max(pgno) FROM sqlite_dbpage; \
         INSERT INTO u VALUES(zeroblob(9000)); COMMIT;",
    ),
    // Truncation at or past the b-tree's size does nothing ...
    (
        "trunc-past",
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(50,zeroblob(4096)); \
         INSERT INTO sqlite_dbpage(pgno,data) VALUES(30,NULL);",
    ),
    (
        "trunc-at",
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(50,zeroblob(4096)); \
         INSERT INTO sqlite_dbpage(pgno,data) VALUES(12,NULL);",
    ),
    // ... below it the file is cut and the header keeps 11: corrupt.
    (
        "trunc-below",
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(5,NULL);",
    ),
    (
        "grow-then-trunc",
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(50,zeroblob(4096)); \
         INSERT INTO sqlite_dbpage(pgno,data) VALUES(5,NULL);",
    ),
    // Truncate then write past the cut in one transaction.
    (
        "trunc-then-write",
        "BEGIN; INSERT INTO sqlite_dbpage(pgno,data) VALUES(9,NULL); \
         INSERT INTO sqlite_dbpage(pgno,data) VALUES(10,(SELECT data FROM sqlite_dbpage WHERE pgno=10)); \
         COMMIT;",
    ),
    // A page-1 image claiming another size: its in-header count stands.
    (
        "page1-image",
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(13,zeroblob(4096)); \
         UPDATE sqlite_dbpage SET data = \
           substr(data,1,28) || x'0000000d' || substr(data,33) WHERE pgno=1;",
    ),
    // Errors (the CLI stops at the first one).
    (
        "err-zero",
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(0,zeroblob(4096));",
    ),
    (
        "err-max",
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(4294967295,zeroblob(4096));",
    ),
    (
        "err-size",
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(20,zeroblob(100));",
    ),
    (
        "err-page1",
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(1,NULL);",
    ),
    (
        "err-schema",
        "INSERT INTO sqlite_dbpage(schema,pgno,data) VALUES('nosuch',20,zeroblob(4096));",
    ),
];

#[test]
fn dbpage_past_eof_rollback() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    for (name, sql) in CASES {
        case(name, false, sql);
    }
}

#[test]
fn dbpage_past_eof_wal() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    // Within reach of the checkpoint: the file grows to the page.
    case(
        "wal-near",
        true,
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(14,zeroblob(4096));",
    );
    case(
        "wal-near-grow",
        true,
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(14,zeroblob(4096)); \
         INSERT INTO u VALUES(zeroblob(9000));",
    );
    // Beyond it (more than the file, the log and 64 KiB): the checkpoint
    // reports corruption and the frame stays in the log.
    case(
        "wal-far",
        true,
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(50,zeroblob(4096));",
    );
    case(
        "wal-trunc",
        true,
        "INSERT INTO sqlite_dbpage(pgno,data) VALUES(14,zeroblob(4096)); \
         INSERT INTO sqlite_dbpage(pgno,data) VALUES(11,NULL);",
    );
}

/// The corrupt state after a cut below the b-tree: every statement fails,
/// except under `writable_schema`.
#[test]
fn dbpage_cut_below_btree_is_corrupt() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let d = dir();
    let graphite = env!("CARGO_BIN_EXE_graphitesql");
    let mut outs = Vec::new();
    for (tag, bin) in [("s", "sqlite3"), ("g", graphite)] {
        let db = d.join(format!("cut-{tag}.db"));
        for ext in ["", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{ext}", db.display()));
        }
        run(bin, &db, &setup(false));
        run(
            bin,
            &db,
            "INSERT INTO sqlite_dbpage(pgno,data) VALUES(4,NULL);",
        );
        let mut out = String::new();
        for sql in [
            "SELECT 1;",
            "PRAGMA page_count;",
            "INSERT INTO u VALUES(1);",
            "PRAGMA writable_schema=1; PRAGMA page_count; SELECT count(*) FROM sqlite_dbpage;",
        ] {
            out.push_str(&run(bin, &db, sql));
        }
        outs.push(out);
    }
    assert_eq!(outs[1], outs[0]);
    assert!(outs[0].contains("malformed"), "{}", outs[0]);
}
