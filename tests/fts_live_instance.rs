//! FTS tables keep their live instance (and its in-memory state) where
//! SQLite's do, checked differentially: each script runs through the
//! `sqlite3` CLI (3.55 or later; skipped otherwise) and the `graphitesql`
//! shell on a fresh file database, and stdout, stderr and the exit status
//! must match.
//!
//! * A schema change (or a page-writing PRAGMA) inside a transaction keeps
//!   an FTS5 table's pending, unflushed terms: SQLite keeps the `VTable`
//!   across DDL that leaves the table alone.
//! * `fts5vocab` reads the live FTS5 table (`sqlite3Fts5TableFromCsrid`):
//!   it sees the pending rows of the open transaction, and a change of the
//!   index under its cursor aborts the query.
//! * FTS3's `optimize()` auxiliary function and `INSERT INTO t(t)
//!   VALUES('optimize')` merge the segments byte for byte like SQLite.

#![cfg(feature = "std")]

use std::io::Write;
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

fn run(bin: &str, db: &std::path::Path, sql: &str) -> (String, String, i32) {
    let _ = std::fs::remove_file(db);
    let mut child = Command::new(bin)
        .arg(db)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(sql.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_file(db);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

/// Run `sql` through both shells on a fresh file database and compare.
fn check(tag: &str, sql: &str) {
    if !sqlite3_355() {
        eprintln!("{tag}: sqlite3 3.55+ not available; skipping");
        return;
    }
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    let s = run(
        "sqlite3",
        &dir.join(format!("fts_live_{tag}_{pid}_s.db")),
        sql,
    );
    let g = run(
        env!("CARGO_BIN_EXE_graphitesql"),
        &dir.join(format!("fts_live_{tag}_{pid}_g.db")),
        sql,
    );
    assert_eq!(s.0, g.0, "stdout mismatch for `{tag}`");
    assert_eq!(s.1, g.1, "stderr mismatch for `{tag}`");
    assert_eq!(s.2, g.2, "exit status mismatch for `{tag}`");
}

/// Pending FTS5 (and FTS4) terms survive DDL, ALTER TABLE and page-writing
/// PRAGMAs (`user_version`, `schema_version`) inside a transaction.
#[test]
#[cfg(feature = "fts5")]
fn pending_terms_survive_schema_changes_mid_transaction() {
    check(
        "pending",
        "CREATE VIRTUAL TABLE t1 USING fts5(x);
         CREATE VIRTUAL TABLE t2 USING fts5(y, detail=column);
         CREATE VIRTUAL TABLE f4 USING fts4(x);
         CREATE TABLE other(a, b);
         INSERT INTO t1 VALUES('a b c');
         INSERT INTO f4 VALUES('a b c');
         BEGIN;
         INSERT INTO t1 VALUES('d e f');
         INSERT INTO f4 VALUES('d e f');
         DELETE FROM t1 WHERE rowid=1;
         INSERT INTO t2 VALUES('q r');
         PRAGMA user_version=5;
         INSERT INTO t1 VALUES('g');
         INSERT INTO f4 VALUES('g');
         CREATE TEMP TABLE tt(a);
         ALTER TABLE other RENAME TO other2;
         INSERT INTO t1 VALUES('h');
         INSERT INTO f4 VALUES('h');
         PRAGMA schema_version=77;
         INSERT INTO t1 VALUES('i');
         INSERT INTO t2 VALUES('s');
         ALTER TABLE other2 RENAME COLUMN a TO c;
         ALTER TABLE other2 DROP COLUMN b;
         CREATE INDEX oi ON other2(c);
         INSERT INTO t1 VALUES('j');
         INSERT INTO f4 VALUES('j');
         CREATE VIRTUAL TABLE t3 USING fts5(w);
         INSERT INTO t3 VALUES('m n');
         DROP INDEX oi;
         INSERT INTO t3 VALUES('o');
         SELECT rowid FROM t1('a OR d OR g OR h OR i OR j');
         SELECT rowid FROM f4 WHERE f4 MATCH 'd OR g OR h OR j';
         SELECT * FROM t2('q OR s');
         SELECT rowid FROM t3('m OR o');
         COMMIT;
         SELECT id, quote(block) FROM t1_data;
         SELECT id, quote(block) FROM t2_data;
         SELECT id, quote(block) FROM t3_data;
         SELECT level, idx, quote(root) FROM f4_segdir;
         INSERT INTO t1(t1) VALUES('integrity-check');
         INSERT INTO t2(t2) VALUES('integrity-check');
         INSERT INTO t3(t3) VALUES('integrity-check');
         INSERT INTO f4(f4) VALUES('integrity-check');
         BEGIN;
         INSERT INTO t1 VALUES('k');
         PRAGMA user_version=6;
         INSERT INTO t1 VALUES('l');
         ROLLBACK;
         SELECT rowid FROM t1('k OR l');
         PRAGMA integrity_check;",
    );
}

/// Run `sql` through both shells opened `-readonly` on a copy of a database
/// `setup` built with the `sqlite3` CLI, and compare.
fn check_readonly(tag: &str, setup: &str, sql: &str) {
    if !sqlite3_355() {
        eprintln!("{tag}: sqlite3 3.55+ not available; skipping");
        return;
    }
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    let base = dir.join(format!("fts_live_{tag}_{pid}_base.db"));
    let _ = std::fs::remove_file(&base);
    let st = Command::new("sqlite3")
        .arg(&base)
        .arg(setup)
        .status()
        .unwrap();
    assert!(st.success());
    let mut outs = Vec::new();
    for (k, bin) in [("s", "sqlite3"), ("g", env!("CARGO_BIN_EXE_graphitesql"))] {
        let db = dir.join(format!("fts_live_{tag}_{pid}_{k}.db"));
        std::fs::copy(&base, &db).unwrap();
        let mut child = Command::new(bin)
            .arg("-readonly")
            .arg(&db)
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(sql.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let _ = std::fs::remove_file(&db);
        outs.push((
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            out.status.code().unwrap_or(-1),
        ));
    }
    let _ = std::fs::remove_file(&base);
    assert_eq!(outs[0], outs[1], "mismatch for `{tag}`");
}

/// fts5vocab-10.2 / 10.3, fts5vocab2-1.3 to 3.4: a vocab table reads the
/// live FTS5 table, so it sees the rows (and deletes) of the open
/// transaction, which its xOpen flushes (from a SELECT: on the write path).
#[test]
#[cfg(feature = "fts5")]
fn fts5vocab_sees_the_open_transaction() {
    check(
        "vocab_txn",
        "CREATE VIRTUAL TABLE ft USING fts5(a, b, c);
         CREATE VIRTUAL TABLE t2 USING fts5vocab('ft','row');
         CREATE VIRTUAL TABLE t3 USING fts5vocab('ft','row');
         BEGIN;
         INSERT INTO ft(b) VALUES('x y');
         SELECT t2.term FROM t2;
         SELECT t2.term, t3.term FROM t2, t3;
         COMMIT;
         CREATE VIRTUAL TABLE t1 USING fts5(a, b);
         CREATE VIRTUAL TABLE v1 USING fts5vocab(t1, instance);
         CREATE VIRTUAL TABLE v2 USING fts5vocab(t1, col);
         CREATE VIRTUAL TABLE v3 USING fts5vocab(t1, row);
         INSERT INTO t1 VALUES('one two', 'two three');
         INSERT INTO t1 VALUES('four five', 'five six');
         BEGIN;
         DELETE FROM t1 WHERE rowid=2;
         SELECT * FROM v1;
         INSERT INTO t1 VALUES('seven', 'eight');
         SELECT * FROM v2;
         SELECT * FROM v3;
         ROLLBACK;
         BEGIN;
         INSERT INTO t1 VALUES('nine', 'ten');
         SELECT * FROM v3;
         INSERT INTO t1 VALUES('eleven', 'ten');
         SELECT * FROM v3 WHERE term='ten';
         COMMIT;
         SELECT id, quote(block) FROM t1_data;
         SELECT id, quote(block) FROM ft_data;
         INSERT INTO t1(t1) VALUES('integrity-check');
         ATTACH ':memory:' AS aux;
         CREATE VIRTUAL TABLE aux.af USING fts5(x);
         CREATE VIRTUAL TABLE aux.av USING fts5vocab(af, row);
         CREATE VIRTUAL TABLE temp.tv USING fts5vocab(main, t1, row);
         BEGIN;
         INSERT INTO af VALUES('hello world');
         INSERT INTO t1 VALUES('twelve', 'ten');
         SELECT * FROM av;
         SELECT * FROM tv WHERE term>='t';
         INSERT INTO af VALUES('hello');
         SELECT * FROM av;
         COMMIT;
         SELECT id, quote(block) FROM aux.af_data;
         SELECT id, quote(block) FROM t1_data;
         PRAGMA integrity_check;",
    );
}

/// fts5vocab2-5.1 / 5.2: a write that changes the index under an open
/// vocab cursor (a flush of the pending terms of the live table) aborts
/// the scan.
#[test]
#[cfg(feature = "fts5")]
fn fts5vocab_scan_aborts_on_index_change() {
    check(
        "vocab_abort",
        "CREATE VIRTUAL TABLE t1 USING fts5(a);
         CREATE VIRTUAL TABLE v1 USING fts5vocab(t1, instance);
         WITH s(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM s WHERE i<10000)
         INSERT INTO t1 SELECT
           'State Emergency Service (SES), Rural Fire Service (RFS) and Volunteers'
         FROM s;
         INSERT INTO t1 SELECT term||doc FROM v1;
         DELETE FROM t1 WHERE rowid>100;
         INSERT INTO t1 SELECT randomblob(3000) FROM v1;
         SELECT count(*) FROM t1;
         INSERT INTO t1(t1) VALUES('integrity-check');",
    );
}

/// fts3d-3.segments, fts3d-4.5, fts3d-5.0, fts3prefix-3.3: `SELECT
/// optimize(t) FROM t` merges the segments (from a SELECT: on the write
/// path), byte for byte; inside a transaction it first flushes the pending
/// terms (its `SAVEPOINT fts3`), and inside a statement that writes it
/// fails `SQLITE_BUSY`.
#[test]
fn fts3_optimize_from_a_select() {
    check(
        "optimize",
        "CREATE TABLE log(x);
         CREATE VIRTUAL TABLE t1 USING fts3(c);
         INSERT INTO t1 (docid, c) VALUES (1, 'This is a test');
         INSERT INTO t1 (docid, c) VALUES (2, 'That was a test');
         INSERT INTO t1 (docid, c) VALUES (3, 'This is a test');
         DELETE FROM t1 WHERE docid IN (1,3);
         SELECT OPTIMIZE(t1) FROM t1 LIMIT 1;
         SELECT level, idx, quote(start_block), quote(end_block), quote(root) FROM t1_segdir;
         SELECT OFFSETS(t1) FROM t1 WHERE t1 MATCH 'this OR that OR was OR a OR is OR test';
         DROP TABLE t1;
         CREATE VIRTUAL TABLE t1 USING fts3(c);
         INSERT INTO t1 (rowid, c) VALUES (1, 'This is a test');
         INSERT INTO t1 (rowid, c) VALUES (2, 'That was a test');
         INSERT INTO t1 (rowid, c) VALUES (3, 'This is a test');
         UPDATE t1 SET c = 'This is a test one' WHERE rowid = 1;
         UPDATE t1 SET c = 'That was a test one' WHERE rowid = 2;
         UPDATE t1 SET c = 'This is a test four' WHERE rowid = 3;
         UPDATE t1 SET c = 'This is a test' WHERE rowid = 1;
         SELECT OPTIMIZE(t1) FROM t1 LIMIT 1;
         SELECT level, idx, quote(start_block), quote(end_block), quote(root) FROM t1_segdir;
         SELECT OPTIMIZE(t1) FROM t1 LIMIT 1;
         SELECT total_changes(), changes();
         INSERT INTO log SELECT OPTIMIZE(t1) FROM t1 LIMIT 1;
         SELECT * FROM log;
         CREATE VIRTUAL TABLE t4 USING fts4(c, prefix='1,2');
         INSERT INTO t4 VALUES('a b c');
         INSERT INTO t4 VALUES('d e f');
         SELECT total_changes();
         BEGIN;
         INSERT INTO t4 VALUES('g h');
         SELECT optimize(t4) FROM t4 LIMIT 1;
         SELECT total_changes(), last_insert_rowid();
         INSERT INTO t4 VALUES('i');
         SELECT level, idx, quote(root) FROM t4_segdir;
         ROLLBACK;
         BEGIN;
         INSERT INTO t4 VALUES('g h');
         SAVEPOINT s1;
         INSERT INTO t4 VALUES('j');
         SELECT optimize(t4), rowid FROM t4;
         ROLLBACK TO s1;
         COMMIT;
         SELECT level, idx, quote(root) FROM t4_segdir;
         SELECT rowid FROM t4 WHERE t4 MATCH 'g OR j OR a';
         SELECT optimize(t4) FROM t4 WHERE 0;
         SELECT optimize(t4), optimize(t4) FROM t4 LIMIT 2;
         PRAGMA query_only=1;
         SELECT optimize(t4) FROM t4 LIMIT 1;
         PRAGMA query_only=0;
         CREATE VIRTUAL TABLE temp.tt USING fts3(c);
         INSERT INTO tt VALUES('x'); INSERT INTO tt VALUES('y');
         SELECT optimize(tt) FROM tt LIMIT 1;
         SELECT level, idx FROM temp.tt_segdir;
         INSERT INTO t1(t1) VALUES('integrity-check');
         INSERT INTO t4(t4) VALUES('integrity-check');
         PRAGMA integrity_check;",
    );
    check_readonly(
        "optimize_ro",
        "CREATE VIRTUAL TABLE t1 USING fts3(c);
         INSERT INTO t1 VALUES('a'); INSERT INTO t1 VALUES('b');",
        "SELECT optimize(t1) FROM t1 LIMIT 1;
         SELECT count(*) FROM t1_segdir;",
    );
}
