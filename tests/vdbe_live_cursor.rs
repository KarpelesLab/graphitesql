//! Live inner cursor: an INNER/LEFT equi-join whose `ON` binds a joined table's
//! INTEGER PRIMARY KEY (`… JOIN t ON o.x = t.<ipk>`) seeks the single matching
//! inner row by rowid. This generalizes to a left-deep chain of ipk seeks
//! (`… JOIN t ON o.x=t.id JOIN u ON …`, star or chained), exercised by the
//! `chain_*` tests below.
//!
//! Every rowid-coercion corner (`= 2.5`, text/blob keys, `NULL`) must be
//! filtered exactly as the cross-product would. Each query's rows and column
//! headers are checked against the sqlite3 CLI.

#![cfg(feature = "std")]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

const SCHEMA: &str = "CREATE TABLE o(x, y TEXT);\
     INSERT INTO o VALUES(1,'a'),(2,'b'),(3,'c'),(NULL,'n'),(2,'b2'),(2.0,'real'),\
       ('2','txt'),('2abc','junk'),(x'32','blob'),(2.5,'half'),(99,'miss'),(-1,'neg'),\
       (2,'two'),(5,'five');\
     CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT);\
     INSERT INTO t VALUES(1,'one'),(2,'two'),(5,'five');";

/// Queries over the live-inner-cursor shape (`o JOIN t ON … = t.id`, with the
/// inner table's INTEGER PRIMARY KEY on one side).
const QUERIES: &[&str] = &[
    "SELECT o.x, t.name FROM o JOIN t ON o.x = t.id ORDER BY o.y",
    "SELECT o.x, t.name FROM o JOIN t ON t.id = o.x ORDER BY o.y", // ipk on the left
    "SELECT o.y, t.name FROM o JOIN t ON o.x = t.id WHERE t.name <> 'one' ORDER BY o.y",
    "SELECT * FROM o JOIN t ON o.x = t.id ORDER BY o.y",
    "SELECT o.x * 100 + t.id AS s FROM o JOIN t ON o.x = t.id ORDER BY s",
    "SELECT DISTINCT t.name FROM o JOIN t ON o.x = t.id ORDER BY t.name",
    "SELECT o.x, t.name FROM o JOIN t ON o.x = t.id ORDER BY o.y LIMIT 2 OFFSET 1",
    "SELECT count(*), sum(t.id) FROM o JOIN t ON o.x = t.id",
    "SELECT t.name, count(*) FROM o JOIN t ON o.x = t.id GROUP BY t.name ORDER BY t.name",
    "SELECT o.y FROM o JOIN t ON (o.x) = (t.id) ORDER BY o.y", // parenthesized ON
    // LEFT joins: each outer row keeps exactly one output row, with the
    // inner side null-padded on a NULL key, a seek miss, or a failed `ON`
    // re-check (`= 2.5` seeks rowid 2 but 2.5 = 2 is false → null-padded).
    "SELECT o.x, t.name FROM o LEFT JOIN t ON o.x = t.id ORDER BY o.y",
    "SELECT o.x, t.name FROM o LEFT JOIN t ON t.id = o.x ORDER BY o.y",
    "SELECT o.y, t.id, t.name FROM o LEFT JOIN t ON o.x = t.id ORDER BY o.y",
    "SELECT o.y FROM o LEFT JOIN t ON o.x = t.id WHERE t.name IS NULL ORDER BY o.y",
    "SELECT count(*), count(t.id) FROM o LEFT JOIN t ON o.x = t.id",
    "SELECT o.x, t.name FROM o LEFT JOIN t ON o.x = t.id ORDER BY o.y LIMIT 3 OFFSET 2",
    // Compound `ON`: the ipk equality is one `AND` conjunct — it drives the
    // rowid seek, and the extra conjunct just filters the seeked row. The ipk-eq may be either conjunct.
    "SELECT o.x, t.name FROM o JOIN t ON o.x = t.id AND t.name = o.y ORDER BY o.y",
    "SELECT o.x, t.name FROM o JOIN t ON t.name = o.y AND o.x = t.id ORDER BY o.y",
    "SELECT o.x, t.name FROM o JOIN t ON o.x = t.id AND t.name <> 'one' ORDER BY o.y",
    "SELECT o.x, t.name FROM o LEFT JOIN t ON o.x = t.id AND t.name = o.y ORDER BY o.y",
    "SELECT count(*) FROM o JOIN t ON o.x = t.id AND o.y = t.name",
];

fn cli_rows(bin: &str, schema: &str, sql: &str) -> String {
    let full = format!("{schema} {sql}");
    let out = Command::new(bin)
        .arg("-header")
        .arg(":memory:")
        .arg(&full)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

// A three-table schema for the left-deep chain of ipk seeks: `o` is
// scanned, `t` and `u` are each fetched by seeking their INTEGER PRIMARY KEY.
const SCHEMA3: &str = "CREATE TABLE o(x, z, y TEXT);\
     INSERT INTO o VALUES(1,5,'a'),(2,1,'b'),(3,5,'c'),(NULL,2,'n'),(2,9,'b2'),\
       (2.5,1,'h'),('2',2,'t'),(99,1,'m');\
     CREATE TABLE t(id INTEGER PRIMARY KEY, tn TEXT);\
     INSERT INTO t VALUES(1,'t1'),(2,'t2'),(5,'t5');\
     CREATE TABLE u(uid INTEGER PRIMARY KEY, un TEXT);\
     INSERT INTO u VALUES(1,'u1'),(2,'u2'),(5,'u5'),(9,'u9');";

/// Three-table queries over the chain-of-seeks shape. A "star"
/// keys both inner seeks off the outer; a "chain" keys the second seek off the
/// first seeked inner.
const CHAIN_QUERIES: &[&str] = &[
    "SELECT o.y, t.tn, u.un FROM o JOIN t ON o.x = t.id JOIN u ON o.z = u.uid ORDER BY o.y",
    "SELECT o.y, t.tn, u.un FROM o JOIN t ON o.x = t.id JOIN u ON t.id = u.uid ORDER BY o.y",
    "SELECT o.y, t.id, u.uid FROM o JOIN t ON o.x = t.id JOIN u ON u.uid = o.z ORDER BY o.y",
    "SELECT o.y, u.un FROM o JOIN t ON o.x = t.id JOIN u ON o.z = u.uid WHERE u.un <> 'u5' ORDER BY o.y",
    "SELECT count(*) FROM o JOIN t ON o.x = t.id JOIN u ON o.z = u.uid",
    "SELECT o.y, t.tn, u.un FROM o JOIN t ON o.x = t.id AND t.tn <> 't9' JOIN u ON o.z = u.uid ORDER BY o.y",
];

#[test]
fn chain_seek_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    for q in CHAIN_QUERIES {
        assert_eq!(
            cli_rows("sqlite3", SCHEMA3, q),
            cli_rows(g, SCHEMA3, q),
            "sqlite3 vs graphite `{q}`"
        );
    }
}

#[test]
fn live_inner_cursor_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    // Compare the graphite CLI binary against sqlite3 end-to-end — float/blob
    // rendering and column names included, so no hand-rolled value formatting
    // can mask a divergence.
    let g = env!("CARGO_BIN_EXE_graphitesql");
    for q in QUERIES {
        assert_eq!(
            cli_rows("sqlite3", SCHEMA, q),
            cli_rows(g, SCHEMA, q),
            "sqlite3 vs graphite `{q}`"
        );
    }
}
