//! Parity gates for subqueries, views and CTEs on the SQLite-port VM
//! (select.c `selectExpander` / `resolveFromTermToCte`, expr.c
//! `sqlite3CodeSubselect` / `sqlite3CodeRhsOfIN`, resolve.c correlation).
//!
//! * `explain_matches_sqlite`: `EXPLAIN` of every corpus statement must be
//!   byte-identical to the `sqlite3` 3.55.0 oracle, and the statement must
//!   compile on the VM.
//! * `results_match_sqlite`: every query of the script runs on the VM (forced
//!   on, and it must compile there), on graphite's legacy executor and on the
//!   oracle; the VM's rows must equal the oracle's, row order included.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The schema both tests run against.
const SCHEMA: &[&str] = &[
    "create table t(a integer primary key, b, c text)",
    "create index tb on t(b)",
    "create table u(x int, y real, z)",
    "create table w(p text not null, q int unique, r blob, s numeric default 7)",
    "create index wpq on w(p, q)",
    "create table v(m text collate nocase, n, o text)",
    "create view vw as select x, y from u where x > 1",
    "create view vt(k, val) as select a, c from t",
];

/// Statements whose bytecode must match.
const CORPUS: &[&str] = &[
    // scalar subqueries
    "select (select 1)",
    "select (select x from u)",
    "select a, (select max(1, 2)) from t",
    "select a from t where b = (select x from u)",
    "select a, (select x from u where x = a) from t",
    "select (select y from u where x = t.b limit 1) from t",
    "select (select x from u limit 2 offset 1)",
    "select (select x from u union all select a from t)",
    "select (select z from u order by y) from t",
    // EXISTS
    "select exists (select 1 from u)",
    "select a, exists (select 1 from u where x = a) from t",
    "select a from t where not exists (select 1 from u where x = a)",
    // IN (SELECT)
    "select a from t where b not in (select x from u)",
    "select x from u where x in (select b from t)",
    "select a, b in (select x from u) from t",
    "select a, b not in (select x from u) from t",
    "select a from t where b in (select x from u where x = a)",
    "select a from t where c in (select m from v)",
    "select x from u where z in (select c from t)",
    "select x from u where x in (select x from u where y > 2)",
    "select x from u where x not in (select b from t)",
    "select x from u where z in (select m from v)",
    "select x from u where x in (select b from t) and z in (select c from t)",
    "select x from u where x in (select a from t union select b from t)",
    "select x in (select b from t), x in (select b from t) from u",
    "select x from u where y in (select b from t)",
    "select x from u where z not in (select o from v where n > 1)",
    // FROM-clause subqueries: flattening, co-routines, materialization
    "select * from (select x, y from u)",
    "select a from (select a, b from t where b > 1) where a < 5",
    "select * from (select x from u limit 3)",
    "select * from (select x from u order by y limit 3)",
    "select * from t, (select x from u limit 2)",
    "select * from t left join (select x, y from u) s on s.x = t.a",
    "select * from (select x, y from u union all select a, b from t)",
    "select * from t, (select distinct x from u) s where s.x = t.b",
    "select x from (select x from u order by y) order by x",
    "select * from (select x from u where y > 1) as s join t on t.a = s.x",
    "select s.x, t.c from t join (select x, z from u where z is not null) s on s.x = t.a where t.b > 0",
    "select * from (select x from u) where x in (select b from t)",
    "select * from (select x+1 as k from u) where k > 2 order by k",
    "select k from (select x as k, y from u order by y limit 3) order by k",
    "select * from (select 1 as one, 'a' as two)",
    "select * from (select x from u) a left join (select a from t) b on a.x = b.a",
    "select * from t where exists (select 1 from (select x from u) s where s.x = t.a)",
    "select * from (select distinct z from u)",
    "select x, y from (select * from u where x > 0) where y < 3",
    "select m from (select m, n from v) where m = 'ONE'",
    // views
    "select * from vw",
    "select x from vw where y > 2",
    "select * from vw join t on t.a = vw.x",
    "select * from t, vw",
    "select * from vw a, vw b where a.x = b.x",
    "select k, val from vt where k > 2",
    // CTEs
    "with c as (select a, b from t where b > 1) select * from c where a < 4",
    "with c as not materialized (select x from u) select * from c, c as d where c.x = d.x",
    "with c as (select x from u limit 2) select * from c, t where t.a = c.x",
    "with c as materialized (select x from u) select * from c",
    "with c(p, q) as (select a, c from t) select q from c where p = 2",
    "with c as (select x from u), d as (select x from c where x > 1) select * from d",
    "with t as (select 5 as a) select a from t",
    "select (with c as (select b from t) select max(1, 2) from c limit 1)",
    // recursive CTEs
    "with c(n) as (select 1 union all select n+1 from c where n < 5) select * from c",
    "with recursive c(n) as (select 1 union select n+1 from c where n < 5) select n from c",
    "with c(n) as (select 1 union all select n+1 from c order by 1 limit 10) select * from c",
    "with recursive c(n) as (select 1 union all select n+1 from c limit 4 offset 1) select n from c",
    "with recursive c(n, m) as (select a, b from t union all select n+1, m from c where n < 10) select * from c, u where u.x = c.n",
    "with recursive c(n) as (values(1) union all select n+1 from c where n<3 union all select n+10 from c where n<3) select * from c",
    "with recursive c(n) as (select 1 union all select n+1 from c where n < 3), d(m) as (select n*2 from c) select * from d",
    "with recursive fib(a, b) as (select 0, 1 union all select b, a+b from fib where b < 100) select a from fib",
    // INSERT … SELECT
    "insert into u select a, b, c from t",
    "insert into u(x) select b from t where a > 2",
    "insert into t select * from t",
    "insert into t(b, c) select x, z from u order by y limit 2",
    "insert into u select * from u",
    "with c as (select a from t) insert into u(x) select a from c",
    "insert into u select x+1, y, z from (select * from u) where x > 0",
    "insert into t(a, b) select x, y from u union all select 10, 20",
    // subquery ORDER BY satisfying the outer ORDER BY
    "select * from (select x, y from u order by x limit 5) order by x",
    "select * from (select a, b from t order by b limit 5) order by b",
    "select * from (select x from u order by x limit 5) order by x desc",
    // EXISTS-to-JOIN
    "select a from t where exists (select 1 from u where x = a)",
    "select a from t where exists (select 1 from u)",
    "select a from t where b > 1 and exists (select 1 from u where x = t.a and y > 2)",
    "select * from u where exists (select 1 from t where t.b = u.x) and exists (select 1 from t where t.a = u.x)",
    "select * from t where exists (select * from t as t2 where t2.b = t.a)",
    // IN (SELECT) driving an index / rowid loop
    "select * from t where a in (select rowid from u)",
    "select * from t where a in (select x from u)",
    "select * from t where a in (select x from u where y > 1) and b > 2",
    "select * from t where b in (select x from u) order by b",
    "select * from t where a in (select x from u order by x limit 3)",
    "select * from t where a in (select distinct x from u)",
    "select * from t, u where t.a in (select x from u where u.y = t.b)",
    // aggregates over subqueries, subqueries in aggregate queries
    "select count(*) from (select x from u limit 3)",
    "select count(*) from (select distinct x from u)",
    "select max(x) from vw",
    "select x, count(*) from vw group by x",
    "select sum(n) from (select a as n from t order by b limit 2)",
    "with c as (select a, b from t) select b, max(a) from c group by b",
    "select count(*), (select max(x) from u) from t",
    "select b, (select count(*) from u where x = t.b) from t group by b",
    "select b, count(*) from t group by b having count(*) > (select count(*) from u)",
    "select a, sum(b) from t where a in (select x from u) group by a",
    "select sum((select count(*) from u where x = t.a)) from t",
    "select b from t group by b having exists (select 1 from u where x = t.b)",
];

/// Queries whose results must match.
const QUERIES: &[&str] = &[
    "select (select 1)",
    "select (select x from u)",
    "select a, (select x from u where x = a) from t",
    "select (select y from u where x = t.b limit 1) from t",
    "select (select x from u limit 2 offset 1)",
    "select (select x from u union all select a from t)",
    "select exists (select 1 from u)",
    "select a, exists (select 1 from u where x = a) from t",
    "select a from t where not exists (select 1 from u where x = a)",
    "select a from t where b not in (select x from u)",
    "select a from t where b not in (select z from u)",
    "select x from u where x in (select b from t)",
    "select a, b in (select x from u) from t",
    "select a, b not in (select x from u) from t",
    "select a, b not in (select z from u) from t",
    "select a from t where b in (select x from u where x = a)",
    "select a from t where c in (select m from v)",
    "select x from u where z in (select c from t)",
    "select x from u where x in (select x from u where y > 2)",
    "select x from u where x not in (select b from t)",
    "select x from u where z in (select m from v)",
    "select x from u where x in (select b from t) and z in (select c from t)",
    "select x from u where x in (select a from t union select b from t)",
    "select x in (select b from t), x in (select b from t) from u",
    "select x from u where y in (select b from t)",
    "select x from u where z not in (select o from v where n > 1)",
    // FROM-clause subqueries: flattening, co-routines, materialization
    "select * from (select x, y from u)",
    "select a from (select a, b from t where b > 1) where a < 5",
    "select * from (select x from u limit 3)",
    "select * from (select x from u order by y limit 3)",
    "select * from t, (select x from u limit 2)",
    "select * from t left join (select x, y from u) s on s.x = t.a",
    "select * from (select x, y from u union all select a, b from t)",
    "select * from t, (select distinct x from u) s where s.x = t.b",
    "select x from (select x from u order by y) order by x",
    "select * from (select x from u where y > 1) as s join t on t.a = s.x",
    "select s.x, t.c from t join (select x, z from u where z is not null) s on s.x = t.a where t.b > 0",
    "select * from (select x from u) where x in (select b from t)",
    "select * from (select x+1 as k from u) where k > 2 order by k",
    "select k from (select x as k, y from u order by y limit 3) order by k",
    "select * from (select 1 as one, 'a' as two)",
    "select * from (select x from u) a left join (select a from t) b on a.x = b.a",
    "select * from t where exists (select 1 from (select x from u) s where s.x = t.a)",
    "select * from (select distinct z from u)",
    "select x, y from (select * from u where x > 0) where y < 3",
    "select m from (select m, n from v) where m = 'ONE'",
    // views
    "select * from vw",
    "select x from vw where y > 2",
    "select * from vw join t on t.a = vw.x",
    "select * from t, vw",
    "select * from vw a, vw b where a.x = b.x",
    "select k, val from vt where k > 2",
    // CTEs
    "with c as (select a, b from t where b > 1) select * from c where a < 4",
    "with c as not materialized (select x from u) select * from c, c as d where c.x = d.x",
    "with c as (select x from u limit 2) select * from c, t where t.a = c.x",
    "with c as materialized (select x from u) select * from c",
    "with c(p, q) as (select a, c from t) select q from c where p = 2",
    "with c as (select x from u), d as (select x from c where x > 1) select * from d",
    "with t as (select 5 as a) select a from t",
    "select (with c as (select b from t) select max(1, 2) from c limit 1)",
    // recursive CTEs
    "with c(n) as (select 1 union all select n+1 from c where n < 5) select * from c",
    "with recursive c(n) as (select 1 union select n+1 from c where n < 5) select n from c",
    "with c(n) as (select 1 union all select n+1 from c order by 1 limit 10) select * from c",
    "with recursive c(n) as (select 1 union all select n+1 from c limit 4 offset 1) select n from c",
    "with recursive c(n, m) as (select a, b from t union all select n+1, m from c where n < 10) select * from c, u where u.x = c.n",
    "with recursive c(n) as (values(1) union all select n+1 from c where n<3 union all select n+10 from c where n<3) select * from c",
    "with recursive c(n) as (select 1 union all select n+1 from c where n < 3), d(m) as (select n*2 from c) select * from d",
    "with recursive fib(a, b) as (select 0, 1 union all select b, a+b from fib where b < 100) select a from fib",
    // errors
    "with c(n) as (select n from c) select * from c",
    "with recursive c(n) as (select 1 union all select c.n from c, c as d) select * from c",
    "with c(a,b) as (select 1) select * from c",
    "select (select x, y from u)",
    "select * from nosuch_view",
    "select * from (select x, y from u order by x limit 5) order by x",
    "select * from (select a, b from t order by b limit 5) order by b",
    "select * from (select x from u order by x limit 5) order by x desc",
    // EXISTS-to-JOIN
    "select a from t where exists (select 1 from u where x = a)",
    "select a from t where exists (select 1 from u)",
    "select a from t where b > 1 and exists (select 1 from u where x = t.a and y > 2)",
    "select * from u where exists (select 1 from t where t.b = u.x) and exists (select 1 from t where t.a = u.x)",
    "select * from t where exists (select * from t as t2 where t2.b = t.a)",
    // IN (SELECT) driving an index / rowid loop
    "select * from t where a in (select rowid from u)",
    "select * from t where a in (select x from u)",
    "select * from t where a in (select x from u where y > 1) and b > 2",
    "select * from t where b in (select x from u) order by b",
    "select * from t where a in (select x from u order by x limit 3)",
    "select * from t where a in (select distinct x from u)",
    "select * from t, u where t.a in (select x from u where u.y = t.b)",
    // aggregates over subqueries, subqueries in aggregate queries
    "select count(*) from (select x from u limit 3)",
    "select count(*) from (select distinct x from u)",
    "select max(x) from vw",
    "select x, count(*) from vw group by x",
    "select sum(n) from (select a as n from t order by b limit 2)",
    "with c as (select a, b from t) select b, max(a) from c group by b",
    "select count(*), (select max(x) from u) from t",
    "select b, (select count(*) from u where x = t.b) from t group by b",
    "select b, count(*) from t group by b having count(*) > (select count(*) from u)",
    "select a, sum(b) from t where a in (select x from u) group by a",
    "select sum((select count(*) from u where x = t.a)) from t",
    "select b from t group by b having exists (select 1 from u where x = t.b)",
    // INSERT … SELECT (writes: checked by the dump and integrity_check)
    "insert into u select a, b, c from t",
    "insert into u(x) select b from t where a > 2",
    "insert into t(b, c) select x, z from u order by y limit 2",
    "insert into u select * from u where x > 1",
    "with c as (select a from t) insert into u(x) select a from c",
    "insert into u select x+1, y, z from (select * from u) where x > 0",
    "insert into t(b) select x from u union all select 20",
    "insert into t select * from t",
];

/// Rows loaded before the queries run.
const DATA: &[&str] = &[
    "insert into t values (1, 1, 'one'), (2, 2, 'Two'), (3, 3, 'x'), (4, null, null), (5, 2.5, 'ONE')",
    "insert into u values (1, 1.5, 'one'), (2, 2.5, 'x'), (2, 3.5, null), (3, null, 'y'), (null, 4.5, 2)",
    "insert into v values ('one', 1, 'a'), ('X', 2, 'b'), ('two', 3, 'c')",
    "insert into w values ('k', 3, x'01', 1), ('k', 4, null, 2), ('a', 5, x'02', 3)",
];

/// Tables dumped after the run (the VM writes nothing here, but the check
/// costs nothing either).
const TABLES: &[&str] = &["t", "u", "v", "w"];

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-subquery-{}-{tag}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&p);
    p
}

fn create_db(path: &Path) {
    let st = Command::new("sqlite3")
        .arg(path)
        .arg(SCHEMA.join(";\n"))
        .status()
        .unwrap();
    assert!(st.success());
}

fn oracle(db: &Path, sql: &str) -> String {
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

fn graphite(db: &Path, sql: &str) -> String {
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let r = match conn.query(&format!("EXPLAIN {sql}")) {
        Ok(r) => r,
        Err(e) => return format!("error: {e}"),
    };
    let field = |v: &Value| match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => r.to_string(),
        Value::Text(t) => String::from_utf8_lossy(t.as_bytes()).into_owned(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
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

/// Outcome of a statement: rows (queries) or `ok`, or `error`.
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

fn graphite_query(conn: &Connection, sql: &str) -> (String, Option<(i32, String)>) {
    match conn.query(sql) {
        Ok(r) => {
            let s = r
                .rows
                .iter()
                .map(|row| row.iter().map(quote).collect::<Vec<_>>().join(","))
                .collect::<Vec<_>>()
                .join("\n");
            (if s.is_empty() { "ok".into() } else { s }, None)
        }
        Err(e) => ("error".into(), Some((e.extended_code(), e.to_string()))),
    }
}

/// A query, or a write statement (`ok` on success, like the CLI).
fn graphite_stmt(conn: &mut Connection, sql: &str) -> (String, Option<(i32, String)>) {
    if !sql.to_ascii_lowercase().contains("insert ") {
        return graphite_query(conn, sql);
    }
    match conn.execute(sql) {
        Ok(_) => ("ok".into(), None),
        Err(e) => ("error".into(), Some((e.extended_code(), e.to_string()))),
    }
}

fn graphite_dump(conn: &Connection) -> String {
    TABLES
        .iter()
        .map(|t| {
            let (rows, _) = graphite_query(conn, &format!("select rowid, * from {t}"));
            let rows = if rows == "ok" { String::new() } else { rows };
            format!("{t}:\n{rows}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn oracle_dump(db: &Path) -> String {
    TABLES
        .iter()
        .map(|t| {
            let rows = oracle_run(db, &format!("select rowid, * from {t}"));
            let rows = if rows == "ok" { String::new() } else { rows };
            format!("{t}:\n{rows}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn explain_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb("corpus");
    create_db(&db);
    let mut failures = Vec::new();
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    for sql in CORPUS {
        if !conn.vm_compiles(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
            continue;
        }
        let want = oracle(&db, sql);
        let got = graphite(&db, sql);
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
        CORPUS.len(),
        failures.join("\n")
    );
}

#[test]
fn results_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let (odb, vdb, ldb) = (tmpdb("oracle"), tmpdb("vm"), tmpdb("legacy"));
    let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
    let mut legacy = Connection::create(ldb.to_str().unwrap()).unwrap();
    vm.set_use_vm(true);
    legacy.set_use_vm(false);
    for sql in SCHEMA.iter().chain(DATA) {
        assert_eq!(oracle_run(&odb, sql), "ok", "{sql}");
        vm.execute(sql).unwrap();
        legacy.execute(sql).unwrap();
    }
    let mut failures = Vec::new();
    let mut legacy_diffs = 0;
    for sql in QUERIES {
        let want = oracle_run(&odb, sql);
        // A statement in error does not compile anywhere.
        if want != "error" && !vm.vm_compiles(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
        }
        let (got_vm, err_vm) = graphite_stmt(&mut vm, sql);
        let (got_legacy, _) = graphite_stmt(&mut legacy, sql);
        if want != got_vm {
            failures.push(format!(
                "--- {sql}\nsqlite3: {want}\nvm:      {got_vm} {err_vm:?}"
            ));
        }
        if got_legacy != want {
            // The legacy engine is being retired: its divergences are
            // reported, not enforced.
            legacy_diffs += 1;
            eprintln!("legacy differs from sqlite3 on: {sql}");
        }
    }
    let (dv, dor) = (graphite_dump(&vm), oracle_dump(&odb));
    if dv != dor {
        failures.push(format!("table contents:\nsqlite3:\n{dor}\nvm:\n{dv}"));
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
        "{} failures of {} queries:\n{}",
        failures.len(),
        QUERIES.len(),
        failures.join("\n")
    );
    eprintln!(
        "{} queries match sqlite3 on the VM ({legacy_diffs} legacy divergences)",
        QUERIES.len()
    );
}

/// Statements whose `EXPLAIN QUERY PLAN` must come from the VM and match.
const EQP_CORPUS: &[&str] = &[
    "select a, (select x from u where x = a) from t",
    "select * from t where b in (select x from u)",
    "select * from t where a in (select x from u)",
    "select * from t where a in (select rowid from u)",
    "select a from t where exists (select 1 from u where x = a)",
    "select a from t where not exists (select 1 from u where x = a)",
    "select * from (select x from u limit 2), t",
    "select * from vw",
    "select * from t, vw where t.a = vw.x",
    "select * from (select x, y from u where x > 1 limit 3) s left join t on t.a = s.x",
    "select * from t where b not in (select x from u where x = t.a)",
    "select (select 1), exists (select 1 from u)",
    "select * from u where x in (select b from t)",
    "select * from t where a in (select x from u where y > 1) and b > 2",
    "select * from (select a, b from t order by b limit 5) order by b",
];

#[test]
fn eqp_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb("eqp");
    create_db(&db);
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let mut failures = Vec::new();
    for sql in EQP_CORPUS {
        if !conn.vm_eqp_compiles(sql) {
            failures.push(format!("--- {sql}\nVM does not produce its plan"));
            continue;
        }
        let out = Command::new("sqlite3")
            .arg("-cmd")
            .arg(".explain off")
            .arg("-list")
            .arg(&db)
            .arg(format!("EXPLAIN QUERY PLAN {sql}"))
            .output()
            .unwrap();
        let want = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
        let got = match conn.query(&format!("EXPLAIN QUERY PLAN {sql}")) {
            Ok(r) => r
                .rows
                .iter()
                .map(|row| row.iter().map(field).collect::<Vec<_>>().join("|"))
                .collect::<Vec<_>>()
                .join("\n"),
            Err(e) => format!("error: {e}"),
        };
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
        EQP_CORPUS.len(),
        failures.join("\n")
    );
}

/// One `EXPLAIN QUERY PLAN` field as the CLI's list mode prints it.
fn field(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => r.to_string(),
        Value::Text(t) => String::from_utf8_lossy(t.as_bytes()).into_owned(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}
