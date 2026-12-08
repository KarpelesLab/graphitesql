//! Parity gates for aggregate queries on the SQLite-port VM (select.c's
//! aggregate paths): aggregate functions, GROUP BY (sorter- and
//! index-ordered), HAVING, the min/max and count(*) optimizations, DISTINCT
//! aggregates, FILTER and ORDER BY inside aggregates, and DISTINCT turned
//! into GROUP BY.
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
    "select count(*) from u",
    "select count(*) from t",
    "select count(*) from w",
    "select count(x) from u",
    "select sum(x), avg(y), total(z), min(x), max(y) from u",
    "select count(*), sum(x), max(y), z from u group by z having count(*)>1 order by 2",
    "select x, count(*) from u group by x",
    "select z, sum(x) from u group by z order by z",
    "select b, count(*) from t group by b",
    "select b, count(*) from t group by b order by b desc",
    "select a, count(*) from t group by a",
    "select max(b) from t",
    "select min(a) from t",
    "select max(a), min(a) from t",
    "select min(x) from u",
    "select max(x) from u where y > 2",
    "select count(distinct x) from u",
    "select count(distinct b) from t",
    "select z, count(distinct x) from u group by z",
    "select group_concat(z) from u",
    "select group_concat(z, '-') from u",
    "select group_concat(z order by x) from u",
    "select group_concat(z, ';' order by x desc, y) from u",
    "select count(*) filter (where x > 2) from u",
    "select sum(x) filter (where y < 3), count(*) from u group by z",
    "select x from u group by x having x > 2",
    "select x, y from u group by x, y having count(*) > 1",
    "select distinct x, z from u order by x, z",
    "select distinct x from u order by x",
    "select x as k, count(*) as n from u group by k having n > 1",
    "select x, max(y), z from u group by x",
    "select max(y), x from u",
    "select count(*) from u where x > 2",
    "select avg(x) from u group by z order by 1",
    "select 1 from u group by x",
    "select count(*) from u group by x limit 2",
    "select count(*), x from u group by x order by count(*) desc limit 2 offset 1",
    "select p, count(*) from w group by p",
    "select p, q, count(*) from w group by p, q",
    "select m, count(*) from v group by m",
    "select max(m) from v",
    "select min(m collate binary) from v",
    "select total(y) from u having total(y) > 1",
    "select count(*) from u having count(*) > 100",
    "select sum(a) from t where b = 5",
    "select upper(z), count(*) from u group by upper(z)",
    "select x+1, count(*) from u group by x+1",
    "select count(*), count(*) from u",
    "select sum(x)+1, sum(x)*2 from u",
    "select x, count(*) from u group by 1",
    "select length(group_concat(z)) from u",
    "select z from u group by z order by count(*)",
    "select z from u group by z order by sum(x) desc, z",
    "select z, count(*) c from u group by z order by c",
    "select count(*) from u group by z having max(y) > 1 and z > 'a'",
    "select x, y from u group by x having y > 1",
    "select sum(distinct x) from u",
    "select avg(distinct y), count(*) from u",
    "select count(*) from t not indexed",
    "select coalesce(max(x), 0) from u",
    "select max(x) + min(x) from u",
    "select count(*) from u where z in ('a','b')",
    "select z, count(*) from u where x > 1 group by z",
    "select b, sum(a) from t where b > 2 group by b",
    "select c, count(*) from t group by c collate nocase",
    "select z collate nocase, count(*) from u group by 1",
    "select m, count(*) from v group by m collate binary",
    "select x, count(*) from u group by x, x",
    "select x, count(*) from u group by x order by x desc",
    "select distinct z from u order by z",
    "select distinct b from t order by b",
    "select abs(sum(x)) from u group by z",
    "select sum(x) from u group by z having z = 'a' or count(*) > 2",
    "select x, total(y) from u group by x having x",
    "select max(x) filter (where z = 'a') from u",
    "select min(x) from u where y is not null",
    "select max(y) from u order by 1",
    "select count(*) from u limit 1 offset 1",
    "select group_concat(distinct z) from u",
    "select x, group_concat(y) from u group by x order by x",
    "select json_group_object(z, x) from u",
    "select count(*), x from u",
    // joins + GROUP BY + ORDER BY on an aggregate (ties keep sorter order)
    "select u.z, sum(t.a) as s from t join u on t.a = u.x group by u.z order by s desc",
    "select u.z, sum(t.a) as s from t join u on t.a = u.x group by u.z order by s desc, u.z",
    "select t.c, count(*) as n from t join u on t.a = u.x group by t.c order by n desc",
    "select t.c, count(*) from t join u on t.a = u.x group by t.c order by count(*), t.c desc",
    "select t.b, max(u.y) m from t, u where t.a = u.x group by t.b order by m",
    "select t.b, max(u.y) m from t left join u on t.a = u.x group by t.b order by m desc",
    "select u.x, group_concat(t.c) from u join t on t.a = u.x group by u.x order by 2",
    "select t.a, total(u.y) tt from t join u on u.x = t.a group by t.a having tt > 1 order by tt desc limit 2",
    "select count(*), u.z from t join u on t.a = u.x group by u.z order by 1 desc, 2",
    "select t.a, count(u.x) from t left join u on t.a = u.x group by t.a order by 2 desc, 1",
];

/// Queries whose results must match.
const QUERIES: &[&str] = &[
    "select count(*) from u",
    "select count(*) from t",
    "select count(*) from w",
    "select count(x), count(y), count(z) from u",
    "select sum(x), avg(y), total(z), min(x), max(y) from u",
    "select sum(x), avg(x), total(x) from u where x > 100",
    "select count(*), sum(x), max(y), z from u group by z having count(*)>1 order by 2",
    "select x, count(*) from u group by x",
    "select z, sum(x) from u group by z order by z",
    "select b, count(*) from t group by b",
    "select b, count(*) from t group by b order by b desc",
    "select a, count(*) from t group by a",
    "select max(b) from t",
    "select min(a), max(a) from t",
    "select min(x) from u",
    "select max(x) from u where y > 2",
    "select min(y), max(y), min(z), max(z) from u",
    "select count(distinct x) from u",
    "select count(distinct b) from t",
    "select z, count(distinct x) from u group by z order by z",
    "select group_concat(z) from u",
    "select group_concat(z, '-') from u",
    "select group_concat(z order by x) from u",
    "select group_concat(z, ';' order by x desc, y) from u",
    "select group_concat(distinct z order by z) from u",
    "select count(*) filter (where x > 2) from u",
    "select sum(x) filter (where y < 3), count(*) from u group by z order by z",
    "select x from u group by x having x > 2",
    "select x, y from u group by x, y having count(*) > 1",
    "select distinct x, z from u order by x, z",
    "select distinct x from u order by x",
    "select x as k, count(*) as n from u group by k having n > 1",
    "select x, max(y), z from u group by x",
    "select max(y), x from u",
    "select min(y), z from u",
    "select count(*) from u where x > 2",
    "select avg(x) from u group by z order by 1",
    "select 1 from u group by x",
    "select count(*) from u group by x limit 2",
    "select count(*), x from u group by x order by count(*) desc, x limit 2 offset 1",
    "select p, count(*) from w group by p",
    "select p, q, count(*) from w group by p, q",
    "select m, count(*) from v group by m",
    "select max(m), min(m) from v",
    "select min(m collate binary) from v",
    "select total(y) from u having total(y) > 1",
    "select count(*) from u having count(*) > 100",
    "select sum(a) from t where b = 5",
    "select upper(z), count(*) from u group by upper(z)",
    "select x+1, count(*) from u group by x+1",
    "select count(*), count(*) from u",
    "select sum(x)+1, sum(x)*2 from u",
    "select x, count(*) from u group by 1",
    "select length(group_concat(z)) from u",
    "select json_group_array(x) from u",
    "select json_group_object(z, x) from u where z is not null",
    "select z, json_group_array(y) from u group by z",
    "select median(y), percentile(y, 25), percentile_cont(y, 0.5), percentile_disc(y, 0.5) from u",
    "select sum(s), total(s), avg(s) from w",
    "select count(*) from u where 0",
    "select max(x), count(*) from u where 0",
    "select z, count(*) from u where 0 group by z",
    "select n, sum(n) from v group by n having sum(n) > 1",
    "select count(*), b from t group by b having b > 2",
    "select x, sum(y) from u group by x having x in (1,2,3) and sum(y) > 1",
    // joins + GROUP BY + ORDER BY on an aggregate (ties keep sorter order)
    "select u.z, sum(t.a) as s from t join u on t.a = u.x group by u.z order by s desc",
    "select u.z, sum(t.a) as s from t join u on t.a = u.x group by u.z order by s desc, u.z",
    "select t.c, count(*) as n from t join u on t.a = u.x group by t.c order by n desc",
    "select t.c, count(*) from t join u on t.a = u.x group by t.c order by count(*), t.c desc",
    "select t.b, max(u.y) m from t, u where t.a = u.x group by t.b order by m",
    "select t.b, max(u.y) m from t left join u on t.a = u.x group by t.b order by m desc",
    "select u.x, group_concat(t.c) from u join t on t.a = u.x group by u.x order by 2",
    "select t.a, total(u.y) tt from t join u on u.x = t.a group by t.a having tt > 1 order by tt desc limit 2",
    "select count(*), u.z from t join u on t.a = u.x group by u.z order by 1 desc, 2",
    "select t.a, count(u.x) from t left join u on t.a = u.x group by t.a order by 2 desc, 1",
];

/// Rows loaded before the queries run.
const DATA: &[&str] = &[
    "insert into t(a,b,c) values (1,5,'one'),(2,3,'two'),(3,NULL,'three'),(4,5,'four'),(5,'x','five'),(6,2.5,NULL)",
    "insert into u values (1,1.5,'a'),(2,2.5,'b'),(2,3.5,'a'),(3,NULL,'c'),(NULL,4.0,'b'),(5,0.5,NULL),(2,2.5,'a'),(7,-1,'A')",
    "insert into w values ('p',1,x'01',1),('q',2,NULL,'2.5'),('p',3,x'0203',NULL),('Q',NULL,NULL,7)",
    "insert into v values ('Abc',1,'x'),('abc',2,'y'),('b',NULL,'z'),('B',3,NULL),(NULL,4,'w')",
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
    p.push(format!("graphite-vm-agg-{}-{tag}.db", std::process::id()));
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
