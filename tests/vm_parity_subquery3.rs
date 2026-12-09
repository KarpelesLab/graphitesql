//! Parity gates for the SELECT / expression shapes ported after
//! `vm_parity_subquery2`: vector comparisons against a subquery in WHERE
//! (whereexpr.c's vector splitting into `TK_SELECT_COLUMN` fields sharing
//! one subquery), CTE materialization and reuse (select.c `CteUse`,
//! `OP_OpenDup`), predicate push-down of subquery terms and into DISTINCT /
//! UNION subqueries, and GROUP BY over an expression index (select.c
//! `optimizeAggregateUseOfIndexedExpr`).
//!
//! * `explain_matches_sqlite`: `EXPLAIN` of every corpus statement must be
//!   byte-identical to the `sqlite3` 3.55.0 oracle, and the statement must
//!   compile on the VM.
//! * `eqp_matches_sqlite`: the same for `EXPLAIN QUERY PLAN`.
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
    "create table w(d, e, f text)",
    "create index we on w(e + 1)",
    "create index wf on w(lower(f), d)",
    "create view vw as select x, y from u where x > 1",
];

/// Statements whose bytecode must match.
const CORPUS: &[&str] = &[
    // vector comparisons against a subquery in WHERE (whereexpr.c
    // tag-20220128a, sqlite3ExprForVectorField's shared TK_SELECT_COLUMN)
    "select * from t where (a, b) = (select x, y from u limit 1)",
    "select * from t where (b, c) = (select x, z from u where x = t.a)",
    "select * from u where (x, y) = (select a, b from t where a = 2)",
    "select * from u where (x, y) is (select a, b from t where a = 2)",
    "select * from t where (select x, y from u limit 1) = (a, b)",
    "select * from t, u where (t.a, u.x) = (select p, p from s limit 1)",
    "select * from t left join u on (t.a, u.x) = (select p, p from s where p = t.a)",
    "select * from t right join u on (t.a, u.x) = (select p, p from s limit 1)",
    "select * from t where (a, b, c) = (select 2, 2, 'Two')",
    "select * from u where (x, z) = (select a, c from t where a = u.x)",
    "select * from t where (b, c) = (select x, z from u where x = t.a) and a > 1",
    // vector rowid ranges (wherecode.c codeExprOrVector)
    "select * from t where (a, b) < (select x, y from u limit 1)",
    "select * from t where (a, b) >= (select x, y from u order by x desc limit 1)",
    "select * from t where (a, b) > (1, 1)",
    "select * from t where (a, b) < (3, 1) order by a desc",
    "select * from t where (a, b) between (1, 0) and (4, 0)",
    // CTE materialization reuse (select.c tag-select-0484 / 0486, OP_OpenDup)
    "with c as (select x, count(*) as n from u group by x) select * from c, c as d where c.x = d.x",
    "with c as materialized (select x from u) select * from c, c as d",
    "with c as materialized (select x from u) select * from t where a in (select x from c) and b in (select x from c)",
    "with c as (select x, count(*) as n from u group by x) select * from t where a in (select x from c) and b in (select n from c)",
    "with c as (select distinct x from u) select * from c join c as d on c.x = d.x",
    "with c as (select x from u limit 2) select * from c, c as d",
    "with c as not materialized (select x, count(*) from u group by x) select * from c, c as d",
    "with c as (select x from u order by x limit 2) select (select count(*) from c), (select max(x) from c)",
    "with c as (select x, sum(y) from u group by x) select * from c union all select * from c",
    "with c as materialized (select x from u) select * from c, c as d, c as e where d.x = c.x and e.x = d.x",
    "with c as materialized (select x from u) select * from t where exists (select 1 from c where x = t.a) and a in (select x from c)",
    "with c as materialized (select x from u) select (select count(*) from c), count(*) from c",
    "with c as materialized (select x from u) select * from c left join c as d on d.x = c.x + 1",
    "select * from vw, vw as v2 where vw.x = v2.x",
    "select * from (select x, count(*) from u group by x) a, vw, vw as v2",
    "with c as materialized (select x from u) select x from c union select x from c",
    "with c as materialized (select x from u) insert into s select x from c union all select x from c",
    "with c as materialized (select x from u) delete from s where p in (select x from c) or p+1 in (select x from c)",
    // predicate push-down of subquery terms and into DISTINCT / compound subqueries (select.c pushDownWhereTerms, pushDownIsEqualityInvariant, SF_ClonedRhsIn)
    "select * from (select distinct x from u) where x > 1",
    "select * from (select x from u union select a from t) where x > 1",
    "select * from (select x from u union select a from t) where x = 2",
    "select * from (select x from u intersect select a from t) where x > 1",
    "select * from (select x from u except select a from t) where x < 3",
    "select * from (select distinct x, y from u) where x = 2",
    "select * from (select distinct x, y from u) where x = 2 and y > 1",
    "select * from (select distinct x, y from u) where x + 1 = 3",
    "select * from (select distinct x, z from u) where typeof(z) = 'text'",
    "select * from (select distinct m from v) where m = 'ONE'",
    "select * from (select m from v union select o from v) where m > 'b'",
    "select * from (select x, count(*) c from u group by x) where x in (select p from s)",
    "select * from (select x, count(*) c from u group by x) where x = (select max(p) from s)",
    "select * from (select x, count(*) c from u group by x) where x in (select p from s where p = x)",
    "select * from (select x, count(*) c from u group by x) where x not in (select p from s)",
    "select * from (select x, count(*) c from u group by x) where exists (select 1 from s where p = 2) and x > 0",
    "select * from (select distinct x from u) where x in (select p from s)",
    "select * from (select x, y from u union all select a, b from t) where x in (select p from s)",
    "select * from (select x, count(*) c from u group by x) a, t where a.x in (select p from s) and t.a = a.x",
    // GROUP BY over an expression index (select.c optimizeAggregateUseOfIndexedExpr)
    "select e + 1, count(*) from w group by e + 1",
    "select e + 1, count(*) from w where e + 1 > 1 group by e + 1",
    "select lower(f), d, count(*) from w group by lower(f), d",
    "select lower(f), max(d) from w where lower(f) > 'a' group by lower(f)",
    "select count(*) from w where e + 1 = 3 group by e + 1",
    "select e+1 from w where e+1 > 2 group by e + 1 having count(*) > 1",
    "select d, sum(e + 1) from w where e + 1 > 1 group by d",
    "select d, max(lower(f)) from w where lower(f) > 'a' group by d",
    "select e + 1, sum(e + 1), max(lower(f)) from w where e + 1 > 0 group by e + 1",
    "select d % 2, group_concat(lower(f)) from w where lower(f) is not null group by d % 2",
    "select count(*), sum(e+1) from w where e + 1 > 2",
    "select lower(f), count(*) from w group by 1 order by 2 desc",
    "select * from w where e + 1 = 3",
    "select * from w where lower(f) = 'b'",
    // multi-row VALUES co-routines in a DELETE's WHERE clause
    "delete from s where p in (values (1), (2))",
    "delete from t where a in (select column1 from (values (1), (2)) where column1 > 1)",
    "delete from t where a in (select column1 from (values (1), (2)) where column1 > 1) returning *",
    "with c as (select 1) delete from s where p in (values (1), (2))",
    // subqueries in ORDER BY / GROUP BY
    "SELECT a FROM t GROUP BY a ORDER BY (SELECT sum(t.b))",
    "SELECT a FROM t ORDER BY (SELECT max(x) FROM u WHERE x=t.b)",
    "SELECT a FROM t ORDER BY (SELECT max(x) FROM u)",
    "SELECT a, b FROM t ORDER BY (SELECT count(*) FROM u WHERE x=a), b DESC",
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY (SELECT count(*) FROM u WHERE x=t.a)",
    "SELECT a FROM t ORDER BY EXISTS(SELECT 1 FROM u WHERE x=a)",
    "SELECT a FROM t ORDER BY a IN (SELECT x FROM u)",
    "SELECT sum(b) FROM t ORDER BY (SELECT sum(t.b))",
    "SELECT a FROM t GROUP BY a ORDER BY (SELECT sum(t.b) FROM u)",
];

/// Statements whose `EXPLAIN QUERY PLAN` must match (shapes whose plan
/// lines the VM emits).
const EQP: &[&str] = &[
    // vector comparisons against a subquery in WHERE (whereexpr.c
    // tag-20220128a, sqlite3ExprForVectorField's shared TK_SELECT_COLUMN)
    "select * from t where (a, b) = (select x, y from u limit 1)",
    "select * from t where (b, c) = (select x, z from u where x = t.a)",
    "select * from u where (x, y) = (select a, b from t where a = 2)",
    "select * from u where (x, y) is (select a, b from t where a = 2)",
    "select * from t where (select x, y from u limit 1) = (a, b)",
    "select * from t, u where (t.a, u.x) = (select p, p from s limit 1)",
    "select * from t left join u on (t.a, u.x) = (select p, p from s where p = t.a)",
    "select * from t right join u on (t.a, u.x) = (select p, p from s limit 1)",
    "select * from t where (a, b, c) = (select 2, 2, 'Two')",
    "select * from u where (x, z) = (select a, c from t where a = u.x)",
    "select * from t where (b, c) = (select x, z from u where x = t.a) and a > 1",
    // vector rowid ranges (wherecode.c codeExprOrVector)
    "select * from t where (a, b) < (select x, y from u limit 1)",
    "select * from t where (a, b) > (1, 1)",
    "select * from t where (a, b) < (3, 1) order by a desc",
    "select * from t where (a, b) between (1, 0) and (4, 0)",
    // CTE materialization reuse (select.c tag-select-0484 / 0486, OP_OpenDup)
    "with c as materialized (select x from u) select * from c, c as d",
    "with c as materialized (select x from u) select * from t where a in (select x from c) and b in (select x from c)",
    "with c as (select x from u limit 2) select * from c, c as d",
    "with c as materialized (select x from u) select * from c, c as d, c as e where d.x = c.x and e.x = d.x",
    "with c as materialized (select x from u) select * from t where exists (select 1 from c where x = t.a) and a in (select x from c)",
    "with c as materialized (select x from u) select * from c left join c as d on d.x = c.x + 1",
    "select * from vw, vw as v2 where vw.x = v2.x",
    // GROUP BY over an expression index (select.c optimizeAggregateUseOfIndexedExpr)
    "delete from s where p in (values (1), (2))",
    "delete from t where a in (select column1 from (values (1), (2)) where column1 > 1)",
    "delete from t where a in (select column1 from (values (1), (2)) where column1 > 1) returning *",
    "select * from w where e + 1 = 3",
    "select * from w where lower(f) = 'b'",
    // subqueries in ORDER BY / GROUP BY
    "SELECT a FROM t GROUP BY a ORDER BY (SELECT sum(t.b))",
    "SELECT a FROM t ORDER BY (SELECT max(x) FROM u WHERE x=t.b)",
    "SELECT a FROM t ORDER BY (SELECT max(x) FROM u)",
    "SELECT a, b FROM t ORDER BY (SELECT count(*) FROM u WHERE x=a), b DESC",
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY (SELECT count(*) FROM u WHERE x=t.a)",
    "SELECT a FROM t ORDER BY EXISTS(SELECT 1 FROM u WHERE x=a)",
    "SELECT a FROM t ORDER BY a IN (SELECT x FROM u)",
    "SELECT sum(b) FROM t ORDER BY (SELECT sum(t.b))",
    "SELECT a FROM t GROUP BY a ORDER BY (SELECT sum(t.b) FROM u)",
];

/// Queries whose results must match.
const QUERIES: &[&str] = &[
    // vector comparisons against a subquery in WHERE (whereexpr.c
    // tag-20220128a, sqlite3ExprForVectorField's shared TK_SELECT_COLUMN)
    "select * from t where (a, b) = (select x, y from u limit 1)",
    "select * from t where (b, c) = (select x, z from u where x = t.a)",
    "select * from u where (x, y) = (select a, b from t where a = 2)",
    "select * from u where (x, y) is (select a, b from t where a = 2)",
    "select * from t where (select x, y from u limit 1) = (a, b)",
    "select * from t, u where (t.a, u.x) = (select p, p from s limit 1)",
    "select * from t left join u on (t.a, u.x) = (select p, p from s where p = t.a)",
    "select * from t right join u on (t.a, u.x) = (select p, p from s limit 1)",
    "select * from t where (a, b, c) = (select 2, 2, 'Two')",
    "select * from u where (x, z) = (select a, c from t where a = u.x)",
    "select * from t where (b, c) = (select x, z from u where x = t.a) and a > 1",
    // vector rowid ranges (wherecode.c codeExprOrVector)
    "select * from t where (a, b) < (select x, y from u limit 1)",
    "select * from t where (a, b) >= (select x, y from u order by x desc limit 1)",
    "select * from t where (a, b) > (1, 1)",
    "select * from t where (a, b) < (3, 1) order by a desc",
    "select * from t where (a, b) between (1, 0) and (4, 0)",
    // CTE materialization reuse (select.c tag-select-0484 / 0486, OP_OpenDup)
    "with c as (select x, count(*) as n from u group by x) select * from c, c as d where c.x = d.x",
    "with c as materialized (select x from u) select * from c, c as d",
    "with c as materialized (select x from u) select * from t where a in (select x from c) and b in (select x from c)",
    "with c as (select x, count(*) as n from u group by x) select * from t where a in (select x from c) and b in (select n from c)",
    "with c as (select distinct x from u) select * from c join c as d on c.x = d.x",
    "with c as (select x from u limit 2) select * from c, c as d",
    "with c as not materialized (select x, count(*) from u group by x) select * from c, c as d",
    "with c as (select x from u order by x limit 2) select (select count(*) from c), (select max(x) from c)",
    "with c as (select x, sum(y) from u group by x) select * from c union all select * from c",
    "with c as materialized (select x from u) select * from c, c as d, c as e where d.x = c.x and e.x = d.x",
    "with c as materialized (select x from u) select * from t where exists (select 1 from c where x = t.a) and a in (select x from c)",
    "with c as materialized (select x from u) select (select count(*) from c), count(*) from c",
    "with c as materialized (select x from u) select * from c left join c as d on d.x = c.x + 1",
    "select * from vw, vw as v2 where vw.x = v2.x",
    "select * from (select x, count(*) from u group by x) a, vw, vw as v2",
    "with c as materialized (select x from u) select x from c union select x from c",
    "with c as materialized (select x from u) insert into s select x from c union all select x from c",
    "with c as materialized (select x from u) delete from s where p in (select x from c) or p+1 in (select x from c)",
    // predicate push-down of subquery terms and into DISTINCT / compound subqueries (select.c pushDownWhereTerms, pushDownIsEqualityInvariant, SF_ClonedRhsIn)
    "select * from (select distinct x from u) where x > 1",
    "select * from (select x from u union select a from t) where x > 1",
    "select * from (select x from u union select a from t) where x = 2",
    "select * from (select x from u intersect select a from t) where x > 1",
    "select * from (select x from u except select a from t) where x < 3",
    "select * from (select distinct x, y from u) where x = 2",
    "select * from (select distinct x, y from u) where x = 2 and y > 1",
    "select * from (select distinct x, y from u) where x + 1 = 3",
    "select * from (select distinct x, z from u) where typeof(z) = 'text'",
    "select * from (select distinct m from v) where m = 'ONE'",
    "select * from (select m from v union select o from v) where m > 'b'",
    "select * from (select x, count(*) c from u group by x) where x in (select p from s)",
    "select * from (select x, count(*) c from u group by x) where x = (select max(p) from s)",
    "select * from (select x, count(*) c from u group by x) where x in (select p from s where p = x)",
    "select * from (select x, count(*) c from u group by x) where x not in (select p from s)",
    "select * from (select x, count(*) c from u group by x) where exists (select 1 from s where p = 2) and x > 0",
    "select * from (select distinct x from u) where x in (select p from s)",
    "select * from (select x, y from u union all select a, b from t) where x in (select p from s)",
    "select * from (select x, count(*) c from u group by x) a, t where a.x in (select p from s) and t.a = a.x",
    // GROUP BY over an expression index (select.c optimizeAggregateUseOfIndexedExpr)
    "select e + 1, count(*) from w group by e + 1",
    "select e + 1, count(*) from w where e + 1 > 1 group by e + 1",
    "select lower(f), d, count(*) from w group by lower(f), d",
    "select lower(f), max(d) from w where lower(f) > 'a' group by lower(f)",
    "select count(*) from w where e + 1 = 3 group by e + 1",
    "select e+1 from w where e+1 > 2 group by e + 1 having count(*) > 1",
    "select d, sum(e + 1) from w where e + 1 > 1 group by d",
    "select d, max(lower(f)) from w where lower(f) > 'a' group by d",
    "select e + 1, sum(e + 1), max(lower(f)) from w where e + 1 > 0 group by e + 1",
    "select d % 2, group_concat(lower(f)) from w where lower(f) is not null group by d % 2",
    "select count(*), sum(e+1) from w where e + 1 > 2",
    "select lower(f), count(*) from w group by 1 order by 2 desc",
    "select * from w where e + 1 = 3",
    "select * from w where lower(f) = 'b'",
    // multi-row VALUES co-routines in a DELETE's WHERE clause
    "delete from s where p in (values (1), (2))",
    "delete from t where a in (select column1 from (values (1), (2)) where column1 > 1)",
    "with c as (select 1) delete from s where p in (values (1), (2))",
    // subqueries in ORDER BY / GROUP BY
    "SELECT a FROM t GROUP BY a ORDER BY (SELECT sum(t.b))",
    "SELECT a FROM t ORDER BY (SELECT max(x) FROM u WHERE x=t.b)",
    "SELECT a FROM t ORDER BY (SELECT max(x) FROM u)",
    "SELECT a, b FROM t ORDER BY (SELECT count(*) FROM u WHERE x=a), b DESC",
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY (SELECT count(*) FROM u WHERE x=t.a)",
    "SELECT a FROM t ORDER BY EXISTS(SELECT 1 FROM u WHERE x=a)",
    "SELECT a FROM t ORDER BY a IN (SELECT x FROM u)",
    "SELECT sum(b) FROM t ORDER BY (SELECT sum(t.b))",
    "SELECT a FROM t GROUP BY a ORDER BY (SELECT sum(t.b) FROM u)",
    "SELECT a FROM t ORDER BY (SELECT sum(t.b))",
];

/// Rows loaded before the queries run.
const DATA: &[&str] = &[
    "insert into t values (1, 1, 'one'), (2, 2, 'Two'), (3, 3, 'x'), (4, null, null), (5, 2.5, 'ONE')",
    "insert into u values (1, 1.5, 'one'), (2, 2.5, 'x'), (2, 3.5, null), (3, null, 'y'), (null, 4.5, 2)",
    "insert into v values ('one', 1, 'a'), ('X', 2, 'b'), ('two', 3, 'c')",
    "insert into s values (1), (2)",
    "insert into w values (1, 1, 'A'), (2, 2, 'b'), (3, 2, 'B'), (4, null, 'a'), (5, 3, null)",
];

/// Tables dumped after the run.
const TABLES: &[&str] = &["t", "u", "v", "s", "w"];

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-subquery3-{}-{tag}.db",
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

/// An aggregate inside an ORDER BY subquery that belongs to the outer,
/// non-aggregate query has no AggInfo: sqlite3 reports it while coding
/// (`misuse of aggregate: sum()`), and so does the VM. A result alias of
/// the outer query used inside a subquery (resolved by sqlite3 through the
/// outer context's `uNC.pEList`, not ported) declines.
#[test]
fn order_by_subquery_aggregate_misuse() {
    let db = tmpdb("misuse");
    let mut conn = Connection::create(db.to_str().unwrap()).unwrap();
    conn.set_use_vm(true);
    for sql in SCHEMA {
        conn.execute(sql).unwrap();
    }
    let sql = "SELECT a FROM t ORDER BY (SELECT sum(t.b))";
    assert!(!conn.vm_compiles(sql));
    let (_, err) = graphite_query(&conn, sql);
    let msg = err.map(|(_, m)| m).unwrap_or_default();
    assert!(msg.contains("misuse of aggregate: sum()"), "{msg}");
    // With a GROUP BY the aggregate is the outer query's own.
    assert!(conn.vm_compiles("SELECT a FROM t GROUP BY a ORDER BY (SELECT sum(t.b))"));
    assert!(!conn.vm_compiles("SELECT a AS k FROM t ORDER BY (SELECT k)"));
    drop(conn);
    let _ = std::fs::remove_file(&db);
}

/// Development aid: `PROBE_FILE=<file of statements, one per line> cargo
/// test --test vm_parity_subquery3 probe -- --ignored --nocapture` prints,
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
