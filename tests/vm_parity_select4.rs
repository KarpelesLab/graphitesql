//! Parity gates for the SELECT / UPDATE shapes ported after
//! `vm_parity_subquery3`: result-column aliases of an outer query used
//! inside a subquery (resolve.c `lookupName`'s `uNC.pEList` search of an
//! outer name context, `resolveAlias` + `incrAggFunctionDepth`), LIMIT /
//! OFFSET given as parameters, functions or subqueries, compound SELECTs
//! with an `ORDER BY … COLLATE` (select.c `convertCompoundSelectToSubquery`,
//! resolve.c `SF_Converted`, `sqlite3ConvertedOrderByColl`), also as views,
//! CTEs and FROM subqueries, and `UPDATE … FROM` over a join (parse.y's
//! `SF_NestedFrom` subquery: `ENAME_TAB` `*` expansion, `lookupName` over a
//! nested FROM, `sameSrcAlias`, the unused-column pruning of a materialized
//! one) or with a row-value `SET (a, b) = (SELECT …)`, FULL JOIN … USING
//! columns (resolve.c `extendFJMatch`, `sqlite3ProcessJoin`'s coalesce of a
//! USING chain), and `EP_SubtArg` (an argument of a `SQLITE_SUBTYPE`
//! function is not read from an expression index).
//!
//! * `explain_matches_sqlite`: `EXPLAIN` of every corpus statement must be
//!   byte-identical to the `sqlite3` 3.55.0 oracle, and the statement must
//!   compile on the VM.
//! * `eqp_matches_sqlite`: the same for `EXPLAIN QUERY PLAN`.
//! * `results_match_sqlite`: every query of the script runs on the VM (forced
//!   on, and it must compile there), on graphite's legacy executor and on the
//!   oracle; the VM's rows must equal the oracle's, row order included, and
//!   the tables must hold the same rows afterwards.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The schema both tests run against.
const SCHEMA: &[&str] = &[
    "create table t(a integer primary key, b, c text)",
    "create table u(x int, y)",
    "create table w(p, q)",
    "create table k(a, b text primary key, c) without rowid",
    "create table v(m text collate nocase, n)",
    "create view vv as select m from v union select c from t order by 1 collate nocase",
    "create table fa(x, y)",
    "create table fb(x text collate nocase, z)",
    "create table fc(x, w)",
    "create table j(a integer primary key, b)",
    "create index jb on j(json(b))",
];

/// Statements whose bytecode must match.
const CORPUS: &[&str] = &[
    // result aliases of an outer query inside a subquery (resolve.c lookupName, uNC.pEList of an outer context)
    "select a as k from t order by (select k)",
    "select a + 1 as k from t where (select k) > 2",
    "select count(*) as k from t order by (select k)",
    "select b as k, count(*) as n from t group by b having (select n) > 0 order by (select k + n)",
    "select a as k from t where exists (select 1 from u where x = k)",
    "select a as k from t where (select (select k)) > 1",
    "select (select y as z from u where z = 1) from t",
    "select sum(a) as s from t where 1 order by (select s from u limit 1)",
    "select a as k, (select count(*) from u where x = t.a) as c from t order by (select k * 10 + c)",
    // LIMIT / OFFSET parameters, functions and subqueries (select.c computeLimitRegisters)
    "select a from t limit ? offset ?",
    "select a from t limit ?, ?",
    "select a from t limit ?2 offset ?1",
    "select a from t limit abs(-1) offset 1",
    "select a from t limit (select 1)",
    "select a from t limit 1 offset (select count(*) from t) - 2",
    "select a from t union select b from t limit length('ab') offset (select 1)",
    "select a from t limit (select max(x) from u) offset abs(-1)",
    "select a from t order by a desc limit (select count(*) from u where x > 1)",
    // compound ORDER BY COLLATE (select.c convertCompoundSelectToSubquery)
    "select c from t union select y from u order by 1 collate nocase",
    "select a, c from t union select x, y from u order by 2 collate binary, 1 limit 3",
    "select c from t union select y from u order by c collate rtrim desc",
    "select a from t where a in (select x from u union select a from t order by 1 collate nocase)",
    "select * from vv",
    "select * from vv where m > 'a'",
    "with c as (select c from t union select y from u order by 1 collate nocase) select * from c",
    "select c from t intersect select y from u order by 1 collate binary",
    "select * from (select c from t except select y from u order by 1 collate nocase)",
    "select c from t union all select y from u order by 1 collate nocase",
    "select m from v union select c from t order by m",
    "select m from v union select c from t order by 1 collate nocase limit 2 offset 1",
    "select * from (select * from (select c from t union select y from u order by 1 collate nocase) union select 'q' order by 1 collate nocase), w",
    "with recursive c(n) as (select 1 union select n + 1 from c where n < 5 order by 1 collate nocase) select * from c",
    // FULL JOIN ... USING (resolve.c extendFJMatch, sqlite3ProcessJoin's coalesce of a USING chain)
    "select x from fa full join fb using (x)",
    "select * from fa full join fb using (x)",
    "select * from fa full join fb using (x) full join fc using (x)",
    "select x, y, z, w from fa right join fb using (x) right join fc using (x)",
    "select * from fa left join fb using (x) full join fc using (x)",
    "select x from fa full join fb using (x) where x > 1 order by x",
    "select fa.x, fb.x, x from fa full join fb using (x)",
    "select * from fa natural full join fb",
    "select * from fb full join fa using (x) where x = 'A'",
    "select x, count(*) from fa full join fb using (x) group by x",
    "select * from fa full join fb using (x) full join fc using (x) where x in (1, 6)",
    // EP_SubtArg: an argument of a SQLITE_SUBTYPE function is not read from an expression index
    "select json_array(json(b)) from j where json(b) > '[' order by json(b)",
    "select json_group_array(json(b)) from j group by json(b)",
    "select max(json(b)), json_group_array(json(b)) from j where json(b) > ''",
    "select json(b) as k from j where json_array(k) > '' order by json_array(k)",
    "select json(b) as k, count(*) from j group by k having json_array(k) is not null",
    // UPDATE ... FROM over a join (parse.y SF_NestedFrom subquery)
    "update t set b = w.q from u, w where u.x = t.a and w.p = u.y",
    "update t set b = w.q from u join w on w.p = u.y where u.x = t.a",
    "update t set c = u.rowid from u left join w on w.p = u.y where u.x = t.a",
    "update t set c = coalesce(w.q, -1) from u left join w on w.p = u.y where u.x = t.a returning *",
    "update t set b = q from u, w where x = a and p = y",
    "update t set b = k.c from u, k where k.a = u.x and u.x = t.a",
    "update t set b = k.b from u, k where k.a = x and x = t.a",
    "update t set c = t2.b from t as t2, u where t2.a = u.x and u.x + 1 = t.a",
    "update t set b = w.q from u right join w on w.p = u.y where u.x = t.a",
    "update t set b = w.q from u full join w on w.p = u.y where u.x = t.a",
    "update t set b = g.c from u, (select x, count(*) c from u group by x) g where g.x = u.x and u.x = t.a",
    "with c(n) as (select 1) update t set b = n from c, u where u.x = c.n and t.a = c.n",
    "update t set b = u.oid + w.rowid from u, w where u.x = t.a",
    "update t set b = w.q from u as uu join w on w.p = uu.y where uu.x = t.a",
    "update t set b = u._rowid_ from u, w where u.x = t.a",
    "update t set b = (select count(*) from w where w.p = u.y) from u, w as w2 where u.x = t.a",
    // row-value SET subqueries with a FROM clause
    "update t set (b, c) = (select x, y from u where x = t.a) from w where w.p = t.a * 10",
    "update t set c = 5, (b, c) = (select x, w.q from u where x = t.a) from w where w.p = t.a * 10",
    "update t set (b, c) = (select x, y from u where x = t.a), (a, c) = (select 7, 8) from w, k where w.p = t.a * 10 and k.a = t.a",
    "update t set (c, b) = (select max(x), min(y) from u where y > w.q) from w where w.p = t.a * 10",
];

/// Statements whose `EXPLAIN QUERY PLAN` must match (shapes whose plan
/// lines the VM emits).
const EQP: &[&str] = &[
    "update t set b = w.q from u, w where u.x = t.a and w.p = u.y",
    "update t set b = w.q from u join w on w.p = u.y where u.x = t.a",
    "update t set c = u.rowid from u left join w on w.p = u.y where u.x = t.a",
    "update t set c = coalesce(w.q, -1) from u left join w on w.p = u.y where u.x = t.a returning *",
    "update t set b = q from u, w where x = a and p = y",
    "update t set b = k.c from u, k where k.a = u.x and u.x = t.a",
    "update t set b = k.b from u, k where k.a = x and x = t.a",
    "update t set c = t2.b from t as t2, u where t2.a = u.x and u.x + 1 = t.a",
    "update t set b = w.q from u right join w on w.p = u.y where u.x = t.a",
    "update t set b = w.q from u full join w on w.p = u.y where u.x = t.a",
    "update t set b = u.oid + w.rowid from u, w where u.x = t.a",
    "update t set b = w.q from u as uu join w on w.p = uu.y where uu.x = t.a",
    "update t set b = u._rowid_ from u, w where u.x = t.a",
    "update t set (b, c) = (select x, y from u where x = t.a) from w where w.p = t.a * 10",
    "update t set c = 5, (b, c) = (select x, w.q from u where x = t.a) from w where w.p = t.a * 10",
    "update t set (b, c) = (select x, y from u where x = t.a), (a, c) = (select 7, 8) from w, k where w.p = t.a * 10 and k.a = t.a",
];

/// Queries whose results must match.
const QUERIES: &[&str] = &[
    // result aliases of an outer query inside a subquery (resolve.c lookupName, uNC.pEList of an outer context)
    "select a as k from t order by (select k)",
    "select a + 1 as k from t where (select k) > 2",
    "select count(*) as k from t order by (select k)",
    "select b as k, count(*) as n from t group by b having (select n) > 0 order by (select k + n)",
    "select a as k from t where exists (select 1 from u where x = k)",
    "select a as k from t where (select (select k)) > 1",
    "select (select y as z from u where z = 1) from t",
    "select sum(a) as s from t where 1 order by (select s from u limit 1)",
    "select a as k, (select count(*) from u where x = t.a) as c from t order by (select k * 10 + c)",
    "select a from t limit abs(-1) offset 1",
    "select a from t limit (select 1)",
    "select a from t limit 1 offset (select count(*) from t) - 2",
    "select a from t union select b from t limit length('ab') offset (select 1)",
    "select a from t limit (select max(x) from u) offset abs(-1)",
    "select a from t order by a desc limit (select count(*) from u where x > 1)",
    // compound ORDER BY COLLATE (select.c convertCompoundSelectToSubquery)
    "select c from t union select y from u order by 1 collate nocase",
    "select a, c from t union select x, y from u order by 2 collate binary, 1 limit 3",
    "select c from t union select y from u order by c collate rtrim desc",
    "select a from t where a in (select x from u union select a from t order by 1 collate nocase)",
    "select * from vv",
    "select * from vv where m > 'a'",
    "with c as (select c from t union select y from u order by 1 collate nocase) select * from c",
    "select c from t intersect select y from u order by 1 collate binary",
    "select * from (select c from t except select y from u order by 1 collate nocase)",
    "select c from t union all select y from u order by 1 collate nocase",
    "select m from v union select c from t order by m",
    "select m from v union select c from t order by 1 collate nocase limit 2 offset 1",
    "select * from (select * from (select c from t union select y from u order by 1 collate nocase) union select 'q' order by 1 collate nocase), w",
    "with recursive c(n) as (select 1 union select n + 1 from c where n < 5 order by 1 collate nocase) select * from c",
    // FULL JOIN ... USING (resolve.c extendFJMatch, sqlite3ProcessJoin's coalesce of a USING chain)
    "select x from fa full join fb using (x)",
    "select * from fa full join fb using (x)",
    "select * from fa full join fb using (x) full join fc using (x)",
    "select x, y, z, w from fa right join fb using (x) right join fc using (x)",
    "select * from fa left join fb using (x) full join fc using (x)",
    "select x from fa full join fb using (x) where x > 1 order by x",
    "select fa.x, fb.x, x from fa full join fb using (x)",
    "select * from fa natural full join fb",
    "select * from fb full join fa using (x) where x = 'A'",
    "select x, count(*) from fa full join fb using (x) group by x",
    "select * from fa full join fb using (x) full join fc using (x) where x in (1, 6)",
    // EP_SubtArg: an argument of a SQLITE_SUBTYPE function is not read from an expression index
    "select json_array(json(b)) from j where json(b) > '[' order by json(b)",
    "select json_group_array(json(b)) from j group by json(b)",
    "select max(json(b)), json_group_array(json(b)) from j where json(b) > ''",
    "select json(b) as k from j where json_array(k) > '' order by json_array(k)",
    "select json(b) as k, count(*) from j group by k having json_array(k) is not null",
    // UPDATE ... FROM over a join (parse.y SF_NestedFrom subquery)
    "update t set b = w.q from u, w where u.x = t.a and w.p = u.y",
    "update t set b = w.q from u join w on w.p = u.y where u.x = t.a",
    "update t set c = u.rowid from u left join w on w.p = u.y where u.x = t.a",
    "update t set b = q from u, w where x = a and p = y",
    "update t set b = k.c from u, k where k.a = u.x and u.x = t.a",
    "update t set b = k.b from u, k where k.a = x and x = t.a",
    "update t set c = t2.b from t as t2, u where t2.a = u.x and u.x + 1 = t.a",
    "update t set b = w.q from u right join w on w.p = u.y where u.x = t.a",
    "update t set b = w.q from u full join w on w.p = u.y where u.x = t.a",
    "update t set b = g.c from u, (select x, count(*) c from u group by x) g where g.x = u.x and u.x = t.a",
    "with c(n) as (select 1) update t set b = n from c, u where u.x = c.n and t.a = c.n",
    "update t set b = u.oid + w.rowid from u, w where u.x = t.a",
    "update t set b = w.q from u as uu join w on w.p = uu.y where uu.x = t.a",
    "update t set b = u._rowid_ from u, w where u.x = t.a",
    "update t set b = (select count(*) from w where w.p = u.y) from u, w as w2 where u.x = t.a",
    // row-value SET subqueries with a FROM clause
    "update t set (b, c) = (select x, y from u where x = t.a) from w where w.p = t.a * 10",
    "update t set c = 5, (b, c) = (select x, w.q from u where x = t.a) from w where w.p = t.a * 10",
    "update t set (b, c) = (select x, y from u where x = t.a), (a, c) = (select 7, 8) from w, k where w.p = t.a * 10 and k.a = t.a",
    "update t set (c, b) = (select max(x), min(y) from u where y > w.q) from w where w.p = t.a * 10",
];

/// Rows loaded before the queries run.
const DATA: &[&str] = &[
    "insert into t values (1, 2, 'A'), (2, 3, 'b'), (3, 9, 'a'), (4, null, 'B ')",
    "insert into u values (1, 10), (2, 20), (3, 'b'), (4, 'A')",
    "insert into w values (10, 100), (20, 200)",
    "insert into k values (1, 'one', null), (2, 'two', 'x')",
    "insert into v values ('one', 1), ('X', 2), ('b', 3)",
    "insert into fa values (1, 2), (3, 4), ('a', 5)",
    "insert into fb values (1, 5), (6, 7), ('A', 8)",
    "insert into fc values (6, 8), (9, 9)",
    "insert into j values (1, '{\"x\":[1,2]}'), (2, '[3]'), (3, '{\"x\":{\"y\":1}}')",
];

/// Tables dumped after the run.
const TABLES: &[&str] = &["t", "u", "w", "k", "v", "fa", "fb", "fc", "j"];

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-select4-{}-{tag}.db",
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
    let field = |v: &Value| match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => r.to_string(),
        Value::Text(t) => String::from_utf8_lossy(t.as_bytes()).into_owned(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    };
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

#[test]
fn eqp_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb("eqp");
    create_db(&db);
    let mut failures = Vec::new();
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    // Every query of the corpus, plus the write statements of `EQP`.
    let is_query = |s: &&&str| {
        let l = s.to_ascii_lowercase();
        !["insert ", "update ", "delete "]
            .iter()
            .any(|k| l.contains(k))
    };
    let all: Vec<&str> = CORPUS.iter().filter(is_query).chain(EQP).copied().collect();
    for sql in &all {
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
        all.len(),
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
/// test --test vm_parity_select4 probe -- --ignored --nocapture` prints,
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
        let (want, got) = (oracle_eqp(&db, sql), graphite_eqp(&conn, sql));
        if want != got {
            println!("EQP differs:\n--- sqlite3:\n{want}\n--- graphite:\n{got}");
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
