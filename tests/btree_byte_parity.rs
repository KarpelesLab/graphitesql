//! Byte-for-byte b-tree layout parity with SQLite.
//!
//! Each script is run through the real `sqlite3` CLI and through graphitesql
//! (on the VM, the engine that ports SQLite's code generator), with the same
//! page size and no auto-vacuum. The two files must then be identical page
//! by page: the b-tree port (`balance_nonroot`, `balance_quick`,
//! `balance_deeper`, `insertCell`, `dropCell`, `defragmentPage`,
//! `allocateSpace`, `freeSpace`, `allocateBtreePage`, `freePage2`,
//! `clearDatabasePage`) must make the same decisions, in the same order, and
//! leave the same bytes behind.
//!
//! Excluded from the comparison:
//! * header bytes 24..28 (file change counter) and 92..100 (version-valid-for
//!   and the writing library's version number), which differ by construction;
//! * freelist *leaf* pages, whose content is undefined: SQLite leaves stale
//!   bytes on them (`freePage2` marks them don't-write), which depend on page
//!   cache history rather than on the b-tree algorithm.
//!
//! The graphitesql file must also pass sqlite3's `PRAGMA integrity_check`.

#![cfg(feature = "std")]

use std::process::Command;

use graphitesql::Connection;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn tmp(name: &str) -> String {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite_parity_{}_{}.db",
        std::process::id(),
        name
    ));
    p.to_string_lossy().into_owned()
}

fn remove(db: &str) {
    for s in ["", "-journal", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{db}{s}"));
    }
}

fn be16(b: &[u8], at: usize) -> usize {
    ((b[at] as usize) << 8) | b[at + 1] as usize
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// The freelist leaf pages of the database image `a`.
fn freelist_leaves(a: &[u8], ps: usize) -> std::collections::HashSet<u32> {
    let mut leaves = std::collections::HashSet::new();
    let mut trunk = be32(a, 32);
    let mut guard = 0;
    while trunk != 0 && guard < 100_000 {
        guard += 1;
        let p = &a[(trunk as usize - 1) * ps..trunk as usize * ps];
        let n = be32(p, 4) as usize;
        for i in 0..n {
            leaves.insert(be32(p, 8 + 4 * i));
        }
        trunk = be32(p, 0);
    }
    leaves
}

/// Run `statements` through sqlite3 and graphitesql and compare the files.
fn parity(name: &str, statements: &[&str]) {
    if !sqlite3_available() {
        eprintln!("sqlite3 not found; skipping {name}");
        return;
    }
    let s_db = tmp(&format!("{name}_s"));
    let g_db = tmp(&format!("{name}_g"));
    remove(&s_db);
    remove(&g_db);
    let script = statements.join("\n");

    let out = Command::new("sqlite3")
        .arg(&s_db)
        .arg(&script)
        .output()
        .expect("run sqlite3");
    assert!(
        out.status.success(),
        "{name}: sqlite3 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    {
        // graphitesql fixes the page size when it creates the file, so take
        // it from the script's leading `PRAGMA page_size=N;`.
        let page_size = statements
            .first()
            .and_then(|s| s.strip_prefix("PRAGMA page_size="))
            .and_then(|s| s.trim_end_matches(';').parse().ok())
            .unwrap_or(4096);
        let vfs = graphitesql::vfs::std_file::StdVfs::new();
        let mut c = Connection::create_vfs(&vfs, &g_db, page_size).unwrap();
        c.set_use_vm(true);
        for st in statements {
            c.execute_batch(st)
                .unwrap_or_else(|e| panic!("{name}: graphitesql failed on {st}: {e}"));
        }
    }

    let a = std::fs::read(&s_db).unwrap();
    let b = std::fs::read(&g_db).unwrap();
    let mut ps = be16(&a, 16);
    if ps == 1 {
        ps = 65536;
    }
    assert_eq!(be16(&b, 16), be16(&a, 16), "{name}: page size differs");
    assert_eq!(
        a.len() / ps,
        b.len() / ps,
        "{name}: page counts differ (sqlite3 vs graphitesql)"
    );
    let free = freelist_leaves(&a, ps);
    let mut diffs = Vec::new();
    for pg in 1..=a.len() / ps {
        if free.contains(&(pg as u32)) {
            continue;
        }
        let (pa, pb) = (&a[(pg - 1) * ps..pg * ps], &b[(pg - 1) * ps..pg * ps]);
        let first = (0..ps).find(|&i| {
            pa[i] != pb[i] && !(pg == 1 && ((24..28).contains(&i) || (92..100).contains(&i)))
        });
        if let Some(i) = first {
            diffs.push((pg, i));
        }
    }
    assert!(
        diffs.is_empty(),
        "{name}: {} page(s) differ from sqlite3 (page, first differing byte): {:?}",
        diffs.len(),
        &diffs[..diffs.len().min(10)]
    );

    let out = Command::new("sqlite3")
        .arg(&g_db)
        .arg("PRAGMA integrity_check")
        .output()
        .expect("run sqlite3");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "ok",
        "{name}: integrity_check"
    );
    remove(&s_db);
    remove(&g_db);
}

const S: &str = "WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<8000)";

fn with_s(sql: &str) -> String {
    format!("{S} {sql}")
}

#[test]
fn rowid_sequential_inserts() {
    let ins = with_s("INSERT INTO t SELECT i, printf('row %d %s', i, hex(i*7919)), i*3 FROM s;");
    parity(
        "rowid_seq",
        &[
            "PRAGMA page_size=4096;",
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c INT);",
            &ins,
        ],
    );
}

#[test]
fn rowid_scrambled_inserts() {
    let ins = with_s(
        "INSERT INTO t SELECT (i*7919)%100003, printf('row %d %s', i, hex(i*7919)), i*3 FROM s;",
    );
    parity(
        "rowid_rand",
        &[
            "PRAGMA page_size=4096;",
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c INT);",
            &ins,
        ],
    );
}

#[test]
fn rowid_overflow_and_deletes() {
    let ins1 = with_s("INSERT INTO t SELECT i, zeroblob(100+(i*37)%3000) FROM s WHERE i<3000;");
    let ins2 = with_s("INSERT INTO t SELECT i+5000, zeroblob(50+(i*13)%2000) FROM s WHERE i<1000;");
    parity(
        "rowid_ovfl",
        &[
            "PRAGMA page_size=1024;",
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b BLOB);",
            &ins1,
            "DELETE FROM t WHERE a%3=0;",
            &ins2,
        ],
    );
}

#[test]
fn indexes_maintained_during_inserts() {
    let ins = with_s(
        "INSERT INTO t SELECT i, printf('row %d %s', (i*7919)%100003, hex(i*7919)), (i*31)%1000 FROM s;",
    );
    parity(
        "index_ins",
        &[
            "PRAGMA page_size=4096;",
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c INT);",
            "CREATE INDEX tb ON t(b);",
            "CREATE INDEX tc ON t(c);",
            &ins,
        ],
    );
}

#[test]
fn create_index_on_populated_table() {
    let ins = with_s("INSERT INTO t SELECT i, printf('v%d', (i*7919)%100003), i%500 FROM s;");
    parity(
        "index_build",
        &[
            "PRAGMA page_size=4096;",
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c INT);",
            &ins,
            "CREATE INDEX tb ON t(b);",
            "CREATE INDEX tc ON t(c, b);",
        ],
    );
}

#[test]
fn without_rowid_inserts() {
    let ins = with_s("INSERT INTO w SELECT printf('key%d', (i*7919)%100003), i FROM s;");
    parity(
        "wr_ins",
        &[
            "PRAGMA page_size=4096;",
            "CREATE TABLE w(k TEXT PRIMARY KEY, v INT) WITHOUT ROWID;",
            &ins,
        ],
    );
}

#[test]
fn without_rowid_small_pages_deletes_updates() {
    let ins = with_s(
        "INSERT INTO w SELECT printf('key%d', (i*7919)%100003), zeroblob(i%300) FROM s WHERE i < 5000;",
    );
    parity(
        "wr_churn",
        &[
            "PRAGMA page_size=512;",
            "CREATE TABLE w(k TEXT PRIMARY KEY, v BLOB) WITHOUT ROWID;",
            &ins,
            "DELETE FROM w WHERE length(v)%3=1;",
            "UPDATE w SET v=zeroblob(length(v)+7) WHERE length(v)%5=2;",
        ],
    );
}

#[test]
fn deletes_and_updates_with_index() {
    let ins = with_s("INSERT INTO t SELECT (i*7919)%100003, printf('row %d', i), i%97 FROM s;");
    parity(
        "del_upd",
        &[
            "PRAGMA page_size=4096;",
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c INT);",
            "CREATE INDEX tc ON t(c);",
            &ins,
            "DELETE FROM t WHERE c%3=0;",
            "UPDATE t SET b=b||'xx' WHERE c%5=1;",
            "DELETE FROM t WHERE a%7=2;",
        ],
    );
}

#[test]
fn secure_delete_churn() {
    let ins = with_s("INSERT INTO t SELECT (i*7919)%100003, printf('row %d', i), i%97 FROM s;");
    parity(
        "secure_del",
        &[
            "PRAGMA page_size=4096;",
            "PRAGMA secure_delete=ON;",
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c INT);",
            "CREATE INDEX tc ON t(c);",
            &ins,
            "DELETE FROM t WHERE c%3=0;",
            "UPDATE t SET b=b||'xx' WHERE c%5=1;",
        ],
    );
}

#[test]
fn freelist_reuse_mixed_sizes() {
    let ins1 =
        with_s("INSERT INTO t SELECT i, printf('%.*c', (i*13)%900, 'y'), (i*7)%1000 FROM s;");
    let ins2 = with_s(
        "INSERT INTO t SELECT i+100000, printf('%.*c', (i*17)%700, 'z'), i%50 FROM s WHERE i < 8000;",
    );
    parity(
        "free_reuse",
        &[
            "PRAGMA page_size=4096;",
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c INT);",
            "CREATE INDEX tc ON t(c);",
            &ins1,
            "DELETE FROM t WHERE c < 600;",
            &ins2,
            "UPDATE t SET b = b || 'q' WHERE a % 11 = 0;",
        ],
    );
}

#[test]
fn delete_all_and_refill() {
    let ins1 =
        with_s("INSERT INTO t SELECT i, printf('%.*c', (i*13)%300, 'y'), (i*7)%1000 FROM s;");
    let ins2 =
        with_s("INSERT INTO t SELECT i, printf('%.*c', (i*11)%300, 'w'), (i*3)%1000 FROM s;");
    parity(
        "clear_refill",
        &[
            "PRAGMA page_size=4096;",
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c INT);",
            "CREATE INDEX tc ON t(c,b);",
            &ins1,
            "DELETE FROM t;",
            &ins2,
            "DELETE FROM t WHERE a > 100;",
        ],
    );
}

#[test]
fn unique_index_transaction_and_reindex() {
    let ins = with_s("INSERT INTO t SELECT printf('%08d', (i*7919)%100003), 'v'||i FROM s;");
    parity(
        "reindex",
        &[
            "PRAGMA page_size=4096;",
            "CREATE TABLE t(a TEXT, b TEXT);",
            &ins,
            "CREATE UNIQUE INDEX ta ON t(a);",
            "BEGIN;",
            "DELETE FROM t WHERE rowid%2=0;",
            "INSERT INTO t SELECT a||'x', b FROM t WHERE rowid%3=0;",
            "COMMIT;",
            "REINDEX;",
        ],
    );
}

#[test]
fn create_and_drop_many_tables() {
    let mut v: Vec<String> = vec!["PRAGMA page_size=4096;".into()];
    for i in 0..120 {
        v.push(format!(
            "CREATE TABLE t{i}(a INTEGER PRIMARY KEY, b TEXT, c INT, d REAL, e BLOB, f, g, h);"
        ));
    }
    for i in (0..120).step_by(3) {
        v.push(format!("DROP TABLE t{i};"));
    }
    let refs: Vec<&str> = v.iter().map(String::as_str).collect();
    parity("ddl_churn", &refs);
}

#[test]
fn large_pages_index_and_delete() {
    let ins = with_s("INSERT INTO t SELECT (i*7919)%100003, printf('%.*c', i%200, 'x') FROM s;");
    parity(
        "page64k",
        &[
            "PRAGMA page_size=65536;",
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);",
            &ins,
            "CREATE INDEX tb ON t(b);",
            "DELETE FROM t WHERE a%4=1;",
        ],
    );
}
