//! A single-table `SELECT … FROM <one rowid table> [WHERE …]` streams rows from a
//! live b-tree cursor (`Rewind`/`Column`/`Next` decoding one row at a time).
//! Projection, `WHERE`, `ORDER BY`, `LIMIT`/`OFFSET`, `DISTINCT`, aggregates and
//! `GROUP BY` over it must equal the sqlite3 CLI end-to-end (rows and column
//! headers). The schema mixes every storage class (INTEGER/TEXT/REAL/BLOB/NULL),
//! an explicit INTEGER PRIMARY KEY, and non-contiguous rowids (an out-of-order /
//! gapped insert plus a delete) so the cursor's tree-order traversal, empty-leaf
//! settling, and rowid decoding are all exercised.

#![cfg(feature = "std")]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

const SCHEMA: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, amt REAL, tag);\
     INSERT INTO t VALUES(5,'e',5.5,x'414243');\
     INSERT INTO t VALUES(1,'a',1.25,NULL);\
     INSERT INTO t VALUES(3,NULL,3.0,'three');\
     INSERT INTO t VALUES(2,'b',-2.5,x'ff00');\
     INSERT INTO t VALUES(9,'i',NULL,42);\
     INSERT INTO t VALUES(4,'d',4.0,'four');\
     INSERT INTO t VALUES(7,'g',7.75,7.75);\
     DELETE FROM t WHERE id=4;\
     INSERT INTO t VALUES(100,'big',1e100,x'');";

/// Queries over a single rowid base table (`SELECT … FROM t [WHERE …]`, no
/// join / subquery / ORDER-BY-by-scan).
const QUERIES: &[&str] = &[
    // Full projection, column subsets, `*`, and the hidden rowid aliases.
    "SELECT id, name, amt, tag FROM t",
    "SELECT * FROM t",
    "SELECT name FROM t",
    "SELECT rowid, id FROM t",
    "SELECT _rowid_, oid FROM t",
    "SELECT t.* FROM t",
    "SELECT t.name, t.amt FROM t",
    // WHERE filters over each storage class, incl. NULL / blob / real.
    "SELECT id FROM t WHERE id > 3",
    "SELECT id, name FROM t WHERE name IS NULL",
    "SELECT id FROM t WHERE amt IS NOT NULL",
    "SELECT id FROM t WHERE amt < 0",
    "SELECT id FROM t WHERE tag = x'ff00'",
    "SELECT id FROM t WHERE id BETWEEN 2 AND 7",
    "SELECT id FROM t WHERE name IN ('a','g','zzz')",
    "SELECT id FROM t WHERE id % 2 = 1",
    // Computed projections + typeof to pin storage class through the live decode.
    "SELECT id, amt * 2 + 1 AS s FROM t WHERE amt IS NOT NULL",
    "SELECT typeof(tag), typeof(amt), typeof(name) FROM t WHERE id = 9",
    "SELECT id || ':' || coalesce(name,'?') FROM t",
    // LIMIT / OFFSET / DISTINCT.
    "SELECT id FROM t LIMIT 3",
    "SELECT id FROM t LIMIT 2 OFFSET 2",
    "SELECT DISTINCT (id % 3) AS m FROM t",
    "SELECT DISTINCT name IS NULL FROM t",
    // Aggregates (fold the whole scan into one row) and GROUP BY.
    "SELECT count(*) FROM t",
    "SELECT count(*), sum(id), avg(amt), min(id), max(id) FROM t",
    "SELECT count(name), count(amt), count(*) FROM t",
    "SELECT (id % 2) AS parity, count(*) FROM t GROUP BY id % 2",
    "SELECT name IS NULL AS n, count(*) FROM t GROUP BY name IS NULL",
    // A table alias — the qualifier still resolves.
    "SELECT z.id, z.name FROM t AS z WHERE z.id < 5",
    // No matching row (the cursor scans but nothing passes WHERE).
    "SELECT id FROM t WHERE id = 12345",
];

/// Run `setup` then `q` through `bin` (with column headers) and return stdout.
fn cli(bin: &str, setup: &str, q: &str) -> String {
    let out = Command::new(bin)
        .arg("-header")
        .arg(":memory:")
        .arg(format!("{setup} {q}"))
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Assert graphite's CLI output for every query equals sqlite3's.
fn check_all(setup: &str, queries: &[&str]) {
    let g = env!("CARGO_BIN_EXE_graphitesql");
    for q in queries {
        assert_eq!(
            cli("sqlite3", setup, q),
            cli(g, setup, q),
            "sqlite3 vs graphite `{q}`"
        );
    }
}

#[test]
fn live_scan_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    // Compare the graphite CLI binary against sqlite3 end-to-end — float/blob/NULL
    // rendering and column names included, so no hand-rolled value formatting can
    // mask a divergence.
    check_all(SCHEMA, QUERIES);
}

#[test]
fn live_scan_empty_table_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    // An empty table: `Rewind` immediately reports no row (jumps over the loop),
    // and an aggregate over it still emits its single all-NULL / zero row.
    check_all(
        "CREATE TABLE e(a INTEGER PRIMARY KEY, b TEXT);",
        &[
            "SELECT a, b FROM e",
            "SELECT * FROM e WHERE a > 0",
            "SELECT count(*) FROM e",
            "SELECT count(*), sum(a), max(b) FROM e",
            "SELECT DISTINCT b FROM e",
        ],
    );
}

#[test]
fn live_scan_larger_table_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    // A row count that spans multiple b-tree leaf pages, so the cursor's
    // interior-page descent and leaf-to-leaf advance (not just a single leaf) are
    // exercised. Keys are inserted in a scrambled order so the scan yields rowid
    // order, not insert order.
    let mut setup = String::from("CREATE TABLE big(k INTEGER PRIMARY KEY, v TEXT, w REAL);");
    for i in 0..500i64 {
        let k = (i * 137 + 11) % 500;
        setup.push_str(&format!(
            "INSERT INTO big VALUES({k}, 'row-{k}', {}.5);",
            k * 3
        ));
    }
    check_all(
        &setup,
        &[
            "SELECT k, v FROM big",
            "SELECT count(*), sum(k), avg(w) FROM big",
            "SELECT k FROM big WHERE k % 7 = 0",
            "SELECT k FROM big WHERE w > 500 LIMIT 10",
            "SELECT DISTINCT (k % 10) FROM big",
            "SELECT rowid FROM big WHERE k < 5",
        ],
    );
}
