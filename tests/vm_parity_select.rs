//! Parity gates for SELECT processing on the SQLite-port VM (select.c):
//! ORDER BY through the sorter and the top-N index, LIMIT/OFFSET, DISTINCT,
//! and compound SELECTs (UNION ALL, and UNION/EXCEPT/INTERSECT by merge).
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
];

/// Statements whose bytecode must match.
const CORPUS: &[&str] = &[
    // ORDER BY through the sorter
    "select x, y from u order by z",
    "select * from u order by z",
    "select x as k, y from u order by k desc nulls last",
    "select x, y from u order by y asc nulls last",
    "select x from u order by y desc, z",
    "select x+1 from u order by x+1",
    "select x from u order by 'a'",
    "select x, z from u order by 2, 1",
    "select z, x from u order by 1 desc",
    "select x from u order by z collate nocase",
    "select m from v order by m",
    "select m, n from v order by 2 collate rtrim, 1",
    "select x from u where y > 2 order by z",
    "select c from t order by c",
    "select * from u order by x, y, z",
    // LIMIT / OFFSET
    "select x from u limit 3",
    "select x from u limit 0",
    "select x from u limit -1",
    "select x from u limit 2 offset 1",
    "select x from u limit 1, 2",
    "select x from u limit ?",
    "select x from u limit ? offset 2",
    "select 1 limit 5",
    "select x from u where z = 'q' limit 2",
    // top-N: ORDER BY + LIMIT
    "select x from u order by y desc, x limit 5 offset 2",
    "select x, y from u order by z limit 3",
    "select z from u order by z limit 10",
    "select * from u order by y limit ?",
    // DISTINCT
    "select distinct x from u",
    "select distinct x, z from u",
    "select distinct z from u where y > 0",
    "select distinct x from u limit 2 offset 1",
    "select distinct x, z from u order by z",
    "select distinct m from v",
    "select distinct 1",
    "select distinct 1, 2 limit 1",
    "select distinct 1, 2 order by 2",
    // ORDER BY / DISTINCT satisfied by the planner
    "select a, b from t order by a",
    "select a, b from t order by a desc",
    "select a from t order by a limit 2",
    "select b from t order by b",
    "select b from t order by b desc",
    "select b, a from t order by b, a",
    "select b, a from t order by b desc, a desc",
    "select b, a from t order by b, a desc",
    "select * from t order by b limit 3",
    "select * from t where b > 2 order by b",
    "select * from t where b > 2 order by b desc",
    "select * from t where a > 2 order by a desc",
    "select * from t where a between 2 and 5 order by a desc",
    "select * from t where b = 3 order by a",
    "select a from t where a = 3 order by b",
    "select distinct b from t",
    "select distinct a from t",
    "select distinct b, a from t",
    "select distinct p, q from w",
    "select p, q from w order by p, q",
    "select p from w order by p desc, q desc",
    "select q from w order by q",
    "select p, q from w where p = 'x' order by q",
    "select * from w order by p",
    "select b from t order by b collate nocase",
    "select t.a, u.x from t, u order by t.a",
    "select t.a, u.x from t join u on u.x = t.a order by t.a desc",
    "select t.b from t join u on u.x = t.a order by t.b",
    "select distinct t.b from t, u where u.x = t.a",
    "select b, c from t order by b desc, c limit 3",
    "select b, c from t order by b, c",
    "select p, r from w order by p, r desc",
    // constant rows
    "select 1 order by 1",
    "values(1, 2)",
    // compound SELECTs
    "select x from u union all select a from t",
    "select x from u union all select z from u union all select 1",
    "select 1 union all select 2 limit 1",
    "select x from u union all select y from u limit 3 offset 1",
    "select x from u union select z from u",
    "select x from u except select z from u",
    "select x from u intersect select z from u",
    "select x, y from u union select z, x from u",
    "select x from u union select z from u order by 1 desc",
    "select x from u union all select z from u order by 1",
    "select x, y from u union all select z, x from u order by 2, 1",
    "select x as k from u union select z from u order by k",
    "select x from u union select z from u limit 1",
    "select x from u union select z from u limit 3 offset 1",
    "select x from u union all select z from u order by 1 limit 2",
    "select m from v union select o from v",
    "select o from v union select m from v",
    "select x from u union select z from u union select y from u",
    "select x from u union all select z from u union select y from u",
    "select x from u union select z from u union all select y from u",
    "select x from u except select z from u intersect select y from u",
    "select 1 union select 2",
    "select 1 union all select 2 union all select 3 union all select 4 union all select 5 order by 1",
    "select 1 union select 2 union select 3 union select 4 union select 5",
    "select x from u union values(3)",
];

/// Queries whose results must match.
const QUERIES: &[&str] = &[
    "select x, y from u order by z",
    "select * from u order by z, x",
    "select x as k, y from u order by k desc nulls last",
    "select x, y from u order by y asc nulls last",
    "select x, y from u order by y desc nulls first",
    "select x from u order by y desc, z",
    "select x+1 from u order by x+1",
    "select x, z from u order by 2, 1",
    "select z, x from u order by 1 desc",
    "select x from u order by z collate nocase, x",
    "select m from v order by m",
    "select m, n from v order by 2 collate rtrim, 1",
    "select x from u where y > 2 order by z",
    "select c from t order by c",
    "select * from u order by x, y, z",
    "select x from u limit 3",
    "select x from u limit 0",
    "select x from u limit -1",
    "select x from u limit 2 offset 1",
    "select x from u limit 1, 2",
    "select x from u limit 5 offset 100",
    "select x from u limit -1 offset 3",
    "select x from u order by y desc, x limit 5 offset 2",
    "select x, y from u order by z limit 3",
    "select z from u order by z limit 10",
    "select z from u order by z limit 0",
    "select z from u order by z, x limit -1 offset 2",
    "select distinct x from u",
    "select distinct x, z from u",
    "select distinct z from u where y > 0",
    "select distinct x from u limit 2 offset 1",
    "select distinct x, z from u order by z, x",
    "select distinct m from v",
    "select distinct 1",
    "select a, b from t order by a",
    "select a, b from t order by a desc",
    "select a from t order by a limit 2",
    "select b from t order by b",
    "select b from t order by b desc",
    "select b, a from t order by b, a",
    "select b, a from t order by b desc, a desc",
    "select b, a from t order by b, a desc",
    "select * from t order by b limit 3",
    "select * from t where b > 2 order by b",
    "select * from t where b > 2 order by b desc",
    "select * from t where a > 2 order by a desc",
    "select * from t where a between 2 and 5 order by a desc",
    "select * from t where b = 3 order by a",
    "select a from t where a = 3 order by b",
    "select distinct b from t",
    "select distinct a from t",
    "select distinct b, a from t order by 2, 1",
    "select distinct p, q from w order by 2, 1",
    "select p, q from w order by p, q",
    "select p from w order by p desc, q desc",
    "select q from w order by q",
    "select p, q from w where p = 'x' order by q",
    "select * from w order by p",
    "select b from t order by b collate nocase, a",
    "select t.a, u.x from t, u order by t.a, u.x",
    "select t.a, u.x from t join u on u.x = t.a order by t.a desc",
    "select t.b from t join u on u.x = t.a order by t.b",
    "select distinct t.b from t, u where u.x = t.a",
    "select b, c from t order by b desc, c limit 3",
    "select b, c from t order by b, c",
    "select p, r from w order by p, r desc",
    "select 1 order by 1",
    "values(1, 2)",
    "select x from u union all select a from t",
    "select x from u union all select z from u union all select 1",
    "select 1 union all select 2 limit 1",
    "select x from u union all select y from u limit 3 offset 1",
    "select x from u union select z from u",
    "select x from u except select z from u",
    "select x from u intersect select z from u",
    "select x, y from u union select z, x from u",
    "select x from u union select z from u order by 1 desc",
    "select x from u union all select z from u order by 1",
    "select x, y from u union all select z, x from u order by 2, 1",
    "select x as k from u union select z from u order by k",
    "select x from u union select z from u limit 1",
    "select x from u union select z from u limit 3 offset 1",
    "select x from u union all select z from u order by 1 limit 2",
    "select m from v union select o from v",
    "select o from v union select m from v",
    "select x from u union select z from u union select y from u",
    "select x from u union all select z from u union select y from u",
    "select x from u union select z from u union all select y from u",
    "select x from u except select z from u intersect select y from u",
    "select 1 union select 2",
    "select 1 union all select 2 union all select 3 union all select 4 union all select 5 order by 1",
    "select 1 union select 2 union select 3 union select 4 union select 5",
    "select x from u union values(3)",
];

/// Rows loaded before the queries run.
const DATA: &[&str] = &[
    "insert into t values(1, 2, 'x'), (2, 5, 'y'), (3, 5, 'q'), (4, null, 'b'), (5, 'abc', null)",
    "insert into u values(1, 2, 'q'), (3, 2.5, 'q'), (4, 7, 'r'), (null, 3, 'a'), (2, null, 'B')",
    "insert into u values(3, 2.5, 'q'), (5, -1, x'00'), (1, 1, 1), (7, 7, 'r'), (null, null, null)",
    "insert into u values('q', 'x', 3), (4, 4, 4.0), (6, 0.5, 'b ')",
    "insert into v values('Abc', 1, 'abc'), ('abc', 'x ', 'ABC'), ('b', 'x', 'B'), (null, 2, 'b ')",
    "insert into w values('a', 1, x'00', 3), ('k', 5, null, '12'), ('x', 2, 1, 1), ('a', null, 2, 2), ('x', -4, 3, 3)",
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
        "graphite-vm-select-{}-{tag}.db",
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
        if !vm.vm_compiles(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
        }
        let want = oracle_run(&odb, sql);
        let (got_vm, err_vm) = graphite_query(&vm, sql);
        let (got_legacy, _) = graphite_query(&legacy, sql);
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
