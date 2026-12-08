//! Parity gates for the rest of the WHERE planner of the SQLite-port VM
//! (`src/vm/planner`: LIKE/GLOB optimization, OR terms, IN seeks, RIGHT and
//! FULL JOIN, sqlite_stat1, index features and EXPLAIN QUERY PLAN):
//!
//! * `explain_matches_sqlite`: `EXPLAIN` of every corpus statement is
//!   byte-identical to the real `sqlite3` (3.55.0) listing, and every corpus
//!   statement compiles on the VM.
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

/// The schema of both gates.
const SCHEMA: &[&str] = &[
    "create table t1(a integer primary key, b, c text, d int)",
    "create index t1b on t1(b)",
    "create index t1cd on t1(c, d)",
    "create table t2(x int, y text collate nocase, z)",
    "create index t2y on t2(y)",
    "create table t3(p text, q blob, r)",
    "create index t3p on t3(p)",
    "create table t4(m int, n text)",
    "create index t4mn on t4(m desc, n)",
];

/// Statements whose `EXPLAIN` must match `sqlite3`.
const CORPUS: &[&str] = &[
    // LIKE / GLOB as plain filters.
    "select * from t1 where c like '%x'",
    "select * from t1 where b like 'a%'",
    "select * from t2 where z glob '*k'",
    "select * from t1 where c not like 'x%'",
    "select * from t1 where c like 'x%' escape '!'",
    // The LIKE / GLOB optimization (range scans over the index).
    "select * from t3 where p glob 'ab*'",
    "select * from t3 where p glob 'a*c'",
    "select p from t3 where p glob 'a?'",
    "select * from t3 where p glob 'abc'",
    "select * from t3 where p like 'ab%'",
    "select * from t2 where y like 'ab%'",
    "select * from t2 where y like 'a%' order by y desc",
    "select y from t2 where y like 'AB_'",
    "select * from t1 where c glob 'x*' and d > 1",
    "select * from t1 where c glob 'x[a-c]*'",
    "select * from t3 where p glob 'ab*' order by p desc",
    "select * from t3 where p glob '*'",
    "select * from t3 where p glob '1*'",
    "select * from t2 where y glob 'a*'",
    "select * from t1 where b like 'a%'",
    "select * from t1 where c like 'x%' escape 'x'",
    "select * from t3, t2 where t3.p glob 'a*' and t2.x = t3.r",
    // IN seeks.
    "select * from t1 where a in (1, 3, 5)",
    "select * from t1 where a in (5, 1) order by a desc",
    "select * from t1 where b in (2, 'abc', 7)",
    "select * from t1 where b in (2, 'abc') order by b desc",
    "select * from t1 where c in ('x', 'q') and d = 1",
    "select * from t1 where c = 'x' and d in (1, 2, 3)",
    "select * from t1 where c in ('x', 'xyz') and d in (1, 2)",
    "select * from t1 where c in ('x', 'q') and d > 1",
    "select * from t2 where y in ('abc', 'B')",
    "select * from t4 where m in (1, 2) order by m desc, n",
    "select * from t4 where m in (2, 3) and n = 'b'",
    "select * from t1, t2 where t2.x in (1, 2) and t1.a = t2.x",
    "select * from t2, t1 where t1.b in (t2.x, 7)",
    "select * from t1 where a in (2)",
    "select * from t1 where (c, d) = ('x', 1)",
    "select * from t1 where (c, d) > ('x', 0)",
    "select * from t1 where (c, d) <= ('xyz', 2) and c > 'a'",
    "select * from t4 where (m, n) > (1, 'a')",
    "select * from t1 where b in (1, null)",
    // OR-to-IN and multi-index OR.
    "select * from t1 where a = 1 or a = 5",
    "select * from t1 where b = 2 or b = 7 or b = 'abc'",
    "select * from t1 where b = 2 or c = 'x'",
    "select * from t1 where b = 2 or a = 6",
    "select * from t1 where (b = 2 or c = 'q') and d > 0",
    "select * from t1 where b = 2 or (c = 'xyz' and d = 2)",
    "select * from t1 where b > 5 or c < 'b'",
    "select c, d from t1 where c = 'x' or c = 'q' or d = 3",
    "select * from t2, t1 where t1.b = t2.x or t1.c = t2.z",
    "select * from t1, t2 where t2.x = t1.a and (t1.b = 1 or t1.c = 'x')",
    "select * from t1 where b = 2 or c = 'x' order by a",
    "select * from t1 where b like 'a%' or c = 'x'",
    "select * from t2 where y = 'abc' or x = 3",
    "select * from t2 left join t1 on t1.b = t2.x or t1.c = t2.z",
    "delete from t1 where b = 99 or c = 'zz'",
    "update t1 set d = d where b = 99 or c = 'zz'",
    // INDEXED BY / NOT INDEXED.
    "select * from t1 indexed by t1b where b = 2",
    "select * from t1 indexed by t1cd where c = 'x' and b = 2",
    "select * from t1 indexed by t1b where b > 1 order by b",
    "select * from t1 not indexed where b = 2",
    "select * from t1 not indexed where a = 3",
    "select * from t2, t1 indexed by t1b where t1.b = t2.x",
    "delete from t1 indexed by t1b where b = 99",
    "update t1 not indexed set d = d where c = 'zz'",
    // NULLS FIRST / LAST.
    "select * from t1 order by b nulls last",
    "select * from t1 order by b desc nulls first",
    "select b from t1 where b > 0 order by b nulls last",
    // RIGHT and FULL OUTER JOIN.
    "select * from t1 right join t2 on t1.b = t2.x",
    "select * from t2 right join t1 on t1.b = t2.x",
    "select t1.a, t2.y from t1 right join t2 on t1.a = t2.x where t2.z is not null",
    "select * from t1 full join t2 on t1.b = t2.x",
    "select * from t1 full outer join t2 on t1.a = t2.x and t2.z = 'k'",
    "select * from t3 right join t4 on t3.r = t4.m",
    "select * from t1 right join t2 on t1.b = t2.x where t1.c = 'x'",
    "select * from t1 full join t2 on t1.b = t2.x where t2.x > 1",
    "select * from t1 left join t2 on t1.b = t2.x right join t3 on t3.r = t1.d",
    "select * from t1, t2 right join t3 on t3.r = t2.x",
    "select * from t1 as x right join t1 as y using (b)",
    "select b, x.a from t1 as x right join t1 as y using (b, c)",
    "select b, t1.a from t1 right join t2 on t1.b = t2.x order by 1",
    // OR terms that are filters.
    "select * from t2 where x = 1 or z = 'a'",
    "select * from t3 where r = 1 or r = 2 and q is null",
];

/// A fresh temp database path.
fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-planner-{}-{tag}.db",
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

#[test]
fn explain_matches_sqlite() {
    check_explain("explain", SCHEMA, CORPUS);
}

/// A schema with `sqlite_stat1` statistics (`sqlite3AnalysisLoad`).
const STAT_SCHEMA: &[&str] = &[
    "create table s1(a integer primary key, b, c, d)",
    "create index s1bc on s1(b, c)",
    "create index s1d on s1(d)",
    "create table s2(x, y, z)",
    "create index s2xy on s2(x, y)",
    "create index s2z on s2(z)",
    "create table s3(p, q)",
    "create index s3p on s3(p)",
    "create table s4(e, f, g)",
    "create index s4ef on s4(e, f)",
    "create table s5(h, i)",
    "create index s5h on s5(h)",
    "create table s6(x, y)",
    "create table s7(k, c)",
    "create index s7k on s7(k)",
    "analyze",
    "insert into sqlite_stat1 values('s1', 's1bc', '100000 10 2')",
    "insert into sqlite_stat1 values('s1', 's1d', '100000 50000')",
    "insert into sqlite_stat1 values('s2', 's2xy', '5000 2500 3 sz=40')",
    "insert into sqlite_stat1 values('s2', 's2z', '5000 5 unordered')",
    "insert into sqlite_stat1 values('s3', null, '20')",
    "insert into sqlite_stat1 values('s4', 's4ef', '10000 5000 2')",
    "insert into sqlite_stat1 values('s5', 's5h', '1000000 2')",
    "insert into sqlite_stat1 values('s6', null, '1000000')",
    "insert into sqlite_stat1 values('s7', 's7k', '100 1')",
];

/// Statements planned with `sqlite_stat1`.
const STAT_CORPUS: &[&str] = &[
    "select * from s1 where b = 1",
    "select * from s1 where c = 1",
    "select * from s1 where d = 5",
    "select * from s1 where b = 1 and d = 5",
    "select * from s2 where y = 3",
    "select * from s2 where z > 3",
    "select * from s2 where z = 3",
    "select * from s3 where p = 1",
    "select * from s1, s3 where s1.d = s3.q",
    "select * from s3, s2 where s2.x = s3.p",
    "select * from s1 where c in (1, 2)",
    "select * from s1 where b in (1, 2, 3) and c = 4",
    // Skip-scan.
    "select * from s4 where f = 3",
    "select e, f from s4 where f = 3",
    "select * from s4 where f = 3 order by e desc",
    "select * from s4 where f > 3",
    "select * from s4 where f in (1, 2)",
    // Bloom filters.
    "select * from s4, s5 where s5.h = s4.g",
    "select * from s1, s5 where s5.h = s1.b and s1.d = 2",
    "select * from s5, s4 where s4.e = s5.i and s4.f = s5.h",
    "select * from s6, s7 where s7.k = s6.x and s7.c = 5",
    "select * from s6, s7 where s7.rowid = s6.x and s7.c = 5",
    "select s6.y from s6, s7 where s7.k = s6.x and s7.c = 5 and s6.y > 2",
    "select * from s6, s7, s3 where s7.k = s6.x and s7.c = 5 and s3.rowid = s6.y and s3.q = 1",
];

#[test]
fn stat1_explain_matches_sqlite() {
    check_explain("stat1", STAT_SCHEMA, STAT_CORPUS);
}

/// Rows for the `sqlite_stat1` schema (inserted by `sqlite3` before the
/// statistics, which then describe much larger tables).
const STAT_DATA: &[&str] = &[
    "with recursive n(i) as (select 1 union all select i + 1 from n where i < 60) \
     insert into s1 select i, i % 4, i % 7, i % 5 from n",
    "with recursive n(i) as (select 1 union all select i + 1 from n where i < 40) \
     insert into s2 select i % 6, i % 3, i from n",
    "insert into s3 values(1, 1), (2, 2), (3, 1), (null, 4)",
    "with recursive n(i) as (select 1 union all select i + 1 from n where i < 30) \
     insert into s4 select i % 2, i % 5, i from n",
    "with recursive n(i) as (select 1 union all select i + 1 from n where i < 30) \
     insert into s5 select i % 9, i % 2 from n",
    "with recursive n(i) as (select 1 union all select i + 1 from n where i < 30) \
     insert into s6 select i % 11, i % 4 from n",
    "with recursive n(i) as (select 1 union all select i + 1 from n where i < 20) \
     insert into s7 select i % 8, i % 6 from n",
];

/// The `sqlite_stat1` corpus runs on data: rows match `sqlite3` exactly
/// and the legacy engine as a multiset.
#[test]
fn stat1_results_match_sqlite_and_legacy() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb("stat1-results");
    let (ddl, stat): (Vec<&str>, Vec<&str>) =
        STAT_SCHEMA.iter().partition(|s| s.starts_with("create"));
    let script = [ddl.join(";"), STAT_DATA.join(";"), stat.join(";")].join(";");
    let st = Command::new("sqlite3")
        .arg(&db)
        .arg(script)
        .status()
        .unwrap();
    assert!(st.success());
    let mut vm = Connection::open(db.to_str().unwrap()).unwrap();
    vm.set_use_vm(true);
    let mut legacy = Connection::open(db.to_str().unwrap()).unwrap();
    legacy.set_use_vm(false);
    let mut failures = Vec::new();
    for sql in STAT_CORPUS {
        let want = oracle_run(&db, sql);
        let got = graphite_run(&mut vm, sql);
        let got_legacy = graphite_run(&mut legacy, sql);
        if want != got {
            failures.push(format!("--- {sql}\nsqlite3:\n{want}\nvm:\n{got}"));
        }
        if sorted(&got) != sorted(&got_legacy) {
            failures.push(format!("--- {sql}\nlegacy:\n{got_legacy}\nvm:\n{got}"));
        }
    }
    drop(vm);
    drop(legacy);
    let _ = std::fs::remove_file(&db);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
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

/// Statements whose `EXPLAIN QUERY PLAN` comes from the VM (on top of the
/// explain corpus, which must also match when the VM produces the plan).
const EQP_CORPUS: &[&str] = &[
    "select 1",
    "select * from t1",
    "select * from t1 where a = 3",
    "select * from t1 where a > 3 and a < 9",
    "select * from t1 where b = 2",
    "select c, d from t1 where c = 'x'",
    "select * from t1 where b = 2 or c = 'x'",
    "select * from t1 where b in (1, 2)",
    "select * from t1, t2 where t2.x = t1.a",
    "select * from t2 left join t1 on t1.b = t2.x",
    "select * from t2, t1 where t1.b = t2.x and t2.z = 'k'",
    "select * from t3 where p glob 'ab*'",
    "select * from t1 order by b",
    "delete from t1 where b = 2",
    "update t1 set d = 1 where c = 'x' and d > 2",
    "insert into t1 values(100, 1, 'a', 2)",
    "select * from t1 right join t2 on t1.b = t2.x",
    "select * from t1 full join t2 on t1.b = t2.x where t2.x > 1",
];

#[test]
fn eqp_matches_sqlite() {
    check_eqp("eqp", SCHEMA, EQP_CORPUS);
    if !sqlite3_available() {
        return;
    }
    // Every explain-corpus statement whose plan the VM produces matches.
    let db = tmpdb("eqp-all");
    let st = Command::new("sqlite3")
        .arg(&db)
        .arg(SCHEMA.join(";"))
        .status()
        .unwrap();
    assert!(st.success());
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let mut failures = Vec::new();
    let mut n = 0;
    for sql in CORPUS {
        if !conn.vm_eqp_compiles(sql) {
            continue;
        }
        n += 1;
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
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    eprintln!("{n} plans of the explain corpus came from the VM");
}

#[test]
fn stat1_eqp_matches_sqlite() {
    check_eqp("stat1-eqp", STAT_SCHEMA, STAT_CORPUS);
}

/// Tables dumped after every write.
const TABLES: &[&str] = &["t1", "t2", "t3", "t4"];

/// The result-parity script (writes use the planner through DELETE and
/// UPDATE).
const SCRIPT: &[&str] = &[
    "insert into t1 values(1, 2, 'x', 1)",
    "insert into t1 values(2, 'abc', 'xyz', 2)",
    "insert into t1 values(3, 'aBc', 'Xa', 3)",
    "insert into t1 values(4, 'b%', 'x_', null)",
    "insert into t1 values(5, null, 'q', 5)",
    "insert into t1 values(6, 7, 'kx', 6)",
    "insert into t1 values(7, x'61', 'a', 1)",
    "insert into t2 values(1, 'Abc', 'a')",
    "insert into t2 values(2, 'abd', 'kk')",
    "insert into t2 values(3, 'b', 'k')",
    "insert into t2 values(4, null, 'zk')",
    "insert into t2 values(5, 'ABZ', 1)",
    "insert into t3 values('abc', x'00', 1)",
    "insert into t3 values('abd', null, 2)",
    "insert into t3 values('a*c', x'01', 3)",
    "insert into t3 values('b', null, 2)",
    "insert into t3 values('Abc', null, 4)",
    "insert into t4 values(1, 'a')",
    "insert into t4 values(2, 'b')",
    "insert into t4 values(2, 'c')",
    "insert into t4 values(3, null)",
];

/// Writes run after the queries, then the queries run again.
const WRITES: &[&str] = &[
    "update t1 set d = d + 1 where b = 2 or c = 'kx'",
    "delete from t2 where x = 2 or z = 'zk'",
    "update t1 set d = 9 where c like 'x%'",
    "delete from t3 where p glob 'a*'",
];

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
            Err(e) => format!("error {e}"),
        }
    } else {
        match conn.execute(sql) {
            Ok(_) => "ok".into(),
            Err(e) => format!("error {e}"),
        }
    }
}

fn sorted(s: &str) -> Vec<&str> {
    let mut v: Vec<&str> = s.lines().collect();
    v.sort_unstable();
    v
}

fn graphite_dump(conn: &mut Connection) -> String {
    TABLES
        .iter()
        .map(|t| {
            format!(
                "{t}:\n{}",
                graphite_run(conn, &format!("select rowid, * from {t}"))
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn oracle_dump(db: &Path) -> String {
    TABLES
        .iter()
        .map(|t| {
            format!(
                "{t}:\n{}",
                oracle_run(db, &format!("select rowid, * from {t}"))
            )
        })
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
            if dv != dor || dv != dl {
                failures.push(format!(
                    "--- after {sql}\nsqlite3:\n{dor}\nvm:\n{dv}\nlegacy:\n{dl}"
                ));
            }
        }
    };
    for sql in SCRIPT {
        check(sql, &mut vm, &mut legacy, false);
    }
    for sql in CORPUS {
        check(sql, &mut vm, &mut legacy, true);
    }
    for sql in WRITES {
        check(sql, &mut vm, &mut legacy, true);
    }
    for sql in CORPUS {
        check(sql, &mut vm, &mut legacy, true);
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

/// ANALYZE re-plans: the prepared-program cache must not keep a program
/// planned with the old statistics. Without stats the query seeks `ta`
/// (rowid order); after ANALYZE it seeks `tb` (descending rowids). A direct
/// write to `sqlite_stat1` is, as in SQLite, not seen until the next ANALYZE.
#[test]
fn analyze_replans_cached_programs() {
    if !sqlite3_available() {
        return;
    }
    const SETUP: &[&str] = &[
        "create table t(a, b)",
        "create index ta on t(a)",
        "create index tb on t(b)",
        "with recursive c(i) as (select 1 union all select i+1 from c where i<200) \
         insert into t select case when i%50=0 then 2 else 1 end, 1000-i from c",
    ];
    const Q: &str = "select rowid from t where a=1 and b>990";
    const STEPS: &[&str] = &[
        "analyze",
        "delete from sqlite_stat1",
        "analyze sqlite_schema",
        "begin",
        "analyze",
        "commit",
    ];
    let mut conn = Connection::open_memory().unwrap();
    conn.set_use_vm(true);
    let mut script = String::new();
    for sql in SETUP {
        conn.execute(sql).unwrap();
        script.push_str(sql);
        script.push_str(";\n");
    }
    let mut graphite = Vec::new();
    let mut probe = |conn: &mut Connection, script: &mut String| {
        // Twice, so the second run comes from the program cache.
        graphite_run(conn, Q);
        graphite.push(graphite_run(conn, Q));
        graphite.push(graphite_eqp(conn, Q));
        script.push_str(&format!("{Q};\nexplain query plan {Q};\n"));
    };
    probe(&mut conn, &mut script);
    for step in STEPS {
        conn.execute(step).unwrap();
        script.push_str(step);
        script.push_str(";\n");
        probe(&mut conn, &mut script);
    }
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".explain off")
        .arg("-list")
        .arg(":memory:")
        .arg(&script)
        .output()
        .unwrap();
    let oracle = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    let mine = graphite.join("\n");
    assert_eq!(mine, oracle);
    assert!(conn.vm_compiles(Q));
}
