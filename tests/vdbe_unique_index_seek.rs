//! An INNER/LEFT equi-join whose `ON` binds a joined table's single-column
//! **UNIQUE** index (`… JOIN t ON o.x = t.c`, `c` UNIQUE — an inline
//! `UNIQUE`/`PRIMARY KEY` autoindex or a `CREATE UNIQUE INDEX`) can seek the
//! single matching inner row through the index. The seek and the re-checked
//! `ON` `=` must agree exactly (no dropped matches, correct NULL padding),
//! including over a left-deep chain mixing rowid and unique-index seeks.
//!
//! Each query's output is compared against the sqlite3 CLI.

#![cfg(feature = "std")]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

// `t.c` is an inline UNIQUE column (INTEGER affinity, BINARY); `t.d` is covered
// by a standalone `CREATE UNIQUE INDEX` (TEXT affinity). `o.x`/`o.w` match those
// affinities so the equal-affinity guard admits the index seek.
const SCHEMA: &str = "CREATE TABLE o(x INTEGER, w TEXT, y TEXT);\
     INSERT INTO o VALUES(10,'p','a'),(20,'q','b'),(30,'z','c'),(NULL,'q','n'),\
       (20,'p','b2'),(99,'q','miss'),(-5,'z','neg'),(20,'r','three');\
     CREATE TABLE t(k INTEGER PRIMARY KEY, c INTEGER UNIQUE, d TEXT, nm TEXT);\
     INSERT INTO t VALUES(1,10,'p','ten'),(2,20,'q','twenty'),(3,50,'z','fifty');\
     CREATE UNIQUE INDEX ud ON t(d);";

/// Queries whose join can seek the inner table by a unique index.
const QUERIES: &[&str] = &[
    // Inline UNIQUE column `c` (INTEGER), either operand order.
    "SELECT o.y, t.nm FROM o JOIN t ON o.x = t.c ORDER BY o.y",
    "SELECT o.y, t.nm FROM o JOIN t ON t.c = o.x ORDER BY o.y",
    "SELECT * FROM o JOIN t ON o.x = t.c ORDER BY o.y",
    "SELECT o.y, t.c, t.nm FROM o LEFT JOIN t ON o.x = t.c ORDER BY o.y",
    "SELECT o.y FROM o LEFT JOIN t ON o.x = t.c WHERE t.nm IS NULL ORDER BY o.y",
    "SELECT count(*), count(t.c) FROM o LEFT JOIN t ON o.x = t.c",
    "SELECT o.y, t.nm FROM o JOIN t ON o.x = t.c ORDER BY o.y LIMIT 2 OFFSET 1",
    "SELECT t.nm, count(*) FROM o JOIN t ON o.x = t.c GROUP BY t.nm ORDER BY t.nm",
    // Compound `ON`: the unique-column equality drives the seek, the extra
    // conjunct just filters the seeked row (either conjunct order).
    "SELECT o.y, t.nm FROM o JOIN t ON o.x = t.c AND t.nm <> 'ten' ORDER BY o.y",
    "SELECT o.y, t.nm FROM o JOIN t ON t.nm <> 'ten' AND o.x = t.c ORDER BY o.y",
    // Standalone `CREATE UNIQUE INDEX` over a TEXT column, matched to `o.w`.
    "SELECT o.y, t.nm FROM o JOIN t ON o.w = t.d ORDER BY o.y, t.nm",
    "SELECT o.y, t.nm FROM o LEFT JOIN t ON o.w = t.d ORDER BY o.y, t.nm",
];

fn cli_rows(bin: &str, sql: &str) -> String {
    let full = format!("{SCHEMA} {sql}");
    let out = Command::new(bin)
        .arg(":memory:")
        .arg(&full)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn unique_index_seek_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    for q in QUERIES {
        assert_eq!(
            cli_rows("sqlite3", q),
            cli_rows(g, q),
            "sqlite3 vs graphite `{q}`"
        );
    }
}

// A three-table chain mixing a unique-index seek (`o.x = t.c`) with a rowid seek
// (`t.k = u.uid`): the first inner is fetched by its UNIQUE index, the second by
// its INTEGER PRIMARY KEY off the first seeked inner.
const CHAIN: &str = "CREATE TABLE o(x INTEGER, y TEXT);\
     INSERT INTO o VALUES(10,'a'),(20,'b'),(30,'c'),(NULL,'n'),(20,'b2'),(99,'m');\
     CREATE TABLE t(k INTEGER PRIMARY KEY, c INTEGER UNIQUE, tn TEXT);\
     INSERT INTO t VALUES(1,10,'t1'),(2,20,'t2'),(5,50,'t5');\
     CREATE TABLE u(uid INTEGER PRIMARY KEY, un TEXT);\
     INSERT INTO u VALUES(1,'u1'),(2,'u2'),(5,'u5');";

const CHAIN_QUERIES: &[&str] = &[
    "SELECT o.y, t.tn, u.un FROM o JOIN t ON o.x = t.c JOIN u ON t.k = u.uid ORDER BY o.y",
    "SELECT o.y, u.un FROM o JOIN t ON o.x = t.c JOIN u ON t.k = u.uid WHERE u.un <> 'u5' ORDER BY o.y",
    "SELECT count(*) FROM o JOIN t ON o.x = t.c JOIN u ON t.k = u.uid",
];

#[test]
fn mixed_chain_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    for q in CHAIN_QUERIES {
        let full = format!("{CHAIN} {q}");
        let sq = Command::new("sqlite3")
            .arg(":memory:")
            .arg(&full)
            .output()
            .unwrap();
        let gr = Command::new(g).arg(":memory:").arg(&full).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&sq.stdout),
            String::from_utf8_lossy(&gr.stdout),
            "sqlite3 vs graphite `{q}`"
        );
    }
}
