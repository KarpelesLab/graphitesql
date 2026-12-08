//! Parity gates for the planner shapes of the SQLite-port VM that the first
//! planner pass left to the legacy engine (`src/vm/planner`): partial
//! indexes (`whereUsablePartialIndex`, `wherePartIdxExpr`,
//! `whereApplyPartialIndexConstraints`), indexes on expressions
//! (`exprMightBeIndexed`, `whereIndexExprTrans`, `Parse.pIdxEpr`),
//! `WITHOUT ROWID` tables as scan and seek targets, and the reuse of an IN
//! operator's RHS subroutine (`OP_OpenDup`):
//!
//! * `explain_matches_sqlite`: `EXPLAIN` of every corpus statement is
//!   byte-identical to the real `sqlite3` (3.55.0) listing, and every corpus
//!   statement compiles on the VM.
//! * `eqp_matches_sqlite`: `EXPLAIN QUERY PLAN` of every corpus statement
//!   the VM plans matches the oracle.
//! * `results_match_sqlite_and_legacy`: a script runs on `sqlite3`, on the
//!   VM and on the legacy executor; query rows must match `sqlite3` exactly
//!   (same plan, same order) and the legacy engine as a multiset, and the
//!   VM-written database must pass the real `PRAGMA integrity_check`.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

/// The schema of the gates.
const SCHEMA: &[&str] = &[
    // Partial indexes.
    "create table t1(a integer primary key, b, c text, d int)",
    "create index t1b on t1(b) where b is not null",
    "create index t1cd on t1(c, d) where d > 10",
    "create index t1dx on t1(d) where c = 'x'",
    // Indexes on expressions.
    "create table t2(x integer primary key, y text, z int)",
    "create index t2abs on t2(abs(z))",
    "create index t2ly on t2(lower(y), z)",
    "create index t2cat on t2(y || 'x')",
    // WITHOUT ROWID tables.
    "create table w1(a int, b int, c, d, primary key(a, b)) without rowid",
    "create index w1c on w1(c)",
    "create index w1db on w1(d, b)",
    "create table w2(k text primary key collate nocase, v) without rowid",
    "create table w3(p int primary key desc, q, r) without rowid",
    "create index w3q on w3(q) where q > 0",
    // IN subroutines.
    "create table t3(m, n, o)",
    "create index t3mn on t3(m, n)",
    "create index t3n on t3(n)",
    // Vector IN / = terms.
    "create table t4(a, b, c)",
    "create index t4ab on t4(a, b)",
];

/// Statements whose `EXPLAIN` must match `sqlite3`.
const CORPUS: &[&str] = &[
    // Partial indexes.
    "select * from t1 where b = 5",
    "select b from t1 where b > 3",
    "select b from t1 where b is not null order by b",
    "select * from t1 where b is null",
    "select * from t1 where c = 'q' and d = 20",
    "select * from t1 where c = 'q' and d > 10",
    "select * from t1 where c = 'q' and d > 11",
    "select d from t1 where c = 'x' and d = 3",
    "select c, d from t1 where c = 'x'",
    "select * from t1 where c = 'x' and d > 2",
    "select * from t2 left join t1 on t1.b = t2.z",
    "select * from t2 left join t1 on t1.b = t2.z where t1.b is not null",
    "select * from t2, t1 where t1.b = t2.z",
    "delete from t1 where b = 5",
    "update t1 set d = 1 where b = 5",
    "update t1 set b = 2 where c = 'x' and d = 4",
    // Indexes on expressions.
    "select * from t2 where abs(z) = 3",
    "select abs(z) from t2 where abs(z) > 3",
    "select x from t2 where abs(z) between 1 and 4",
    "select * from t2 where lower(y) = 'abc' and z = 1",
    "select lower(y), z from t2 order by lower(y)",
    "select y || 'x' from t2 where y || 'x' = 'ax'",
    "select * from t2 order by abs(z)",
    "select z from t2 where abs(z) = 2 order by abs(z)",
    "select * from t2 where lower(y) in ('a', 'b')",
    "select * from t1, t2 where abs(t2.z) = t1.a",
    "update t2 set y = 'q' where abs(z) = 3",
    "delete from t2 where lower(y) = 'abc'",
    "select * from t1 left join t2 on abs(t2.z) = t1.d",
    "select x from t2 where abs(z) = 3 and lower(y) = 'a'",
    "select abs(z) from t2 where abs(z) = 3 or y || 'x' = 'bx'",
    "select lower(y) from t2 where lower(y) > 'b'",
    "select count(*) from t2 where abs(z) > 1",
    "select * from t1 where b = 5 or (c = 'x' and d = 3)",
    "select * from t1 where d > 11 and c = 'q' and b is not null",
    // WITHOUT ROWID.
    "select * from w1",
    "select * from w1 where a = 1",
    "select * from w1 where a = 1 and b = 2",
    "select * from w1 where a > 1",
    "select * from w1 where a = 1 and b > 2 order by b desc",
    "select * from w1 where c = 3",
    "select c, a from w1 where c = 3",
    "select b from w1 where d = 4",
    "select * from w1 where d = 4 and b = 1",
    "select * from w1 order by a, b",
    "select * from w1 order by c",
    "select * from w1 where c > 1 order by c",
    "select * from w2 where k = 'ABC'",
    "select * from w2 where k > 'b'",
    "select * from w3 where p > 3 order by p desc",
    "select * from w3 where q = 3",
    "select * from t1, w1 where w1.a = t1.a",
    "select * from w1, t1 where t1.a = w1.d",
    "select * from w1 where a in (1, 2) and b = 2",
    "delete from w1 where c = 3",
    "delete from w1 where a = 1 and b = 2",
    "update w1 set d = 5 where a = 1",
    "update w1 set c = 9 where b = 2",
    "update w1 set b = b + 1 where a = 1",
    "update w2 set v = 1 where k = 'x'",
    "select * from w1 where c = 3 or d = 4",
    "select * from w1 where (c = 3 or d = 4) and a > 0",
    "select * from t1, w2 where w2.v = t1.c",
    "select * from t1 left join w1 on w1.c = t1.d",
    "select * from t1 right join w1 on w1.a = t1.a",
    "select * from w1 right join t1 on w1.a = t1.a and w1.b = t1.d",
    "select count(*) from w1",
    "select * from w3 where q > 5",
    "select * from w3 where q = 3 and r = 1",
    "update w3 set p = p + 10 where q = 3",
    "update w2 set k = 'zz' where v = 1",
    "delete from w3 where q > 0",
    // IN subroutines reused.
    "select * from t3 where m in (1, 2, 3) and n in (4, 5, 6)",
    "select * from t3 where m in (1, 2, 3) or n in (4, 5, 6)",
    "select * from t3 where m = 1 and n in (1, 2, 3) order by n desc",
    "select * from t3 where (m in (1, 2, 3) or o = 1) and m in (1, 2, 3)",
    "select * from t3 where m in (select x from t2) and n = 1",
    "select * from t3 where (m = 1 or n = 2) and o in (1, 2, 3, 4)",
    "select * from t3 where (m = 1 or n = 2) and o in (select z from t2)",
    "select * from (select * from t3 union all select * from t3) where m in (select x from t2)",
    // Vector IN (SELECT ...) driving an index.
    "select * from t4 where (a, b) in (select x, z from t2)",
    "select * from t4 where (b, a) in (select x, z from t2)",
    "select * from t4 where (a, c) in (select x, z from t2)",
    "select * from t4 where (c, a) in (select x, z from t2)",
    "select * from t4 where (a, b) in (values(1, 4), (2, 5))",
    "select * from t4 where (a, b) in (select x, z from t2 order by 2)",
    "select * from t4 where a = 1 and (b, c) in (select x, z from t2)",
    "select * from w1 where (a, b) in (select x, z from t2)",
    "select * from w1 where (b, a) in (select x, z from t2) order by a",
    "select * from t1 where (a, b) in (select x, z from t2)",
    "select * from t2, t4 where (t4.a, t4.b) in (select m, n from t3) and t4.c = t2.x",
    "update t4 set c = c + 1 where (a, b) in (select x, z from t2)",
    "delete from t4 where (a, b) in (select m, n from t3 where o = 3)",
    "select * from t1, t3 where t3.o = t1.a and t1.a in (select z from t2)",
    "select * from t1, t3 where t3.o = t1.a and t3.o in (select z from t2)",
    "select * from t3, t1 where t1.d = t3.m and t3.m in (select z from t2)",
    "select * from t3, t1 where t1.d = t3.n and t1.d in (select z from t2) and t3.m = 1",
    "select * from t3 where (m = 1 or n = 2) and o in (1, 2, 3, 4) and m in (1, 2, 3)",
];

/// A fresh temp database path.
fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-planner2-{}-{tag}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&p);
    p
}

fn oracle_explain(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".explain off")
        .arg("-list")
        .arg(db)
        .arg(format!("EXPLAIN {sql}"))
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

fn field(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => r.to_string(),
        Value::Text(t) => String::from_utf8_lossy(t.as_bytes()).into_owned(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

fn graphite_explain(db: &Path, sql: &str) -> String {
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let r = match conn.query(&format!("EXPLAIN {sql}")) {
        Ok(r) => r,
        Err(e) => return format!("error: {e}"),
    };
    // The CLI shows control characters as `^X`.
    let caret = |s: String| {
        s.chars()
            .flat_map(|c| {
                if (c as u32) < 0x20 && c != '\n' && c != '\t' {
                    vec!['^', char::from(c as u8 + 0x40)]
                } else {
                    vec![c]
                }
            })
            .collect::<String>()
    };
    r.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| caret(field(v)))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Build `schema` with `sqlite3`, then check every `corpus` statement
/// compiles on the VM with an `EXPLAIN` identical to the oracle's.
fn check_explain(tag: &str, schema: &[&str], corpus: &[&str]) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb(tag);
    let st = Command::new("sqlite3")
        .arg(&db)
        .arg(schema.join(";"))
        .status()
        .unwrap();
    assert!(st.success());
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let mut failures = Vec::new();
    for sql in corpus {
        if !conn.vm_compiles(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
            continue;
        }
        let want = oracle_explain(&db, sql);
        let got = graphite_explain(&db, sql);
        if want != got {
            failures.push(format!(
                "--- {sql}\n=== sqlite3:\n{want}\n=== graphite:\n{got}\n"
            ));
        }
    }
    drop(conn);
    let _ = std::fs::remove_file(&db);
    assert!(
        failures.is_empty(),
        "{} of {} statements differ:\n{}",
        failures.len(),
        corpus.len(),
        failures.join("\n")
    );
}

fn oracle_eqp(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".explain off")
        .arg("-list")
        .arg(db)
        .arg(format!("EXPLAIN QUERY PLAN {sql}"))
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

fn graphite_eqp(conn: &Connection, sql: &str) -> String {
    match conn.query(&format!("EXPLAIN QUERY PLAN {sql}")) {
        Ok(r) => r
            .rows
            .iter()
            .map(|row| row.iter().map(field).collect::<Vec<_>>().join("|"))
            .collect::<Vec<_>>()
            .join("\n"),
        Err(e) => format!("error: {e}"),
    }
}

/// Build `schema` with `sqlite3`, then check every `corpus` statement's
/// `EXPLAIN QUERY PLAN` comes from the VM and matches the oracle's.
fn check_eqp(tag: &str, schema: &[&str], corpus: &[&str]) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb(tag);
    let st = Command::new("sqlite3")
        .arg(&db)
        .arg(schema.join(";"))
        .status()
        .unwrap();
    assert!(st.success());
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let mut failures = Vec::new();
    for sql in corpus {
        if !conn.vm_eqp_compiles(sql) {
            failures.push(format!("--- {sql}\nVM does not produce its plan"));
            continue;
        }
        let want = oracle_eqp(&db, sql);
        let got = graphite_eqp(&conn, sql);
        if want != got {
            failures.push(format!(
                "--- {sql}\n=== sqlite3:\n{want}\n=== graphite:\n{got}\n"
            ));
        }
    }
    drop(conn);
    let _ = std::fs::remove_file(&db);
    assert!(
        failures.is_empty(),
        "{} of {} plans differ:\n{}",
        failures.len(),
        corpus.len(),
        failures.join("\n")
    );
}

/// `.mode quote` rendering of a value.
fn quote(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => {
            if r.fract() == 0.0 && r.abs() < 1e15 {
                format!("{r:.1}")
            } else {
                format!("{r}")
            }
        }
        Value::Text(t) => format!(
            "'{}'",
            String::from_utf8_lossy(t.as_bytes()).replace('\'', "''")
        ),
        Value::Blob(b) => {
            let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
            format!("x'{hex}'")
        }
    }
}

fn oracle_run(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".mode quote")
        .arg(db)
        .arg(sql)
        .output()
        .unwrap();
    if !out.status.success() || !out.stderr.is_empty() {
        return "error".into();
    }
    let s = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    if s.is_empty() { "ok".into() } else { s }
}

fn graphite_run(conn: &mut Connection, sql: &str) -> String {
    if sql.trim_start().to_ascii_lowercase().starts_with("select") {
        match conn.query(sql) {
            Ok(r) => {
                let s = r
                    .rows
                    .iter()
                    .map(|row| row.iter().map(quote).collect::<Vec<_>>().join(","))
                    .collect::<Vec<_>>()
                    .join("\n");
                if s.is_empty() { "ok".into() } else { s }
            }
            // The oracle reports only that the statement failed.
            Err(_) => "error".into(),
        }
    } else {
        match conn.execute(sql) {
            Ok(_) => "ok".into(),
            // The oracle reports only that the statement failed.
            Err(_) => "error".into(),
        }
    }
}

fn sorted(s: &str) -> Vec<&str> {
    let mut v: Vec<&str> = s.lines().collect();
    v.sort_unstable();
    v
}

#[test]
fn explain_matches_sqlite() {
    check_explain("explain", SCHEMA, CORPUS);
}

#[test]
fn eqp_matches_sqlite() {
    // `USE TEMP B-TREE FOR ORDER BY` is select.c's plan line, not the
    // planner's: leave the statements that sort to the select tests.
    // Likewise the aggregates' lines (select.c / the count(*) scan).
    const SORTS: &[&str] = &[
        "select z from t2 where abs(z) = 2 order by abs(z)",
        "select count(*) from t2 where abs(z) > 1",
        "select count(*) from w1",
        "select * from t4 where (a, b) in (select x, z from t2 order by 2)",
        "select * from w1 where (b, a) in (select x, z from t2) order by a",
        // The compound subquery's lines (select.c, multiSelect).
        "select * from (select * from t3 union all select * from t3) where m in (select x from t2)",
    ];
    let corpus: Vec<&str> = CORPUS
        .iter()
        .copied()
        .filter(|s| !SORTS.contains(s))
        .collect();
    check_eqp("eqp", SCHEMA, &corpus);
}

/// Tables dumped after every write.
const TABLES: &[&str] = &["t1", "t2", "w1", "w2", "w3", "t3", "t4"];

/// The rows the corpus runs on.
const SCRIPT: &[&str] = &[
    "insert into t1 values(1, 5, 'x', 3)",
    "insert into t1 values(2, null, 'q', 20)",
    "insert into t1 values(3, 4, 'q', 11)",
    "insert into t1 values(4, 7, 'x', 4)",
    "insert into t1 values(5, null, 'x', null)",
    "insert into t1 values(6, 5, 'r', 12)",
    "insert into t1 values(7, '5', 'x', 3)",
    "insert into t2 values(1, 'Abc', -3)",
    "insert into t2 values(2, 'a', 2)",
    "insert into t2 values(3, 'B', 3)",
    "insert into t2 values(4, null, 1)",
    "insert into t2 values(5, 'abc', 1)",
    "insert into t2 values(6, 'b', -2)",
    "insert into w1 values(1, 2, 3, 4)",
    "insert into w1 values(1, 3, 3, 4)",
    "insert into w1 values(1, 5, 1, 4)",
    "insert into w1 values(2, 2, 7, 1)",
    "insert into w1 values(3, 1, 3, 4)",
    "insert into w1 values(2, 9, null, 6)",
    "insert into w2 values('abc', 1)",
    "insert into w2 values('X', 2)",
    "insert into w2 values('c', 3)",
    "insert into w3 values(1, 3, 'a')",
    "insert into w3 values(5, -1, 'b')",
    "insert into w3 values(4, 3, 'c')",
    "insert into w3 values(9, 0, 'd')",
    "insert into t3 values(1, 4, 1)",
    "insert into t3 values(2, 5, 0)",
    "insert into t3 values(1, 2, 1)",
    "insert into t3 values(3, 6, 2)",
    "insert into t3 values(4, 4, 1)",
    "insert into t3 values(1, 1, 3)",
    "insert into t4 values(1, 4, 0)",
    "insert into t4 values(2, 5, 1)",
    "insert into t4 values(1, 1, 3)",
    "insert into t4 values(3, 6, 2)",
    "insert into t4 values(4, 4, 1)",
    "insert into t4 values(null, 4, 1)",
    "insert into t4 values(2, 2, 5)",
    "insert into t4 values(4, 1, 6)",
    "insert into t4 values(3, 3, null)",
];

fn graphite_dump(conn: &mut Connection) -> String {
    TABLES
        .iter()
        .map(|t| {
            format!(
                "{t}:\n{}",
                graphite_run(conn, &format!("select * from {t}"))
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn oracle_dump(db: &Path) -> String {
    TABLES
        .iter()
        .map(|t| format!("{t}:\n{}", oracle_run(db, &format!("select * from {t}"))))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn results_match_sqlite_and_legacy() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let (odb, vdb, ldb) = (tmpdb("oracle"), tmpdb("vm"), tmpdb("legacy"));
    let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
    let mut legacy = Connection::create(ldb.to_str().unwrap()).unwrap();
    vm.set_use_vm(true);
    legacy.set_use_vm(false);
    for ddl in SCHEMA {
        assert_eq!(oracle_run(&odb, ddl), "ok");
        vm.execute(ddl).unwrap();
        legacy.execute(ddl).unwrap();
    }
    let mut failures = Vec::new();
    let mut on_vm = 0;
    let mut check = |sql: &str, vm: &mut Connection, legacy: &mut Connection, must_vm: bool| {
        if vm.vm_compiles(sql) {
            on_vm += 1;
        } else if must_vm {
            failures.push(format!("--- {sql}\nVM does not compile it"));
        }
        let want = oracle_run(&odb, sql);
        let got = graphite_run(vm, sql);
        let got_legacy = graphite_run(legacy, sql);
        if want != got {
            failures.push(format!("--- {sql}\nsqlite3:\n{want}\nvm:\n{got}"));
        }
        if sorted(&got) != sorted(&got_legacy) {
            failures.push(format!("--- {sql}\nlegacy:\n{got_legacy}\nvm:\n{got}"));
        }
        if !sql.starts_with("select") {
            let (dv, dl, dor) = (graphite_dump(vm), graphite_dump(legacy), oracle_dump(&odb));
            if dv != dor || sorted(&dv) != sorted(&dl) {
                failures.push(format!(
                    "--- after {sql}\nsqlite3:\n{dor}\nvm:\n{dv}\nlegacy:\n{dl}"
                ));
            }
        }
    };
    for sql in SCRIPT {
        check(sql, &mut vm, &mut legacy, false);
    }
    // Queries first, then the writes (each followed by every query).
    let (reads, writes): (Vec<&str>, Vec<&str>) =
        CORPUS.iter().partition(|s| s.starts_with("select"));
    for sql in &reads {
        check(sql, &mut vm, &mut legacy, true);
    }
    for w in &writes {
        check(w, &mut vm, &mut legacy, true);
        for sql in &reads {
            check(sql, &mut vm, &mut legacy, true);
        }
    }
    drop(vm);
    let ic = oracle_run(&vdb, "pragma integrity_check");
    if ic != "'ok'" {
        failures.push(format!("integrity_check of the VM database: {ic}"));
    }
    for p in [&odb, &vdb, &ldb] {
        let _ = std::fs::remove_file(p);
    }
    assert!(
        failures.is_empty(),
        "{} failures ({on_vm} statements ran on the VM):\n{}",
        failures.len(),
        failures.join("\n")
    );
    eprintln!("{on_vm} statements ran on the VM");
}
