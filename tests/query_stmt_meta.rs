//! Prepared-statement metadata, differential against SQLite: the result
//! column names and declared types (`sqlite3_column_name` /
//! `sqlite3_column_decltype`) and the parameters (`sqlite3_bind_parameter_*`)
//! of a statement before it runs.
//!
//! The oracle is `tests/stmt_meta.c`, built by this test against the SQLite
//! amalgamation (`$GRAPHITESQL_ORACLE_CACHE`, default
//! `~/.cache/graphitesql-oracle`, as `scripts/speedtest-compare.sh` fetches
//! it). Without the amalgamation or a C compiler the oracle half is skipped;
//! the literal expectations (checked against SQLite 3.55.0) always run.

#![cfg(feature = "std")]

use graphitesql::Connection;
use std::path::PathBuf;
use std::process::Command;

const SETUP: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c, d VARCHAR(10) NOT NULL DEFAULT 'x');\
     CREATE TABLE u(x INT, y DECIMAL(5,2));\
     CREATE VIEW v AS SELECT b AS vb, c + 1 AS vc, d FROM t;\
     CREATE TABLE w(k TEXT PRIMARY KEY, v BLOB) WITHOUT ROWID;";

/// What graphitesql reports for `sql`, in the oracle's format.
fn graphite(db: &mut Connection, sql: &str) -> String {
    let mut out = format!("sql {sql}\n");
    let stmt = match db.prepare_mut(sql) {
        Ok(s) => s,
        Err(e) => {
            out.push_str(&format!("error {e}\n"));
            return out;
        }
    };
    out.push_str(&format!("cols {}\n", stmt.column_count()));
    for i in 0..stmt.column_count() {
        out.push_str(&format!(
            "col {i} {}|{}\n",
            stmt.column_name(i).unwrap_or("-"),
            stmt.column_decltype(i).unwrap_or("-")
        ));
    }
    out.push_str(&format!("params {}\n", stmt.parameter_count()));
    for i in 1..=stmt.parameter_count() {
        out.push_str(&format!(
            "param {i} {}\n",
            stmt.parameter_name(i).unwrap_or("-")
        ));
        if let Some(name) = stmt.parameter_name(i) {
            assert_eq!(stmt.parameter_index(name), Some(i), "{sql}: {name}");
        }
    }
    out
}

/// The oracle binary, built on first use; `None` when it cannot be.
fn oracle_bin() -> Option<PathBuf> {
    let cache = std::env::var_os("GRAPHITESQL_ORACLE_CACHE")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/graphitesql-oracle"))
        })?;
    let amalg = cache.join("sqlite-amalgamation-3550000");
    if !amalg.join("sqlite3.c").is_file() {
        return None;
    }
    let bin = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("stmt_meta_oracle");
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/stmt_meta.c");
    let fresh = |b: &PathBuf| {
        let (Ok(b), Ok(s)) = (std::fs::metadata(b), std::fs::metadata(&src)) else {
            return false;
        };
        b.modified().ok() >= s.modified().ok()
    };
    if !fresh(&bin) {
        let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
        let tmp = bin.with_extension(format!("tmp{}", std::process::id()));
        let ok = Command::new(cc)
            .arg("-O0")
            .arg("-I")
            .arg(&amalg)
            .arg("-o")
            .arg(&tmp)
            .arg(&src)
            .arg(amalg.join("sqlite3.c"))
            .args(["-lpthread", "-lm"])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
        std::fs::rename(&tmp, &bin).ok()?;
    }
    Some(bin)
}

fn oracle(sqls: &[&str]) -> Option<String> {
    let bin = oracle_bin()?;
    let out = Command::new(bin).arg(SETUP).args(sqls).output().ok()?;
    assert!(
        out.status.success(),
        "oracle failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

const CASES: &[&str] = &[
    "SELECT * FROM t",
    "SELECT a, b AS bee, c, d, rowid, oid, _rowid_ FROM t",
    "SELECT t.a, a + 1, upper(b), 5, NULL, CAST(c AS INT) FROM t",
    "SELECT b COLLATE nocase, (b) FROM t",
    "SELECT * FROM v",
    "SELECT vb, vc FROM v WHERE d = 'q'",
    "SELECT * FROM (SELECT a AS p, b AS q FROM t) AS s",
    "SELECT q FROM (SELECT a AS p, b AS q FROM t)",
    "WITH c(m, n) AS (SELECT x, y FROM u) SELECT m, n FROM c",
    "WITH RECURSIVE c(m) AS (VALUES(1) UNION ALL SELECT m + 1 FROM c) SELECT m FROM c",
    "SELECT (SELECT y FROM u), (SELECT max(x) FROM u) FROM t",
    "SELECT (SELECT t.b) FROM t",
    "SELECT x FROM u UNION SELECT a FROM t",
    "SELECT a FROM t UNION ALL SELECT y FROM u",
    "SELECT t.*, u.* FROM t, u",
    "SELECT k, v FROM w",
    "SELECT count(*), max(a), sum(c) FROM t GROUP BY b",
    "SELECT a, row_number() OVER (ORDER BY a) FROM t",
    "VALUES(1, 'a')",
    "SELECT * FROM (SELECT a FROM t UNION SELECT x FROM u)",
    "SELECT * FROM (SELECT x FROM u UNION ALL SELECT a FROM t)",
    "SELECT a, +a, -a, a AS z FROM t AS t2",
    "SELECT * FROM t JOIN u ON a = x",
    "SELECT * FROM u NATURAL JOIN (SELECT x, b FROM u, t)",
    "SELECT (SELECT b FROM u LIMIT 1) FROM t",
    "SELECT y FROM u WHERE x IN (SELECT a FROM t)",
    "WITH c AS (SELECT * FROM v) SELECT c.vb, c2.d FROM c, c AS c2",
    "SELECT * FROM (SELECT * FROM (SELECT d AS e FROM t))",
    "SELECT DISTINCT b FROM t ORDER BY 1",
    "SELECT max(a), b FROM t",
    "SELECT ?, ?5, :a, @b, :a, ?, $c",
    "SELECT ?2, ?1, ?2, :x, ?",
    "SELECT :x, ?1, :y",
    "SELECT ?01, ?1",
    "SELECT 1 FROM t WHERE a = ?3",
    "INSERT INTO t(a, b) VALUES (?1, :b)",
    "INSERT INTO t(a, b) VALUES (?, ?) RETURNING a, b, a * 2",
    "UPDATE t SET b = :b WHERE a = :a RETURNING *",
    "DELETE FROM t WHERE a > ? RETURNING d",
    "CREATE TABLE z(q)",
    "PRAGMA table_info(t)",
    "PRAGMA user_version",
    "PRAGMA user_version = 3",
    "EXPLAIN SELECT 1",
    "EXPLAIN QUERY PLAN SELECT * FROM t",
    "BEGIN",
    "SELECT * FROM nosuch",
];

#[test]
fn metadata_matches_sqlite() {
    let mut db = Connection::open_memory().unwrap();
    db.execute_batch(SETUP).unwrap();
    let got: String = CASES.iter().map(|sql| graphite(&mut db, sql)).collect();
    let Some(want) = oracle(CASES) else {
        eprintln!("SQLite amalgamation or C compiler not found: oracle half skipped");
        return;
    };
    // An unknown table is an error at `sqlite3_prepare`; graphitesql's
    // `prepare` checks the syntax only (it reports the error when the
    // statement starts), so it has no columns until then.
    let want = want.replace(
        "sql SELECT * FROM nosuch\nerror no such table: nosuch\n",
        "sql SELECT * FROM nosuch\ncols 0\nparams 0\n",
    );
    for (g, w) in got.split("sql ").zip(want.split("sql ")) {
        assert_eq!(g, w);
    }
    assert_eq!(got, want);
}

#[test]
fn metadata_literals() {
    let mut db = Connection::open_memory().unwrap();
    db.execute_batch(SETUP).unwrap();
    let stmt = db
        .prepare("SELECT a, b, c, t.d, a + 1, vb, rowid FROM t, v")
        .unwrap();
    assert_eq!(
        (0..8).map(|i| stmt.column_decltype(i)).collect::<Vec<_>>(),
        [
            Some("INTEGER"),
            Some("TEXT"),
            None,
            Some("VARCHAR(10)"),
            None,
            Some("TEXT"),
            Some("INTEGER"),
            None
        ]
    );
    assert_eq!(
        stmt.column_names(),
        ["a", "b", "c", "d", "a + 1", "vb", "a"]
    );
    assert_eq!(stmt.column_name(7), None);
    let stmt = db.prepare("SELECT ?, ?5, :a, @b, :a, ?, $c").unwrap();
    assert_eq!(stmt.parameter_count(), 9);
    assert_eq!(
        (0..=10).map(|i| stmt.parameter_name(i)).collect::<Vec<_>>(),
        [
            None,
            None,
            None,
            None,
            None,
            Some("?5"),
            Some(":a"),
            Some("@b"),
            None,
            Some("$c"),
            None
        ]
    );
    assert_eq!(stmt.parameter_index(":a"), Some(6));
    assert_eq!(stmt.parameter_index("?5"), Some(5));
    assert_eq!(stmt.parameter_index(":nosuch"), None);
}
