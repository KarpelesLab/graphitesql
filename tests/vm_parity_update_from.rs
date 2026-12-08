//! Parity gates for `UPDATE … FROM` (update.c `updateFromSelect`: the joined
//! rows go through an ephemeral table filled by `sqlite3Select` with
//! `SRT_Upfrom`) and for row-value assignments `SET (a, b) = (x, y)` /
//! `SET (a, b) = (SELECT …)` (`sqlite3ExprListAppendVector`,
//! `TK_SELECT_COLUMN`) on the VM.
//!
//! * `explain_matches_sqlite`: `EXPLAIN` of every corpus statement must be
//!   byte-identical to the `sqlite3` 3.55.0 oracle's listing.
//! * `results_match_sqlite`: a script runs on the oracle and on graphite
//!   with the VM forced on; after every statement the outcome, `changes()`,
//!   and every table's content must agree, and the VM-written file must pass
//!   the oracle's `PRAGMA integrity_check`. Every script statement that is
//!   not a fixture (`insert …`) must compile on the VM unless listed in
//!   `NOT_YET`.
//!
//! `UPFROM_ONLY=<substring>` restricts both gates to matching statements.

#![cfg(feature = "std")]

use graphitesql::exec::eval::Params;
use graphitesql::{Connection, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

const SCHEMA: &[&str] = &[
    "create table t(a integer primary key, b, c)",
    "create table u(x, y, a)",
    "create index ux on u(x)",
    "create table w(k text primary key, v, n) without rowid",
    "create table w2(p, q, r, primary key(q, p)) without rowid",
    "create table ix(a, b, c)",
    "create index ixb on ix(b)",
    "create unique index ixc on ix(c)",
    "create view uv as select x, y, a from u where y > 0",
    "create table lg(op, oldb, newb)",
    "create table tr(a integer primary key, b)",
    "create trigger trb after update on tr begin insert into lg values('u', old.b, new.b); end",
    "create table st(a integer primary key, b int, c text) strict",
];

const CORPUS: &[&str] = &[
    // UPDATE … FROM a table.
    "update t set b = u.y from u where u.a = t.a",
    "update t set b = y, c = x from u where u.a = t.a",
    "update t set b = u.y from u",
    "update t set b = u.y from u where u.x = 1",
    "update t set a = u.x + 100 from u where u.a = t.a",
    "update t as z set b = u.y from u where u.a = z.a",
    "update or ignore t set b = u.y from u where u.a = t.a",
    // … a subquery / CTE / view.
    "update t set b = s.m from (select a, max(y) as m from u group by a) as s where s.a = t.a",
    "update t set c = d.y from (select * from u where y > 5) d where d.a = t.a",
    "with c(a, n) as (select a, count(*) from u group by a) update t set b = c.n from c where c.a = t.a",
    "update t set b = uv.y from uv where uv.a = t.a",
    // … into WITHOUT ROWID and indexed targets.
    "update w set v = u.y from u where u.x = w.n",
    "update w set k = 'z' || u.y from u where u.x = w.n",
    "update w2 set r = u.y from u where u.a = w2.p",
    "update ix set b = u.y from u where u.a = ix.a",
    "update ix set c = u.y + ix.a from u where u.a = ix.a",
    // … with triggers, STRICT, RETURNING.
    "update tr set b = u.y from u where u.a = tr.a",
    "update st set b = u.y, c = u.x from u where u.a = st.a",
    // Row-value assignments.
    "update t set (b, c) = (1, 2)",
    "update t set (b, c) = (c, b) where a = 1",
    "update t set (b, c) = (select x, y from u where u.a = t.a)",
    "update t set (c, b) = (select x, y from u where u.a = t.a) where a > 0",
    "update t set b = 5, (c, a) = (select 7, a + 10 from u where u.a = t.a)",
    "update t set (b, c) = (select max(x), min(y) from u)",
    "update t set (b) = (select y from u where u.a = t.a), c = 1",
    "update w set (v, n) = (select y, x from u where u.a = w.n)",
    "update tr set (b) = (select y from u where u.a = tr.a)",
    // Multi-row VALUES co-routines coded while the statement is parsed.
    "update t set b = 1 where a in (values (1), (2), (3))",
    "update t set b = (select max(column1) from (values (1), (2)))",
    "update t set b = v.column2 from (values (1, 'x'), (2, 'y')) as v where v.column1 = t.a",
    "delete from t where a in (values (1), (2))",
    "delete from t where exists (select 1 from (values (1), (2)) v where v.column1 = t.a)",
];

/// Statements allowed not to compile on the VM yet.
const NOT_YET: &[&str] = &[
    // A FROM clause with joins is an SF_NestedFrom subquery (not ported).
    "update t set b = u.y from t as t2, u where u.a = t2.a",
];

const TABLES: &[(&str, &str)] = &[
    ("t", "select rowid, * from t"),
    ("u", "select rowid, * from u"),
    ("w", "select * from w order by k"),
    ("w2", "select * from w2 order by q, p"),
    ("ix", "select rowid, * from ix"),
    ("lg", "select rowid, * from lg"),
    ("tr", "select rowid, * from tr"),
    ("st", "select rowid, * from st"),
];

const SCRIPT: &[&str] = &[
    "insert into t values(1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c')",
    "insert into u values(1, 100, 1), (2, 200, 2), (3, 300, 2), (4, -1, 3)",
    "insert into w values('k1', 1, 1), ('k2', 2, 2), ('k3', 3, 9)",
    "insert into w2 values(1, 'a', 0), (2, 'b', 0), (3, 'c', 0)",
    "insert into ix values(1, 1, 1), (2, 2, 2), (3, 3, 3)",
    "insert into tr values(1, 1), (2, 2), (9, 9)",
    "insert into st values(1, 1, 'x'), (2, 2, 'y')",
    "update t set b = u.y from u where u.a = t.a",
    "update t set b = y, c = x from u where u.a = t.a",
    "update t set b = u.y from u where u.x = 1",
    "update t as z set b = u.y from u where u.a = z.a",
    "update or ignore t set b = u.y from u where u.a = t.a",
    "update t set b = s.m from (select a, max(y) as m from u group by a) as s where s.a = t.a",
    "update t set c = d.y from (select * from u where y > 5) d where d.a = t.a",
    "with c(a, n) as (select a, count(*) from u group by a) update t set b = c.n from c where c.a = t.a",
    "update t set b = uv.y from uv where uv.a = t.a",
    "update t set a = u.x + 100 from u where u.a = t.a",
    "update w set v = u.y from u where u.x = w.n",
    "update w set k = 'z' || u.y from u where u.x = w.n",
    "update w2 set r = u.y from u where u.a = w2.p",
    "update ix set b = u.y from u where u.a = ix.a",
    "update ix set c = u.y + ix.a from u where u.a = ix.a",
    "update ix set c = 5 from u where u.a = ix.a",
    "update tr set b = u.y from u where u.a = tr.a",
    "update st set b = u.y, c = u.x from u where u.a = st.a",
    "update st set b = 'q' from u where u.a = st.a",
    "update t set b = u.y from t as t2, u where u.a = t2.a",
    "update t set b = 1 from t",
    "update t as z set b = 1 from t as z",
    "update t set b = u.y from u",
    "update t set (b, c) = (1, 2)",
    "update t set (b, c) = (c, b) where a = 101",
    "update t set (b, c) = (select x, y from u where u.a = t.a)",
    "update t set (c, b) = (select x, y from u where u.a = t.a) where a > 0",
    "update t set b = 5, (c, a) = (select 7, a + 10 from u where u.a = t.a)",
    "update t set (b, c) = (select max(x), min(y) from u)",
    "update t set (b) = (select y from u where u.a = t.a), c = 1",
    "update t set (b, c) = (select x from u)",
    "update t set (b, c) = (select * from u)",
    "update w set (v, n) = (select y, x from u where u.a = w.n)",
    "update tr set (b) = (select y from u where u.a = tr.a)",
    "update t set b = 1 where a in (values (101), (2), (3))",
    "update t set b = (select max(column1) from (values (1), (2)))",
    "update t set b = v.column2 from (values (101, 'x'), (2, 'y')) as v where v.column1 = t.a",
    "delete from t where exists (select 1 from (values (1), (2)) v where v.column1 = t.a)",
    "delete from t where a in (values (101), (2))",
];

fn selected(sql: &str) -> bool {
    std::env::var("UPFROM_ONLY").map_or(true, |o| sql.contains(&o))
}

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-upfrom-{}-{tag}.db",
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
    if !conn.vm_compiles(sql) {
        return "(does not compile on the VM)".into();
    }
    let r = match conn.query(&format!("EXPLAIN {sql}")) {
        Ok(r) => r,
        Err(e) => return format!("error: {e}"),
    };
    r.rows
        .iter()
        .map(|row| row.iter().map(field).collect::<Vec<_>>().join("|"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn explain_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb("explain");
    let st = Command::new("sqlite3")
        .arg(&db)
        .arg(SCHEMA.join(";\n"))
        .status()
        .unwrap();
    assert!(st.success());
    let mut failures = Vec::new();
    for sql in CORPUS.iter().filter(|s| selected(s)) {
        let want = oracle_explain(&db, sql);
        let got = graphite_explain(&db, sql);
        if NOT_YET.contains(sql) && got == "(does not compile on the VM)" {
            continue;
        }
        if want != got {
            failures.push(format!(
                "--- {sql}\n=== sqlite3:\n{want}\n=== graphite:\n{got}\n"
            ));
        }
    }
    let _ = std::fs::remove_file(&db);
    assert!(
        failures.is_empty(),
        "{} of {} statements differ:\n{}",
        failures.len(),
        CORPUS.len(),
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

/// Outcome of a statement: `ok:<changes()>` or `error: <message>`.
fn oracle_run(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg(db)
        .arg(format!("{sql}; select 'ok:' || changes()"))
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    if let Some(l) = err.lines().next() {
        // `Error: in prepare, <msg>` / `Error: stepping, <msg> (19)`.
        let l = l
            .split_once("command line argument: ")
            .map_or(l, |(_, m)| m);
        let m = l
            .trim_start_matches("Error: ")
            .trim_start_matches("in prepare, ")
            .trim_start_matches("stepping, ");
        let m = m.rsplit_once(" (").map_or(m, |(a, b)| {
            if b.trim_end_matches(')').parse::<i32>().is_ok() {
                a
            } else {
                m
            }
        });
        return format!("error: {m}");
    }
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

fn oracle_rows(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".mode quote")
        .arg(db)
        .arg(sql)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

fn graphite_run(conn: &mut Connection, sql: &str) -> String {
    match conn.execute_params(sql, &Params::default()) {
        Ok(n) => format!("ok:{n}"),
        Err(e) => {
            let s = e.to_string();
            let m = s
                .strip_prefix("error: ")
                .or_else(|| s.strip_prefix("SQL error: "))
                .unwrap_or(&s);
            format!("error: {m}")
        }
    }
}

fn graphite_dump(conn: &Connection) -> String {
    TABLES
        .iter()
        .map(|(t, q)| {
            let rows = match conn.query(q) {
                Ok(r) => r
                    .rows
                    .iter()
                    .map(|row| row.iter().map(quote).collect::<Vec<_>>().join(","))
                    .collect::<Vec<_>>()
                    .join("\n"),
                Err(e) => format!("error: {e}"),
            };
            format!("{t}:\n{rows}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn oracle_dump(db: &Path) -> String {
    TABLES
        .iter()
        .map(|(t, q)| format!("{t}:\n{}", oracle_rows(db, q)))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn results_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let (odb, vdb) = (tmpdb("oracle"), tmpdb("vm"));
    let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
    vm.set_use_vm(true);
    for ddl in SCHEMA {
        assert!(oracle_run(&odb, ddl).starts_with("ok"), "{ddl}");
        vm.execute(ddl).unwrap();
    }
    let mut failures = Vec::new();
    let mut on_vm = 0;
    for sql in SCRIPT
        .iter()
        .filter(|s| s.starts_with("insert") || selected(s))
    {
        let fixture = sql.starts_with("insert");
        if vm.vm_compiles(sql) {
            on_vm += 1;
        } else if !fixture && !NOT_YET.contains(sql) {
            // A statement SQLite rejects at prepare time does not compile
            // either: it must then report the oracle's error below.
            if !oracle_run(&odb, &format!("explain {sql}")).starts_with("error") {
                failures.push(format!("--- {sql}\nVM does not compile it"));
            }
        }
        let want = oracle_run(&odb, sql);
        let got = graphite_run(&mut vm, sql);
        if want != got {
            failures.push(format!("--- {sql}\nsqlite3: {want}\nvm:      {got}"));
        }
        let ic = oracle_rows(&vdb, "pragma integrity_check");
        if ic != "'ok'" {
            failures.push(format!(
                "--- after {sql}\nintegrity_check of the VM database: {ic}"
            ));
            break;
        }
        let (dv, dor) = (graphite_dump(&vm), oracle_dump(&odb));
        if dv != dor {
            failures.push(format!("--- after {sql}\nsqlite3:\n{dor}\nvm:\n{dv}"));
            break;
        }
    }
    drop(vm);
    for p in [&odb, &vdb] {
        let _ = std::fs::remove_file(p);
    }
    assert!(
        failures.is_empty(),
        "{} failures ({on_vm} of {} statements ran on the VM):\n{}",
        failures.len(),
        SCRIPT.len(),
        failures.join("\n")
    );
    eprintln!("{on_vm} of {} statements ran on the VM", SCRIPT.len());
}
