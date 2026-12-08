//! Parity gates for the remaining SELECT / subquery shapes on the
//! SQLite-port VM: multi-row VALUES (insert.c `sqlite3MultiValues`, the
//! co-routine and the `UNION ALL` methods), WITH on UPDATE / DELETE /
//! INSERT, compound-subquery flattening (select.c `flattenSubquery`),
//! vector comparisons with subqueries, `countOfView` and aggregates of an
//! outer query referenced from a subquery (resolve.c / `pAggInfo`).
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
    "create table v(m text collate nocase, n, o text)",
    "create table s(p)",
    "create view vw as select x, y from u where x > 1",
    "create view vv as values (1, 'a'), (2, 'b')",
    "create view vu(k) as select x from u union all select a from t",
    "create trigger tv after insert on v begin insert into s values (new.n), (new.n + 1), (random() * 0); end",
];

/// Statements whose bytecode must match.
const CORPUS: &[&str] = &[
    // aggregates of an outer query inside a subquery (resolve.c pNC2 /
    // op2, expr.c analyzeAggregate at walkerDepth > 0)
    "select (select count(t.a) from s) from t",
    "select (select count(a) from s) from t",
    "select (select max(t.b) + p from s) from t",
    "select b, (select sum(t.a) from s) from t group by b",
    "select (select max(t.a) from s where p = t.b) from t",
    "select (select max(t.a) from s) from t",
    "select count(*), (select count(t.a) + count(*) from s) from t",
    "select (select (select count(t.a) from u limit 1) from s) from t",
    "select (select x from (select count(t.a) as x from s)) from t",
    "select b from t group by b having (select count(t.a) from s) > 1",
    "select (select count(t.a) from s), count(*) from t",
    "select (select group_concat(t.c, '-') from s) from t",
    "select (select count(distinct t.b) from s) from t",
    "select x, (select sum(u.y) from s) from u group by x order by 2",
    // multi-row VALUES (insert.c sqlite3MultiValues: co-routine and
    // UNION ALL methods; select.c multiSelectValues)
    "values (1, 2), (3, 4)",
    "select * from (values (1, 2), (3, 4))",
    "values (1), (2), (3)",
    "select column1+1 from (values (1, 2), (3, 4)) where column2 > 2 order by 1",
    "values (1,2),(random(),3),(4,5),(6,7)",
    "values (abs(-1), 2), (abs(3), 4)",
    "select * from t where a in (values (1), (2))",
    "select * from t where a in (values (1), (a))",
    "values (1 collate nocase), (2)",
    "values (cast(1 as text)), (2)",
    "values (1), (cast(2 as text))",
    "select * from (values (1), (2)) union all values (3), (4)",
    "values (1), (2) union all select 3",
    "values (1), (2) union select a from t",
    "select a from t union all values (1), (2)",
    "values (1), (2) union all values (3), (4)",
    "select * from (values (1, 'a'), (2, 'b')) as v where column1 > 1",
    "select * from t, (values (1), (2)) v where v.column1 = t.a",
    "select * from t join (values (1), (2)) on column1 = a",
    "select count(*) from (values (1), (2), (3))",
    "select max(column1) from (values (1), (2), (3))",
    "values (true), (false)",
    "values (?), (2)",
    "select * from (values (1), (2)) order by 1 desc",
    "with c as (values (1), (2)) select * from c",
    "select * from vv",
    "select (values (1), (2))",
    "select exists (values (1), (2))",
    "values ((select 1)), (2)",
    "values (1), (null), (x'00'), ('a'), (1.5)",
    "select typeof(column1) from (values (1), ('2'), (3.0))",
    "insert into s values (1), (2), (3)",
    "insert into s values (1), ((select 2)), (3)",
    "insert into s select * from (values (1), (2))",
    "insert into s values (cast(1 as text)), (2)",
    "insert into s values (1), (random()), (3), (4)",
    "insert into u values (1, 2, 3), (4, 5, 6)",
    "insert into u select * from (values (1, 2, 3)) union all values (1,2,3), (4,5,6)",
    "with c as (select 1 as k) insert into s values (1)",
    "with c as (select 1 as k) insert into s values (1), (2)",
    "with c as (select 1 as k) insert into s values ((select k from c)), (2)",
    "insert into s values (1), (2) returning p",
    "insert into t values (10, 1, 'a'), (11, 2, 'b') on conflict(a) do nothing",
    "insert into s select column1 from (values (1), (2)) where column1 > 1",
    "insert into s values ((select max(a) from t)), ((select min(a) from t))",
    "insert into v values ('k', 1, 'o'), ('l', 2, 'p')",
    // compound-subquery flattening (select.c flattenSubquery) and
    // countOfViewOptimization
    "select * from (select x from u union all select a from t) where x > 1",
    "select x from (select x from u union all select a from t) order by 1",
    "select count(*) from (select x from u union all select a from t)",
    "select count(*) from (select x from u union all select a from t union all select p from s)",
    "select * from t, (select x from u union all select a from t) s where s.x = t.a order by 1",
    "select x+1 from (select x from u union all select a from t union all select 7) where x <> 2",
    "select a, s.x from t left join (select x from u union all select p from s) s on s.x = t.a",
    "select * from (select x, z from u union all select a, c from t) where x = 2 limit 3",
    "select sum(x) from (select x from u union all select a from t)",
    "select distinct x from (select x from u union all select a from t)",
    "select count(*) from vu",
    "select * from vu where k > 1",
    // vector comparisons with subqueries (expr.c codeVectorCompare,
    // exprVectorRegister's TK_SELECT_COLUMN)
    "select (1, 2) = (select 1, 2)",
    "select (a, b) = (select x, y from u where x = a) from t",
    "select (a, b) < (select x, y from u limit 1) from t",
    "select (select 1, 2) = (1, 2)",
    "select (select x, y from u limit 1) is (1, 1.5)",
    "select (select x,y from u order by x limit 1) between (0,0) and (5,5) from t",
    "select case (select x, y from u limit 1) when (1, 1.5) then 'y' else 'n' end",
    // WITH on UPDATE / DELETE
    "with c as (select x from u where x > 1) update t set c = 'z' where exists (select 1 from c where c.x = t.a)",
    "with c as (select 1 as k) update t set b = (select k from c) where a = 2",
    "with c(k) as (values (2), (3)) delete from t where exists (select 1 from c where k = a)",
];

/// Queries whose results must match.
const QUERIES: &[&str] = &[
    // aggregates of an outer query inside a subquery (resolve.c pNC2 /
    // op2, expr.c analyzeAggregate at walkerDepth > 0)
    "select (select count(t.a) from s) from t",
    "select (select count(a) from s) from t",
    "select (select max(t.b) + p from s) from t",
    "select b, (select sum(t.a) from s) from t group by b",
    "select (select max(t.a) from s where p = t.b) from t",
    "select (select max(t.a) from s) from t",
    "select count(*), (select count(t.a) + count(*) from s) from t",
    "select (select (select count(t.a) from u limit 1) from s) from t",
    "select (select x from (select count(t.a) as x from s)) from t",
    "select b from t group by b having (select count(t.a) from s) > 1",
    "select (select count(t.a) from s), count(*) from t",
    "select (select group_concat(t.c, '-') from s) from t",
    "select (select count(distinct t.b) from s) from t",
    "select x, (select sum(u.y) from s) from u group by x order by 2",
    "select a from t where (select count(t.a) from s)",
    "select count(*) from t where (select count(t.a) from s)",
    // multi-row VALUES (insert.c sqlite3MultiValues: co-routine and
    // UNION ALL methods; select.c multiSelectValues)
    "values (1, 2), (3, 4)",
    "select * from (values (1, 2), (3, 4))",
    "values (1), (2), (3)",
    "select column1+1 from (values (1, 2), (3, 4)) where column2 > 2 order by 1",
    "values (abs(-1), 2), (abs(3), 4)",
    "select * from t where a in (values (1), (2))",
    "select * from t where a in (values (1), (a))",
    "values (1 collate nocase), (2)",
    "values (cast(1 as text)), (2)",
    "values (1), (cast(2 as text))",
    "select * from (values (1), (2)) union all values (3), (4)",
    "values (1), (2) union all select 3",
    "values (1), (2) union select a from t",
    "select a from t union all values (1), (2)",
    "values (1), (2) union all values (3), (4)",
    "select * from (values (1, 'a'), (2, 'b')) as v where column1 > 1",
    "select * from t, (values (1), (2)) v where v.column1 = t.a",
    "select * from t join (values (1), (2)) on column1 = a",
    "select count(*) from (values (1), (2), (3))",
    "select max(column1) from (values (1), (2), (3))",
    "values (true), (false)",
    "values (?), (2)",
    "select * from (values (1), (2)) order by 1 desc",
    "with c as (values (1), (2)) select * from c",
    "select * from vv",
    "select (values (1), (2))",
    "select exists (values (1), (2))",
    "values ((select 1)), (2)",
    "values (1), (null), (x'00'), ('a'), (1.5)",
    "select typeof(column1) from (values (1), ('2'), (3.0))",
    "values (1), (2, 3)",
    "insert into s values (1), (2), (3)",
    "insert into s values (1), ((select 2)), (3)",
    "insert into s select * from (values (1), (2))",
    "insert into s values (cast(1 as text)), (2)",
    "insert into u values (1, 2, 3), (4, 5, 6)",
    "insert into u select * from (values (1, 2, 3)) union all values (1,2,3), (4,5,6)",
    "with c as (select 1 as k) insert into s values (1)",
    "with c as (select 1 as k) insert into s values (1), (2)",
    "with c as (select 1 as k) insert into s values ((select k from c)), (2)",
    "insert into t values (10, 1, 'a'), (11, 2, 'b') on conflict(a) do nothing",
    "insert into s select column1 from (values (1), (2)) where column1 > 1",
    "insert into s values ((select max(a) from t)), ((select min(a) from t))",
    "insert into v values ('k', 1, 'o'), ('l', 2, 'p')",
    // compound-subquery flattening (select.c flattenSubquery) and
    // countOfViewOptimization
    "select * from (select x from u union all select a from t) where x > 1",
    "select x from (select x from u union all select a from t) order by 1",
    "select count(*) from (select x from u union all select a from t)",
    "select count(*) from (select x from u union all select a from t union all select p from s)",
    "select * from t, (select x from u union all select a from t) s where s.x = t.a order by 1",
    "select x+1 from (select x from u union all select a from t union all select 7) where x <> 2",
    "select a, s.x from t left join (select x from u union all select p from s) s on s.x = t.a",
    "select * from (select x, z from u union all select a, c from t) where x = 2 limit 3",
    "select sum(x) from (select x from u union all select a from t)",
    "select distinct x from (select x from u union all select a from t)",
    "select count(*) from vu",
    "select * from vu where k > 1",
    // vector comparisons with subqueries (expr.c codeVectorCompare,
    // exprVectorRegister's TK_SELECT_COLUMN)
    "select (1, 2) = (select 1, 2)",
    "select (a, b) = (select x, y from u where x = a) from t",
    "select (a, b) < (select x, y from u limit 1) from t",
    "select (select 1, 2) = (1, 2)",
    "select (select x, y from u limit 1) is (1, 1.5)",
    "select (select x,y from u order by x limit 1) between (0,0) and (5,5) from t",
    "select case (select x, y from u limit 1) when (1, 1.5) then 'y' else 'n' end",
    // WITH on UPDATE / DELETE
    "with c as (select x from u where x > 1) update t set c = 'z' where exists (select 1 from c where c.x = t.a)",
    "with c as (select 1 as k) update t set b = (select k from c) where a = 2",
    "with c(k) as (values (2), (3)) delete from t where exists (select 1 from c where k = a)",
    "with c as (select 1 as k) update t set b = 5 where a in (select k from c)",
    "with c as (select 1 as k) delete from s where p in (select k from c)",
    "with c(k) as (values (2), (3)) delete from u where x in (select k from c)",
];

/// Rows loaded before the queries run.
const DATA: &[&str] = &[
    "insert into t values (1, 1, 'one'), (2, 2, 'Two'), (3, 3, 'x'), (4, null, null), (5, 2.5, 'ONE')",
    "insert into u values (1, 1.5, 'one'), (2, 2.5, 'x'), (2, 3.5, null), (3, null, 'y'), (null, 4.5, 2)",
    "insert into v values ('one', 1, 'a'), ('X', 2, 'b'), ('two', 3, 'c')",
    "insert into s values (1)",
];

/// Tables dumped after the run.
const TABLES: &[&str] = &["t", "u", "v", "s"];

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-subquery2-{}-{tag}.db",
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
    let lower = sql.to_ascii_lowercase();
    if !["insert ", "update ", "delete "]
        .iter()
        .any(|k| lower.contains(k))
        || lower.contains("returning")
    {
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

/// Development aid: `PROBE_FILE=<file of statements, one per line> cargo
/// test --test vm_parity_subquery2 probe -- --ignored --nocapture` prints,
/// for each statement, why the VM declines it, or its EXPLAIN and result
/// differences against the oracle.
#[test]
#[ignore]
fn probe() {
    let Ok(file) = std::env::var("PROBE_FILE") else {
        return;
    };
    let text = std::fs::read_to_string(file).unwrap();
    let db = tmpdb("probe");
    create_db(&db);
    for sql in DATA {
        assert_eq!(oracle_run(&db, sql), "ok", "{sql}");
    }
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    conn.set_use_vm(true);
    let lines = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("--"));
    for sql in lines {
        println!("=== {sql}");
        let stmt = match graphitesql::sql::parse_one(sql) {
            Ok(s) => s,
            Err(e) => {
                println!("parse error: {e}");
                continue;
            }
        };
        let schema = graphitesql::vm::schema::VmSchema::of(conn.schema(), 0).unwrap();
        if let Err(e) =
            graphitesql::vm::codegen::sqlite3_prepare_ctx(&stmt, schema, Default::default())
        {
            println!("VM error: {e:?}");
            if !conn.vm_compiles(sql) {
                continue;
            }
        }
        let (want, got) = (oracle(&db, sql), graphite(&db, sql));
        if want != got {
            println!("EXPLAIN differs:\n--- sqlite3:\n{want}\n--- graphite:\n{got}");
        } else {
            println!("EXPLAIN ok");
        }
        let lower = sql.to_ascii_lowercase();
        if lower.contains("insert ") || lower.contains("update ") || lower.contains("delete ") {
            continue;
        }
        let want = oracle_run(&db, sql);
        let (got, err) = graphite_query(&conn, sql);
        if want != got {
            println!("RESULT differs:\n--- sqlite3:\n{want}\n--- graphite:\n{got} {err:?}");
        } else {
            println!("RESULT ok");
        }
    }
    drop(conn);
    let _ = std::fs::remove_file(&db);
}
