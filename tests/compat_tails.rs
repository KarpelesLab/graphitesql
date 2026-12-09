//! The small compatibility tails of ROADMAP §4 ("Candidates to match"), §3.3
//! (collations) and §3.4 (CLI carets), each compared byte for byte against the
//! `sqlite3` 3.55.0 CLI: the same script is fed to both shells on stdin and
//! their stdout and stderr must match, on the legacy engine and on the VM.
//!
//! - `PRAGMA table_list` lists each database's tables in SQLite's `tblHash`
//!   iteration order (hash.c), schema-qualified forms included.
//! - Multi-constraint UPSERT and multi-match `UPDATE … FROM` (the last matching
//!   source row wins, also with RETURNING) — VM only for UPDATE … FROM.
//! - Windowed `sum()`'s integer/real type tag across frame inverses.
//! - REAL ↔ text of extreme exponents (`quote()`, `CAST`, `%!.17g`).
//! - Fractional seconds with `±N months`.
//! - Hex literals that cannot be negated or overflow 64 bits:
//!   `hex literal too big: [-]0x…`, the last one coded wins the caret.
//! - Collations are resolved lazily: a schema naming an unregistered collation
//!   opens and is usable until the collation is actually needed, and an index
//!   using it is deactivated (`bNoQuery`) rather than failing the query.
//! - CLI carets of parse-action errors (`?N` out of range, `#N`), which keep
//!   their offset only when not raised at the statement's terminator before
//!   the schema was first read.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// Run `script` on stdin of `bin` against `db`; `(stdout, stderr)`.
fn run(bin: &str, vm: Option<&str>, db: &str, script: &str) -> (String, String) {
    let mut cmd = Command::new(bin);
    cmd.env("TZ", "UTC")
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(v) = vm {
        cmd.env("GRAPHITESQL_VM", v);
    }
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// Run one-shot `sql` as a command-line argument; `(stdout, stderr)`.
fn run_arg(bin: &str, vm: &str, sql: &str) -> (String, String) {
    let o = Command::new(bin)
        .env("GRAPHITESQL_VM", vm)
        .arg(":memory:")
        .arg(sql)
        .output()
        .unwrap();
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// Compare `script` on `:memory:` against the oracle, on each engine of `vms`.
fn check(script: &str, vms: &[&str]) {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let want = run("sqlite3", None, ":memory:", script);
    for vm in vms {
        let got = run(
            env!("CARGO_BIN_EXE_graphitesql"),
            Some(vm),
            ":memory:",
            script,
        );
        assert_eq!(
            want.0, got.0,
            "stdout, GRAPHITESQL_VM={vm}, script:\n{script}"
        );
        assert_eq!(
            want.1, got.1,
            "stderr, GRAPHITESQL_VM={vm}, script:\n{script}"
        );
    }
}

const BOTH: &[&str] = &["0", "1"];
const VM: &[&str] = &["1"];

#[test]
fn table_list_in_schema_hash_order() {
    check(
        "CREATE TABLE zeta(a); CREATE TABLE alpha(b); CREATE VIEW mid AS SELECT 1;
         CREATE TABLE beta(c INT) STRICT; CREATE TABLE t3(x);
         CREATE TABLE q(y PRIMARY KEY) WITHOUT ROWID;
         CREATE TABLE t1(x); CREATE TABLE t2(x); CREATE TABLE abc(x);
         CREATE TABLE xyz(x); CREATE TABLE foo(x); CREATE TABLE bar(x);
         CREATE INDEX i1 ON t1(x);
         DROP TABLE t2; CREATE TABLE t2b(x); CREATE TABLE more1(x); CREATE TABLE more2(x);
         CREATE TEMP TABLE tt(x);
         ATTACH ':memory:' AS aux; CREATE TABLE aux.z1(x); CREATE TABLE aux.a1(x);
         PRAGMA table_list;
         PRAGMA main.table_list;
         PRAGMA aux.table_list;
         PRAGMA temp.table_list;
         PRAGMA table_list('t1');
         PRAGMA table_list('sqlite_master');
         PRAGMA table_list('sqlite_schema');
         PRAGMA table_list('sqlite_temp_master');
         SELECT name FROM pragma_table_list;
",
        BOTH,
    );
}

#[test]
fn multi_constraint_upsert() {
    check(
        "CREATE TABLE t(a UNIQUE, b UNIQUE, c);
         INSERT INTO t VALUES(1,10,'x'),(2,20,'y'),(3,30,'z');
         INSERT INTO t VALUES(1,20,'n') ON CONFLICT(a) DO UPDATE SET c='a-hit'
           ON CONFLICT(b) DO UPDATE SET c='b-hit';
         INSERT INTO t VALUES(5,30,'n') ON CONFLICT(a) DO UPDATE SET c='a2'
           ON CONFLICT(b) DO UPDATE SET c='b2';
         INSERT INTO t VALUES(2,10,'n') ON CONFLICT(b) DO UPDATE SET c='b3' ON CONFLICT DO NOTHING;
         INSERT INTO t VALUES(2,10,'n') ON CONFLICT(a) DO NOTHING ON CONFLICT(b) DO UPDATE SET c='b4';
         INSERT INTO t VALUES(9,10,'n') ON CONFLICT(a) DO UPDATE SET c='a5';
         INSERT INTO t VALUES(1,99,'n'),(7,30,'m'),(1,30,'k')
           ON CONFLICT(a) DO UPDATE SET c=c||'+a' ON CONFLICT(b) DO UPDATE SET c=c||'+b';
         SELECT * FROM t;
         CREATE TABLE u(id INTEGER PRIMARY KEY, k UNIQUE, v);
         INSERT INTO u VALUES(1,'a',1),(2,'b',2);
         INSERT INTO u VALUES(1,'b',9) ON CONFLICT(k) DO UPDATE SET v=v+100
           ON CONFLICT(id) DO UPDATE SET v=v+1000;
         INSERT INTO u VALUES(1,'b',9) ON CONFLICT(id) DO UPDATE SET v=v+1
           ON CONFLICT(k) DO UPDATE SET v=v+10;
         INSERT INTO u VALUES(3,'b',9) ON CONFLICT DO UPDATE SET v=-v;
         SELECT * FROM u;
         CREATE TABLE w(a,b,c, UNIQUE(a,b), UNIQUE(c));
         INSERT INTO w VALUES(1,1,1),(1,2,2);
         INSERT INTO w VALUES(1,2,1) ON CONFLICT(c) DO UPDATE SET a=10
           ON CONFLICT(a,b) DO UPDATE SET a=20;
         INSERT INTO w VALUES(20,2,1) ON CONFLICT(b,a) DO UPDATE SET c=excluded.c+100 WHERE c>0
           ON CONFLICT(c) DO UPDATE SET c=-1;
         SELECT * FROM w;
",
        BOTH,
    );
}

#[test]
fn multi_match_update_from() {
    check(
        "CREATE TABLE tgt(id INTEGER PRIMARY KEY, v);
         INSERT INTO tgt VALUES(1,0),(2,0),(3,0);
         CREATE TABLE src(id, v);
         INSERT INTO src VALUES(1,10),(1,11),(2,20),(1,12),(2,21),(3,30);
         UPDATE tgt SET v=src.v FROM src WHERE src.id=tgt.id;
         SELECT * FROM tgt;
         CREATE INDEX srci ON src(id);
         UPDATE tgt SET v=src.v FROM src WHERE src.id=tgt.id;
         SELECT * FROM tgt;
         CREATE TABLE tg2(k, v);
         INSERT INTO tg2 VALUES('a',0),('b',0),('a',5);
         CREATE TABLE s2(k, v);
         INSERT INTO s2 VALUES('a',1),('a',2),('b',3),('b',4);
         UPDATE tg2 SET v=s2.v FROM s2 WHERE s2.k=tg2.k RETURNING *;
         UPDATE tg2 SET v=tg2.v+s2.v FROM s2 JOIN s2 AS s3 ON s3.k=s2.k WHERE s2.k=tg2.k;
         SELECT rowid,* FROM tg2;
         CREATE TABLE wr(k PRIMARY KEY, v) WITHOUT ROWID;
         INSERT INTO wr VALUES('a',0),('b',0);
         UPDATE wr SET v=s2.v FROM s2 WHERE s2.k=wr.k RETURNING k, v;
         DELETE FROM tg2 WHERE k='b' RETURNING rowid, *;
",
        VM,
    );
}

#[test]
fn windowed_sum_type_tag() {
    check(
        "CREATE TABLE t(i INTEGER PRIMARY KEY, x);
         INSERT INTO t VALUES(1,1),(2,2.5),(3,3),(4,4),(5,5.5),(6,6),(7,7),(8,NULL),(9,9);
         SELECT i, sum(x) OVER w, typeof(sum(x) OVER w) FROM t
           WINDOW w AS (ORDER BY i ROWS BETWEEN 1 PRECEDING AND CURRENT ROW);
         SELECT i, sum(x) OVER w, typeof(sum(x) OVER w) FROM t
           WINDOW w AS (ORDER BY i ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING);
         SELECT i, sum(x) OVER w, typeof(sum(x) OVER w) FROM t
           WINDOW w AS (ORDER BY i RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING);
         SELECT i, sum(x) OVER w, typeof(sum(x) OVER w) FROM t
           WINDOW w AS (ORDER BY i ROWS 1 PRECEDING EXCLUDE CURRENT ROW);
         CREATE TABLE c(i INTEGER PRIMARY KEY, x);
         INSERT INTO c VALUES(1,'1'),(2,'2.0'),(3,'abc'),(4,X'01'),(5,3),(6,'7'),(7,8);
         SELECT i, sum(x) OVER w, typeof(sum(x) OVER w) FROM c
           WINDOW w AS (ORDER BY i ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING);
         SELECT i, sum(x) OVER w, typeof(sum(x) OVER w) FROM c WINDOW w AS (ORDER BY i GROUPS 1 PRECEDING);
         CREATE TABLE d(i INTEGER PRIMARY KEY, x);
         INSERT INTO d VALUES(1,1e300),(2,1e300),(3,-1e300),(4,1),(5,2);
         SELECT i, sum(x) OVER w, typeof(sum(x) OVER w), total(x) OVER w, avg(x) OVER w FROM d
           WINDOW w AS (ORDER BY i ROWS 2 PRECEDING);
",
        BOTH,
    );
}

#[test]
fn extreme_exponent_reals_round_trip() {
    let mut script = String::from(
        "SELECT quote(1e300), quote(1.7976931348623157e308), quote(2.2250738585072014e-308),
           quote(4.9e-324), quote(1e-310), CAST(1e-320 AS TEXT), CAST(1.23e-315 AS TEXT);
         SELECT quote(1e308*10), quote(-1e308*10), CAST('1e400' AS REAL), CAST('1e-400' AS REAL);
         SELECT CAST('2.4703282292062327e-324' AS REAL), CAST('2.4703282292062328e-324' AS REAL),
           CAST('1.797693134862315807e308' AS REAL);
         SELECT printf('%.17g %!.17g %.20e %g', 1e300, 1e300, 1e-310, 1e-310);
         SELECT json(1e300), json_quote(1e-310), json_array(1.7976931348623157e308);
",
    );
    // A deterministic spread of mantissas and extreme exponents.
    let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for _ in 0..300 {
        let digits: String = (0..1 + next(20))
            .map(|_| (b'0' + next(10) as u8) as char)
            .collect();
        let dp = next(digits.len() as u64 + 1) as usize;
        let e = match next(3) {
            0 => next(60) as i64 + 280,
            1 => -(next(70) as i64) - 280,
            _ => next(680) as i64 - 345,
        };
        let lit = format!("{}.{}e{e}", &digits[..dp], &digits[dp..]);
        let lit = if lit.starts_with('.') {
            format!("0{lit}")
        } else {
            lit
        };
        script.push_str(&format!(
            "SELECT quote(CAST('{lit}' AS REAL)), quote({lit}), CAST(CAST('{lit}' AS REAL) AS TEXT);\n"
        ));
    }
    check(&script, BOTH);
}

#[test]
fn fractional_seconds_with_month_shifts() {
    check(
        "SELECT datetime('2024-03-31 12:34:56.789','-1 month','subsec');
         SELECT strftime('%Y-%m-%d %H:%M:%f','2024-03-31 23:59:59.999','-13 months');
         SELECT strftime('%Y-%m-%d %H:%M:%f','2024-05-15 10:20:30.567','-2.5 months');
         SELECT strftime('%Y-%m-%d %H:%M:%f','2000-02-29 01:02:03.456','-1 year','-1 month','subsec');
         SELECT strftime('%Y-%m-%d %H:%M:%f','2023-07-04 13:14:15.9995','-7 months');
         SELECT strftime('%Y-%m-%d %H:%M:%f',2460000.123456789,'-1 month');
         SELECT strftime('%Y-%m-%d %H:%M:%f',2460000.987654321,'-1 month','+1 month');
         SELECT julianday('2024-03-31 12:34:56.789','-1 month','subsec');
         SELECT unixepoch('2024-03-31 12:34:56.789','-1 month','subsec');
         SELECT datetime(1711888496.7891,'unixepoch','-1 month','subsec');
         SELECT datetime('2024-10-31 12:34:56.7899','-11 months','subsec');
",
        BOTH,
    );
}

#[test]
fn hex_literal_negation_and_overflow() {
    check(
        "SELECT -0x8000000000000000;
         SELECT 0x8000000000000000, typeof(0x8000000000000000);
         SELECT -0x7fffffffffffffff, typeof(-0x8000000000000000);
         SELECT -9223372036854775808, typeof(-9223372036854775808);
         SELECT - 0x8000000000000000;
         SELECT -(0x8000000000000000);
         SELECT -((0x8000000000000000)) + 1;
         SELECT -(0x8000000000000000 + 0);
         SELECT -+0x8000000000000000;
         SELECT -(+(0x8000000000000000));
         SELECT +-0x8000000000000000;
         SELECT - + + 0x8000000000000000;
         SELECT -+0x10000000000000000;
         SELECT -(1+0x8000000000000000);
         SELECT 1 - 0x8000000000000000;
         SELECT 0xffffffffffffffff, -0xffffffffffffffff;
         SELECT 0x10000000000000000;
         SELECT -0x10000000000000000;
         SELECT 1 -
           0x1_0000_0000_0000_0000;
         SELECT quote(-0x8000000000000000), abs(-0x8000000000000000);
         SELECT -0x8000000000000000 FROM;
         SELECT -0X8000000000000000;
",
        BOTH,
    );
}

#[test]
fn parse_action_error_carets() {
    check(
        "CREATE TABLE t(a);
         SELECT a FROM t
           WHERE a = ?999999;
         SELECT 1 WHERE 1 = ?0;
         SELECT ?0, 1;
         SELECT #1;
         SELECT 1 WHERE #2;
         SELECT ?0 FROM;
",
        BOTH,
    );
    if !sqlite3_available() {
        return;
    }
    // On a fresh connection a terminator-triggered error has no offset.
    for sql in [
        "SELECT ?0;",
        "SELECT ?0",
        "SELECT ?0, 1",
        "SELECT ?0 +",
        "SELECT #1;",
        "SELECT 1 WHERE #2",
        "SELECT 1; SELECT ?0;",
        "PRAGMA user_version; SELECT ?0;",
        "CREATE TABLE t(a); SELECT #1;",
    ] {
        let want = run_arg("sqlite3", "0", sql);
        for vm in BOTH {
            let got = run_arg(env!("CARGO_BIN_EXE_graphitesql"), vm, sql);
            assert_eq!(want, got, "GRAPHITESQL_VM={vm}: {sql}");
        }
    }
}

#[test]
fn multi_line_error_carets() {
    check(
        "CREATE TABLE t(a, b, c);
         CREATE TABLE u(a, d);
         SELECT a,
           b,
           zz
         FROM t;
         SELECT *
           FROM t
           WHERE b = nofunc(1);
         SELECT a FROM t WHERE
           b = 1 AND
           qq = 2;
         SELECT 'héllo', 'ünïcödé', zz3 FROM t;
         /* leading
            comment */ SELECT zz6
            FROM t;
         SELECT count(*) FROM t GROUP BY
           zz;
         INSERT INTO t VALUES(1,2,3)
           RETURNING zz;
         SELECT 1 +
           ;
",
        BOTH,
    );
}

/// A database written by SQLite whose schema names a collation this
/// connection does not have (`myco`).
fn unknown_collation_db(dir: &std::path::Path) -> Option<String> {
    let path = dir.join("coll.db");
    let _ = std::fs::remove_file(&path);
    let path = path.to_str().unwrap().to_string();
    let o = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".dbconfig defensive off")
        .arg(&path)
        .arg(
            "CREATE TABLE t(a COLLATE nocase, b);
             CREATE INDEX ti ON t(b COLLATE nocase);
             CREATE TABLE u(x);
             INSERT INTO t VALUES('B',1),('a',2),('C',3);
             INSERT INTO u VALUES('q');
             PRAGMA writable_schema=ON;
             UPDATE sqlite_schema SET sql=replace(sql,'nocase','myco');
             PRAGMA writable_schema=OFF;",
        )
        .output()
        .ok()?;
    o.status.success().then_some(path)
}

#[test]
fn collations_resolve_lazily() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let dir = std::env::temp_dir().join(format!("gsql-compat-tails-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let Some(base) = unknown_collation_db(&dir) else {
        eprintln!("could not build the fixture; skipping");
        return;
    };
    let script = "SELECT * FROM u;
        SELECT a FROM t;
        SELECT a FROM t ORDER BY a;
        SELECT a FROM t ORDER BY a COLLATE binary;
        SELECT b FROM t WHERE b > 1;
        SELECT count(*) FROM t;
        SELECT a FROM t WHERE a = 'a';
        SELECT a FROM t WHERE a = 'a' COLLATE binary;
        INSERT INTO u VALUES('z');
        INSERT INTO t VALUES('d',4);
        SELECT max(a) FROM t;
        UPDATE t SET a='x' WHERE rowid=1;
        DELETE FROM t WHERE rowid=2;
        SELECT a, b FROM t;
        CREATE TABLE v(x COLLATE myco);
        CREATE TABLE v2(x);
        CREATE INDEX v2i ON v2(x COLLATE myco);
        SELECT 'a' = 'b' COLLATE myco;
        PRAGMA index_xinfo(ti);
        REINDEX;
        VACUUM;
";
    let copy = |tag: &str| {
        let p = dir.join(format!("coll-{tag}.db"));
        std::fs::copy(&base, &p).unwrap();
        p.to_str().unwrap().to_string()
    };
    let want = run("sqlite3", None, &copy("o"), script);
    let got = run(
        env!("CARGO_BIN_EXE_graphitesql"),
        Some("1"),
        &copy("v"),
        script,
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(want.0, got.0, "stdout");
    assert_eq!(want.1, got.1, "stderr");
}
