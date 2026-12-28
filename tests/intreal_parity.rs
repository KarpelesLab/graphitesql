//! `MEM_IntReal` parity: a whole number given REAL affinity in a register
//! (`OP_MakeRecord` / `OP_TypeCheck` / `OP_Affinity` with P5) is kept as an
//! integer flagged "really a real". It reads as REAL (`typeof`, `quote`,
//! text `7.0`), but a function that returns one of its arguments with
//! `sqlite3_result_value` — scalar `max()` / `min()`, `nullif()` — copies
//! the register, flag and all, so when the result is next written into a
//! record without REAL affinity (the RETURNING ephemeral table, a sorter,
//! a materialized subquery, a column without affinity) it is stored, and
//! read back, as the integer `7`. graphitesql passed function arguments as
//! `Value`s, which turned the IntReal into a plain real, so
//! `INSERT INTO t(c3 REAL) VALUES(7) RETURNING max(1, c3)` printed `7.0`
//! where sqlite prints `7` (a coverage-guided fuzzer find).
//!
//! The sweep runs every script through the graphitesql and `sqlite3` CLIs in
//! the list, quote and json output modes and asserts the outputs equal.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn run(bin: &str, script: &str) -> String {
    let mut child = Command::new(bin)
        .arg(":memory:")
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
    let o = child.wait_with_output().unwrap();
    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&o.stderr));
    s
}

/// Run `script` (echoed, so a divergence names its statement) in each output
/// mode through both CLIs and assert the outputs match line by line.
fn assert_parity(script: &str) {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    for mode in ["list", "quote", "json"] {
        let full = format!(".echo on\n.mode {mode}\n{script}");
        let want = run("sqlite3", &full);
        let got = run(g, &full);
        if want != got {
            let first = want
                .lines()
                .zip(got.lines())
                .position(|(a, b)| a != b)
                .unwrap_or(want.lines().count().min(got.lines().count()));
            let ctx: Vec<&str> = want.lines().skip(first.saturating_sub(3)).take(4).collect();
            panic!(
                "mode {mode}: diverged at output line {first}\nsqlite3:\n{}\ngraphitesql:\n{}",
                ctx.join("\n"),
                got.lines()
                    .skip(first.saturating_sub(3))
                    .take(4)
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
    }
}

/// Expressions over the REAL column `c3` holding a whole number.
const EXPRS: &[&str] = &[
    "c3",
    "+c3",
    "max(1,c3)",
    "min(100,c3)",
    "max(c3,c3)",
    "max(1,c3,2)",
    "nullif(c3,0)",
    "nullif(c3,7)",
    "nullif(max(1,c3),0)",
    "max(1,nullif(c3,0))",
    "coalesce(c3,0)",
    "ifnull(c3,0)",
    "iif(1,c3,0)",
    "likely(c3)",
    "unlikely(max(1,c3))",
    "likelihood(c3,0.5)",
    "case when 1 then max(1,c3) end",
    "(select max(1,c3))",
    "typeof(max(1,c3))",
    "quote(max(1,c3))",
    "quote(nullif(c3,0))",
    "max(1,c3)||''",
    "printf('%s %d %f %g',max(1,c3),max(1,c3),max(1,c3),max(1,c3))",
    "json_array(max(1,c3))",
    "json_quote(nullif(c3,0))",
    "json_object('a',max(1,c3))",
    "max(1,c3)+0",
    "max(1,c3)*2",
    "max(1,c3)/2",
    "max(1,c3)%3",
    "-max(1,c3)",
    "abs(nullif(c3,0))",
    "round(max(1,c3))",
    "cast(max(1,c3) as text)",
    "cast(nullif(c3,0) as integer)",
    "cast(nullif(c3,0) as numeric)",
    "cast(nullif(c3,0) as blob)",
    "hex(max(1,c3))",
    "length(max(1,c3))",
    "substr(max(1,c3),1)",
    "max(1,c3)=7",
    "max(1,c3)='7'",
    "max(1,c3)='7.0'",
    "max(1,c3) IN (7,'7.0')",
    "max(1,c3) IS 7.0",
];

#[test]
fn returning_and_select_sweep() {
    let mut s = String::from(
        "CREATE TABLE t(c3 REAL, d INTEGER PRIMARY KEY);\n\
         CREATE TABLE s(c3 REAL, d INTEGER PRIMARY KEY) STRICT;\n\
         CREATE TABLE log(a,b,c);\n",
    );
    for e in EXPRS {
        s += &format!("INSERT INTO t(c3) VALUES (7) RETURNING {e};\n");
        s += &format!("INSERT INTO s(c3) VALUES (7) RETURNING {e};\n");
        s += &format!("UPDATE t SET c3=9 WHERE d=1 RETURNING {e};\n");
        s += &format!(
            "INSERT INTO t(d,c3) VALUES (1,11) ON CONFLICT(d) DO UPDATE \
             SET c3=excluded.c3 RETURNING {e};\n"
        );
        s += &format!("SELECT {e} FROM t WHERE d=1;\n");
        s += &format!("WITH w(c3) AS MATERIALIZED (SELECT c3 FROM t) SELECT {e} FROM w LIMIT 1;\n");
        s += &format!(
            "INSERT INTO t(c3) VALUES (7) RETURNING (SELECT x FROM (SELECT {e} AS x)), \
             (SELECT {e} GROUP BY 1), (SELECT DISTINCT {e}), (SELECT {e} UNION ALL SELECT 2);\n"
        );
        s += &format!("INSERT INTO log SELECT {e}, typeof({e}), quote({e}) FROM s RETURNING *;\n");
    }
    s += "SELECT a, typeof(a), quote(a), b, c FROM log;\nPRAGMA integrity_check;\n";
    assert_parity(&s);
}

#[test]
fn magnitudes_and_storage() {
    assert_parity(
        "CREATE TABLE t(c3 REAL);\n\
         CREATE TABLE s(c3 REAL) STRICT;\n\
         CREATE TABLE k(a, b NUMERIC, c TEXT, e INTEGER, f REAL, g BLOB, h ANY);\n\
         CREATE TABLE ks(a ANY, b TEXT, f REAL) STRICT;\n\
         INSERT INTO t VALUES(140737488355327) RETURNING max(1,c3), nullif(c3,0);\n\
         INSERT INTO t VALUES(140737488355328) RETURNING max(1,c3), nullif(c3,0);\n\
         INSERT INTO t VALUES(-140737488355328) RETURNING max(-1e300,c3), nullif(c3,0);\n\
         INSERT INTO t VALUES(-140737488355329) RETURNING max(-1e300,c3), nullif(c3,0);\n\
         INSERT INTO t VALUES(9223372036854775807) RETURNING max(1,c3), nullif(c3,0);\n\
         INSERT INTO s VALUES(140737488355328) RETURNING max(1,c3), nullif(c3,0);\n\
         INSERT INTO s VALUES(-5) RETURNING max(-10,c3), nullif(c3,0);\n\
         INSERT INTO t VALUES('7') RETURNING max(1,c3), nullif(c3,0), max('a',c3), min('a',c3);\n\
         INSERT INTO t VALUES(2.5),(0),(-0.0),(8),(8.0) RETURNING max(0,c3), nullif(c3,1), min(c3,100,50);\n\
         INSERT INTO k SELECT max(1,c3),max(1,c3),max(1,c3),max(1,c3),max(1,c3),max(1,c3),max(1,c3) FROM t RETURNING *;\n\
         INSERT INTO ks SELECT max(1,c3), nullif(c3,0), max(1,c3) FROM s RETURNING *, quote(a), quote(f);\n\
         SELECT quote(a),quote(b),quote(c),quote(e),quote(f),quote(g),quote(h),typeof(a),typeof(h) FROM k;\n\
         SELECT quote(a),quote(b),quote(f) FROM ks;\n\
         CREATE TABLE w(a REAL, b REAL, c);\n\
         INSERT INTO w VALUES(1,2,3) RETURNING max(a,b), min(a,b), max(a,c), max(c,a), nullif(a,b), max(a,b,c);\n\
         PRAGMA integrity_check;\n",
    );
}

#[test]
fn triggers_subqueries_aggregates_windows() {
    assert_parity(
        "CREATE TABLE t(c3 REAL, d INTEGER PRIMARY KEY);\n\
         CREATE TABLE log(a,b,c,d,e,f);\n\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES(max(1,new.c3), \
           nullif(new.c3,0), new.c3, +new.c3, quote(max(1,new.c3)), typeof(nullif(new.c3,0))); END;\n\
         CREATE TRIGGER tr2 BEFORE INSERT ON t BEGIN INSERT INTO log VALUES(max(1,new.c3), \
           nullif(new.c3,0), new.c3, +new.c3, quote(max(1,new.c3)), typeof(nullif(new.c3,0))); END;\n\
         CREATE TRIGGER tr3 AFTER UPDATE ON t BEGIN INSERT INTO log VALUES(max(1,new.c3), \
           nullif(new.c3,0), new.c3, +old.c3, max(old.c3,0), typeof(nullif(new.c3,0))); END;\n\
         INSERT INTO t(c3) VALUES (5),(123456789012345),(140737488355328),(2.5),('12'),('x');\n\
         UPDATE t SET c3=c3+1 WHERE d<4;\n\
         SELECT *, typeof(a), quote(a), quote(b), quote(c), quote(d) FROM log;\n\
         CREATE VIEW v AS SELECT c3 FROM t;\n\
         CREATE TRIGGER vt INSTEAD OF INSERT ON v BEGIN INSERT INTO log VALUES(max(1,new.c3),0,0,0,0,0); END;\n\
         INSERT INTO v VALUES(3);\n\
         SELECT a, quote(a) FROM log WHERE b=0;\n\
         INSERT INTO t(c3) VALUES(7) RETURNING (SELECT max(c3)), (SELECT min(nullif(c3,0))), \
           (SELECT sum(max(1,c3))), (SELECT total(c3)), (SELECT avg(c3)), (SELECT group_concat(max(1,c3))), \
           (SELECT json_group_array(max(1,c3))), (SELECT json_group_object('a',nullif(c3,0))), (SELECT count(c3));\n\
         INSERT INTO t(c3) VALUES(7) RETURNING (SELECT first_value(max(1,c3)) OVER ()), \
           (SELECT last_value(c3) OVER ()), (SELECT nth_value(nullif(c3,0),1) OVER ()), \
           (SELECT lag(max(1,c3),0) OVER ()), (SELECT lead(c3,0) OVER ()), (SELECT max(nullif(c3,0)) OVER ());\n\
         INSERT INTO t(c3) VALUES(12) RETURNING (SELECT group_concat(x) FROM \
           (SELECT max(1,c3) AS x UNION SELECT 12.0 UNION SELECT 12));\n\
         INSERT INTO t(c3) VALUES(14) RETURNING (SELECT group_concat(x,',') FROM \
           (SELECT max(1,c3) AS x UNION ALL SELECT 13.5 ORDER BY 1));\n\
         SELECT max(c3), min(c3), sum(c3), total(c3), group_concat(c3) FROM t;\n\
         SELECT first_value(c3) OVER (), lag(c3) OVER (), lead(c3) OVER () FROM t;\n\
         CREATE TABLE u(x REAL); INSERT INTO u SELECT max(1,c3) FROM t;\n\
         INSERT INTO u VALUES(3) RETURNING max(0,x), nullif(x,1);\n\
         SELECT x, typeof(x), quote(x) FROM u;\n\
         PRAGMA integrity_check;\n",
    );
}
