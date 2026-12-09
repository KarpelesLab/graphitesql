//! Parity gates for SELECT / DML / expression shapes the SQLite-port VM used
//! to decline (`Error::Unsupported`) and leave to the legacy executor:
//! constant-propagated columns (`EP_FixedCol`), `DB.TABLE.COLUMN`
//! references, indexes on VIRTUAL generated columns, `xInverse` of the
//! percentile / `decimal_sum` window aggregates, DEFAULT values (functions,
//! `sqlite3ValueFromExpr` of the `OP_Column` default), `TK_IF_NULL_ROW`
//! (subqueries flattened into an outer join), and the errors SQLite reports
//! for vectors in a flattened subquery.
//!
//! Every case runs against the real `sqlite3` (3.55.0) CLI:
//!
//! * when `sqlite3` accepts the statement, it must compile on the VM, its
//!   `EXPLAIN` must be byte-identical to the oracle's, its rows (or, for
//!   DML, the rows of a check query run afterwards) must match exactly, and
//!   the written database must pass the real `PRAGMA integrity_check`;
//! * when `sqlite3` rejects it, graphite must report the same message.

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

/// One case: the schema / data script, the statement, and (for DML) the
/// query whose rows are compared after it ran.
struct Case {
    schema: &'static str,
    sql: &'static str,
    check: Option<&'static str>,
}

const S_JOIN: &str = "create table p(id integer, v); create table q(id, w text); \
     create table r(id text, x); \
     insert into p values(1,'a'),(2,'b'),(3,'c'); \
     insert into q values(1,'x'),('1',2),(2,'y'); \
     insert into r values('1', 'r1'), ('2', 'r2')";

const S_GEN: &str = "create table gv(a int, b as (a*2), c text as (upper(d)) virtual, d text, \
     e real as (a+0.5), f as (cast(a as numeric)), g real as (a)); \
     create index gvb on gv(b); create index gvc on gv(c, a); create index gve on gv(e); \
     create index gvf on gv(f); create index gvg on gv(g); \
     insert into gv(a,d) values(1,'x'),(2,'y'),(3,'z')";

const S_WIN: &str = "create table t(x, y); \
     insert into t values(1,'1.5'),(5,'2.25'),(2,null),(9,'4.125'),(4,'-3'),(4, 7)";

const S_DEFAULT: &str = "create table t(a); insert into t values(1); \
     alter table t add column b text default 12; \
     alter table t add column c real default '3'; \
     alter table t add column d default x'ab'; \
     alter table t add column e int default (-(-'7')); \
     alter table t add column f text default (cast(5 as real)); \
     alter table t add column g default true; \
     alter table t add column h numeric default '0x10'; \
     alter table t add column i integer default 2.0; \
     alter table t add column j default (+'-0'); \
     alter table t add column k numeric default '12.0'; \
     create table u(a default (abs(-1)), b default (random()), \
     c default (datetime('now')), d, e default (1+abs(-3)), f default (coalesce(null,2)))";

const S_OJ: &str = "create table t(a, b); create table u(c, d); \
     insert into t values(1,2),(2,3),(3,3); insert into u values(1,5),(2,6),(2,7)";

const S_ROWIN: &str = "create table t(a, b, c); create index tab on t(a, b); \
     insert into t values(1, 2, 3), (3, 4, 5), (1, 3, 4); create table u(x, y)";

const S_IDX: &str = "create table t(a, b); create index i on t(a); create table u(x); \
     create view v as select * from t; insert into t values(1, 2)";

const CASES: &[Case] = &[
    // EP_FixedCol: a column replaced by the constant the WHERE clause fixes.
    Case {
        schema: S_JOIN,
        sql: "select v from p join q on p.id = q.id where q.id = 1",
        check: None,
    },
    Case {
        schema: S_JOIN,
        sql: "select p.id, q.id, w from p, q where p.id = q.id and p.id = '1'",
        check: None,
    },
    Case {
        schema: S_JOIN,
        sql: "select r.id, x, p.v from r, p where r.id = p.id and r.id = 2",
        check: None,
    },
    Case {
        schema: S_JOIN,
        sql: "select q.id, typeof(q.id) from q join p on q.id = p.id where p.id = 2",
        check: None,
    },
    // DB.TABLE.COLUMN.
    Case {
        schema: S_JOIN,
        sql: "select main.p.v, p.id from p",
        check: None,
    },
    Case {
        schema: S_JOIN,
        sql: "select main.x.v from p as x",
        check: None,
    },
    Case {
        schema: S_JOIN,
        sql: "select main.sqlite_schema.name, main.sqlite_master.type from sqlite_master",
        check: None,
    },
    Case {
        schema: S_JOIN,
        sql: "select * from p where main.p.id > 1 order by main.p.v desc",
        check: None,
    },
    Case {
        schema: S_JOIN,
        sql: "update p set v = main.p.v || 'z' where main.p.id = 2",
        check: Some("select * from p"),
    },
    Case {
        schema: S_JOIN,
        sql: "select main.p.v, main.q.w from p join q on main.p.id = q.id",
        check: None,
    },
    Case {
        schema: S_JOIN,
        sql: "select bad.p.v from p",
        check: None,
    },
    Case {
        schema: S_JOIN,
        sql: "select temp.p.v from p",
        check: None,
    },
    Case {
        schema: S_JOIN,
        sql: "select main.p.v from p as x",
        check: None,
    },
    Case {
        schema: S_JOIN,
        sql: "select main.s.a from (select 1 as a) as s",
        check: None,
    },
    // Indexes on VIRTUAL generated columns.
    Case {
        schema: S_GEN,
        sql: "select rowid, * from gv",
        check: None,
    },
    Case {
        schema: S_GEN,
        sql: "select * from gv where b = 4",
        check: None,
    },
    Case {
        schema: S_GEN,
        sql: "select c from gv where c > 'X'",
        check: None,
    },
    Case {
        schema: S_GEN,
        sql: "select a from gv where c = 'Y' order by a",
        check: None,
    },
    Case {
        schema: S_GEN,
        sql: "select e from gv where e > 1",
        check: None,
    },
    Case {
        schema: S_GEN,
        sql: "select f, g from gv where f = 2 or g = 3.0",
        check: None,
    },
    Case {
        schema: S_GEN,
        sql: "select b, count(*) from gv group by b",
        check: None,
    },
    Case {
        schema: S_GEN,
        sql: "select * from gv order by c",
        check: None,
    },
    Case {
        schema: S_GEN,
        sql: "update gv set a = a + 1 where b = 4",
        check: Some("select rowid, * from gv"),
    },
    Case {
        schema: S_GEN,
        sql: "delete from gv where c = 'Z'",
        check: Some("select rowid, * from gv"),
    },
    // xInverse of median / percentile* / decimal_sum.
    Case {
        schema: S_WIN,
        sql: "select x, percentile_cont(x, 0.25) over (order by x rows between 1 preceding \
              and current row) from t order by x",
        check: None,
    },
    Case {
        schema: S_WIN,
        sql: "select x, median(x) over (order by x rows 2 preceding), \
              percentile(x, 90) over (order by x rows between 1 preceding and 1 following), \
              percentile_disc(x, 0.5) over (order by x range between 1 preceding and current row) \
              from t",
        check: None,
    },
    Case {
        schema: S_WIN,
        sql: "select x, decimal_sum(y) over (order by x rows between 1 preceding and current row) \
              from t",
        check: None,
    },
    Case {
        schema: S_WIN,
        sql: "select x, median(y) over (rows 1 preceding) from t",
        check: None,
    },
    // DEFAULT values: the OP_Column default and function DEFAULTs.
    Case {
        schema: S_DEFAULT,
        sql: "select * from t",
        check: None,
    },
    Case {
        schema: S_DEFAULT,
        sql: "select typeof(b), typeof(c), typeof(e), typeof(f), typeof(h), typeof(i), \
              typeof(k), j from t",
        check: None,
    },
    Case {
        schema: S_DEFAULT,
        sql: "insert into u(d) values(1),(2)",
        check: Some("select a, typeof(b), typeof(c), d, e, f from u"),
    },
    Case {
        schema: S_DEFAULT,
        sql: "insert into u default values",
        check: Some("select a, typeof(b), typeof(c), d, e, f from u"),
    },
    Case {
        schema: S_DEFAULT,
        sql: "insert into u(d) select 5",
        check: Some("select a, typeof(b), typeof(c), d, e, f from u"),
    },
    // TK_IF_NULL_ROW: subqueries flattened into an outer join.
    Case {
        schema: S_OJ,
        sql: "select a, y from t left join (select c, d * 2 as y from u) on c = a",
        check: None,
    },
    Case {
        schema: S_OJ,
        sql: "select x, count(*) from t left join (select c + 1 as x, d from u) on x = a \
              group by x",
        check: None,
    },
    Case {
        schema: S_OJ,
        sql: "select x, count(*) from t left join (select c + 1 as x, d from u) on x = a \
              group by x order by x",
        check: None,
    },
    Case {
        schema: S_OJ,
        sql: "select a, max(y) from t left join (select c, d * 2 as y, 7 as z from u) on c = a \
              group by a having z is null or y > 0",
        check: None,
    },
    Case {
        schema: S_OJ,
        sql: "select y, sum(a) from u right join (select a, b + 1 as y from t) on c = a group by y",
        check: None,
    },
    // Vectors in a flattened subquery: SQLite's errors.
    Case {
        schema: S_OJ,
        sql: "select x from (select (1, 2) as x from t)",
        check: None,
    },
    Case {
        schema: S_OJ,
        sql: "select 1 from (select (select c, d from u) as x from t) where x",
        check: None,
    },
    Case {
        schema: S_OJ,
        sql: "select * from (select (1, 2) as x from t) join u",
        check: None,
    },
    Case {
        schema: S_ROWIN,
        sql: "select * from t where (a, b) in ((1, 2), (3, 4))",
        check: None,
    },
    Case {
        schema: S_ROWIN,
        sql: "select * from t where (a, b) not in ((1, 2), (3, 4))",
        check: None,
    },
    Case {
        schema: S_ROWIN,
        sql: "select * from t where (a, b) in ((1, 2))",
        check: None,
    },
    Case {
        schema: S_ROWIN,
        sql: "select * from t where (c, b) in ((3, 2), (5, 4), (4, 1 + 2))",
        check: None,
    },
    Case {
        schema: S_ROWIN,
        sql: "select (a, b) in ((1, 2), (3, 4)) from t",
        check: None,
    },
    Case {
        schema: S_ROWIN,
        sql: "select * from t where a in ((select x from u))",
        check: None,
    },
    Case {
        schema: S_ROWIN,
        sql: "delete from t where (a, b) in ((1, 2), (9, 9))",
        check: Some("select * from t"),
    },
    Case {
        schema: S_ROWIN,
        sql: "select * from t where (a, b) in ((1, 2), (3))",
        check: None,
    },
    Case {
        schema: S_ROWIN,
        sql: "select * from t where (a, b, c) in ((1, 2), (3, 4, 5))",
        check: None,
    },
    Case {
        schema: S_IDX,
        sql: "delete from t indexed by ux",
        check: Some("select * from t"),
    },
    Case {
        schema: S_IDX,
        sql: "update t indexed by ux set a = 1",
        check: Some("select * from t"),
    },
    Case {
        schema: S_IDX,
        sql: "select * from t indexed by ux",
        check: None,
    },
    Case {
        schema: S_IDX,
        sql: "select * from v indexed by i",
        check: None,
    },
    Case {
        schema: S_IDX,
        sql: "with c as (select 1) select * from c indexed by i",
        check: None,
    },
    Case {
        schema: S_IDX,
        sql: "select * from t, u indexed by ux",
        check: None,
    },
    Case {
        schema: S_IDX,
        sql: "select * from t where a in (select x from u indexed by i)",
        check: None,
    },
    Case {
        schema: S_IDX,
        sql: "select * from t indexed by i where a = 1",
        check: None,
    },
    // Subqueries in a single-row INSERT ... VALUES.
    Case {
        schema: S_OJ,
        sql: "insert into t values((select max(c) from u), (select count(*) from u where d > 5))",
        check: Some("select * from t"),
    },
    Case {
        schema: S_OJ,
        sql: "insert into t values(exists(select 1 from u), 1 in (select c from u))",
        check: Some("select * from t"),
    },
    // RETURNING with function calls, and DB-qualified columns there.
    Case {
        schema: S_OJ,
        sql: "delete from t where a > 1 returning a, abs(b), upper('x')",
        check: Some("select * from t"),
    },
    Case {
        schema: S_OJ,
        sql: "update t set a = a + 1 returning a, b * 2, length(a)",
        check: Some("select * from t"),
    },
    Case {
        schema: S_OJ,
        sql: "update t set a = 5 returning b, abs(main.t.a)",
        check: Some("select * from t"),
    },
    Case {
        schema: S_OJ,
        sql: "delete from t returning bad.t.a",
        check: Some("select * from t"),
    },
    Case {
        schema: S_OJ,
        sql: "update t set a = 9 where main.t.a = 1",
        check: Some("select * from t"),
    },
    Case {
        schema: S_OJ,
        sql: "update t set a = 9 where temp.t.a = 1",
        check: Some("select * from t"),
    },
    Case {
        schema: S_OJ,
        sql: "delete from t where main.t.rowid = 2",
        check: Some("select * from t"),
    },
    // A view's columns qualified by its database.
    Case {
        schema: S_IDX,
        sql: "select main.v.a, v.b from v",
        check: None,
    },
    Case {
        schema: S_IDX,
        sql: "select temp.v.a from v",
        check: None,
    },
];

const S_FK: &str = "create table p(a, b, c as (a + b), primary key(a, b)) without rowid; \
     create table ch(x, y, g as (x * 2), z, \
     foreign key(x, y) references p(a, b) on delete cascade); \
     create table w(id primary key, parent references w(id)) without rowid; \
     create table q(id integer primary key, v as (id * 2) virtual, k unique); \
     create table cq(r, s references q(k)); \
     insert into p(a, b) values(1, 2), (3, 4); \
     insert into ch(x, y, z) values(1, 2, 'a'), (3, 4, 'b'); \
     insert into w values(1, null), (2, 1), (3, 2); \
     insert into q(id, k) values(1, 10), (2, 20); insert into cq values(1, 10)";

/// Foreign keys over WITHOUT ROWID tables and tables with generated
/// columns (run with `PRAGMA foreign_keys=ON`).
const FK_CASES: &[Case] = &[
    Case {
        schema: S_FK,
        sql: "insert into ch(x, y, z) values(1, 2, 'c')",
        check: Some("select * from ch"),
    },
    Case {
        schema: S_FK,
        sql: "insert into ch(x, y, z) values(9, 9, 'c')",
        check: Some("select * from ch"),
    },
    Case {
        schema: S_FK,
        sql: "delete from p where a = 1",
        check: Some("select * from ch"),
    },
    Case {
        schema: S_FK,
        sql: "update p set b = 5 where a = 3",
        check: Some("select * from p"),
    },
    Case {
        schema: S_FK,
        sql: "delete from w where id = 2",
        check: Some("select * from w"),
    },
    Case {
        schema: S_FK,
        sql: "insert into w values(4, 3)",
        check: Some("select * from w"),
    },
    Case {
        schema: S_FK,
        sql: "insert into w values(5, 9)",
        check: Some("select * from w"),
    },
    Case {
        schema: S_FK,
        sql: "delete from w where id = 3",
        check: Some("select * from w"),
    },
    Case {
        schema: S_FK,
        sql: "delete from q where id = 1",
        check: Some("select * from q"),
    },
    Case {
        schema: S_FK,
        sql: "update q set k = 11 where id = 1",
        check: Some("select * from q"),
    },
    Case {
        schema: S_FK,
        sql: "insert into cq values(2, 20)",
        check: Some("select * from cq"),
    },
    Case {
        schema: S_FK,
        sql: "update ch set y = 4 where z = 'a'",
        check: Some("select * from ch"),
    },
];

/// A fresh temp database path.
fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-shapes-{}-{tag}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&p);
    p
}

/// The oracle's answer: `Ok(rows)` in `.mode quote`, or `Err(message)`.
fn oracle(db: &Path, sql: &str, quote: bool) -> Result<String, String> {
    oracle_fk(db, sql, quote, false)
}

/// [`oracle`], with `PRAGMA foreign_keys=ON` first when `fk`.
fn oracle_fk(db: &Path, sql: &str, quote: bool, fk: bool) -> Result<String, String> {
    let mut cmd = Command::new("sqlite3");
    if fk {
        cmd.arg("-cmd").arg("PRAGMA foreign_keys=ON");
    }
    if quote {
        cmd.arg("-cmd").arg(".mode quote");
    } else {
        cmd.arg("-cmd").arg(".explain off").arg("-list");
    }
    let out = cmd.arg(db).arg(sql).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    if let Some(line) = err.lines().next() {
        let msg = line
            .rsplit_once("command line argument: ")
            .map_or(line, |(_, m)| m);
        return Err(msg.to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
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

fn err_text(e: graphitesql::Error) -> String {
    let s = e.to_string();
    s.strip_prefix("error: ").unwrap_or(&s).to_string()
}

fn graphite_explain(conn: &Connection, sql: &str) -> Result<String, String> {
    let r = conn.query(&format!("EXPLAIN {sql}")).map_err(err_text)?;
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
    Ok(r.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| caret(field(v)))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn graphite_rows(conn: &mut Connection, sql: &str) -> Result<String, String> {
    let r = conn.query(sql).map_err(err_text)?;
    Ok(r.rows
        .iter()
        .map(|row| row.iter().map(quote).collect::<Vec<_>>().join(","))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn integrity_ok(db: &Path) -> bool {
    oracle(db, "PRAGMA integrity_check", true).is_ok_and(|s| s == "'ok'")
}

#[test]
fn shapes_match_sqlite() {
    run_cases("s", CASES, false);
}

#[test]
fn foreign_key_shapes_match_sqlite() {
    run_cases("fk", FK_CASES, true);
}

/// Run `cases` against `sqlite3` and graphite (with `PRAGMA
/// foreign_keys=ON` on both sides when `fk`).
fn run_cases(tag: &str, cases: &[Case], fk: bool) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let mut failures = Vec::new();
    for (i, c) in cases.iter().enumerate() {
        let odb = tmpdb(&format!("{tag}{i}-o"));
        let gdb = tmpdb(&format!("{tag}{i}-g"));
        oracle(&odb, c.schema, true).expect("schema");
        std::fs::copy(&odb, &gdb).unwrap();
        let mut conn = Connection::open(gdb.to_str().unwrap()).unwrap();
        // These are VM gates: run on the VM even under GRAPHITESQL_VM=0.
        conn.set_use_vm(true);
        if fk {
            conn.execute("PRAGMA foreign_keys=ON").unwrap();
        }
        let is_query = c.check.is_none();
        // EXPLAIN (on the untouched databases).
        let want_explain = oracle_fk(&odb, &format!("EXPLAIN {}", c.sql), false, fk);
        if want_explain.is_ok() {
            if !conn.vm_compiles(c.sql) {
                failures.push(format!("--- {}\nVM does not compile it", c.sql));
            }
            let got = graphite_explain(&conn, c.sql);
            if got != want_explain {
                failures.push(format!(
                    "--- EXPLAIN {}\n=== sqlite3:\n{want_explain:?}\n=== graphite:\n{got:?}",
                    c.sql
                ));
            }
        }
        // The statement itself.
        let want = oracle_fk(&odb, c.sql, true, fk);
        let got = if is_query {
            graphite_rows(&mut conn, c.sql)
        } else {
            conn.execute(c.sql).map(|_| String::new()).map_err(err_text)
        };
        match (&want, &got) {
            (Err(w), Err(g)) if w == g => {}
            (Ok(w), Ok(g)) if !is_query || w == g => {}
            _ => failures.push(format!(
                "--- {}\n=== sqlite3:\n{want:?}\n=== graphite:\n{got:?}",
                c.sql
            )),
        }
        if let Some(check) = c.check {
            let want = oracle(&odb, check, true);
            let got = graphite_rows(&mut conn, check);
            if want != got {
                failures.push(format!(
                    "--- {} ; {check}\n=== sqlite3:\n{want:?}\n=== graphite:\n{got:?}",
                    c.sql
                ));
            }
        }
        drop(conn);
        if !integrity_ok(&gdb) {
            failures.push(format!("--- {}\nintegrity_check failed", c.sql));
        }
        let _ = std::fs::remove_file(&odb);
        let _ = std::fs::remove_file(&gdb);
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Application-defined scalar functions (`register_function`, `nArg = -1`)
/// are in the VM's function catalogue: the statement compiles on the VM,
/// the call is an `OP_Function` (never factored out as a constant), and a
/// name the built-ins have keeps the built-in.
#[test]
fn app_functions_run_on_the_vm() {
    let mut c = Connection::open_memory().unwrap();
    c.set_use_vm(true);
    c.register_function("twice", |args| match args.first() {
        Some(Value::Integer(i)) => Ok(Value::Integer(i * 2)),
        _ => Ok(Value::Null),
    });
    c.execute("create table t(a)").unwrap();
    c.execute("insert into t values(1),(2),(3)").unwrap();
    for sql in [
        "select twice(a) from t",
        "select a from t where twice(a) > 2",
        "select twice(7)",
        "update t set a = twice(a) where a = 3",
    ] {
        assert!(c.vm_compiles(sql), "{sql}");
    }
    let r = c
        .query("select twice(a), twice(5) from t order by a")
        .unwrap();
    let got: Vec<Vec<Value>> = r.rows;
    assert_eq!(
        got,
        vec![
            vec![Value::Integer(2), Value::Integer(10)],
            vec![Value::Integer(4), Value::Integer(10)],
            vec![Value::Integer(6), Value::Integer(10)],
        ]
    );
    let r = c.query("explain select twice(a) from t").unwrap();
    assert!(
        r.rows
            .iter()
            .any(|row| row[1] == Value::Text("Function".into())
                && row[5] == Value::Text("twice(-1)".into())),
        "{:?}",
        r.rows
    );
    c.execute("update t set a = twice(a) where a = 3").unwrap();
    let r = c.query("select a from t order by a").unwrap();
    assert_eq!(r.rows.last().unwrap()[0], Value::Integer(6));
}
