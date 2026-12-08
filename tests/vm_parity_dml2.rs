//! Parity gates for the second DML package: schema objects (partial and
//! expression indexes, generated columns, WITHOUT ROWID tables, the
//! "INTEGER PRIMARY KEY DESC" quirk) and the INSERT/UPDATE/DELETE features
//! built on them (index maintenance, `sqlite3ComputeGeneratedColumns`,
//! UPDATE with REPLACE / STRICT / CHECK, UPSERT `DO UPDATE`, UPDATE and
//! DELETE `RETURNING`).
//!
//! * `explain_matches_sqlite`: `EXPLAIN` of every corpus statement must be
//!   byte-identical to the `sqlite3` 3.55.0 oracle's listing.
//! * `results_match_sqlite`: a DML script runs on the oracle and on
//!   graphite with the VM forced on; after every statement the outcome,
//!   `changes()`, and every table's content must agree, and the VM-written
//!   file must pass the oracle's `PRAGMA integrity_check`. Every script
//!   statement that is not a fixture must compile on the VM (unless listed
//!   in `NOT_YET`).
//!
//! `DML2_ONLY=<substring>` restricts both gates to matching statements
//! (debugging aid).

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

/// The schema both gates run against.
const SCHEMA: &[&str] = &[
    // Partial and expression indexes.
    "create table pi(a, b, c, d)",
    "create index pib on pi(b) where c > 5",
    "create index pie on pi(a+b)",
    "create table pu(a integer primary key, b, c)",
    "create unique index pub on pu(b) where c is not null",
    "create unique index puc on pu(lower(c))",
    // Generated columns.
    "create table g(a integer primary key, b, c as (a + b) stored, d as (b * 2), e text)",
    "create table gs(x int, y as (x || 'y') stored, z real as (x / 2) stored, w)",
    "create table gv(p, q as (p + 1), r, s as (q * 10) stored)",
    "create index gvr on gv(r)",
    "create table gn(a, b as (a * 3) not null, c)",
    // WITHOUT ROWID tables.
    "create table w1(a text primary key, b, c) without rowid",
    "create table w2(a, b unique, c, primary key(c, a)) without rowid",
    "create table w3(id integer primary key, v) without rowid",
    "create index w2b on w2(b, c)",
    // INTEGER PRIMARY KEY DESC is not a rowid alias; PRIMARY KEY(a DESC) is.
    "create table dp(a integer primary key desc, b)",
    "create table dq(a integer, b, primary key(a desc))",
    // UPSERT targets.
    "create table up(a integer primary key, b unique, c)",
    "create table up2(x, y, z, n default 0, unique(x, y))",
    // UPDATE on CHECK / STRICT / REPLACE tables.
    "create table ck(a, b check(b > 0), c)",
    "create table st(a int, b text, c any) strict",
    "create table rp(a integer primary key, b unique on conflict replace, c)",
    "create table rq(a integer primary key on conflict replace, b, c unique)",
    // RETURNING.
    "create table rt(a integer primary key, b, c)",
];

/// The statements whose bytecode must match.
const CORPUS: &[&str] = &[
    // Partial / expression index maintenance.
    "delete from pi",
    "insert into pi values(1, 2, 3, 4)",
    "insert into pi(a, c) values(5, 9)",
    "insert or replace into pi values(1, 2, 3, 4)",
    "insert into pu values(null, 1, 'x')",
    "insert or replace into pu values(1, 2, 'X')",
    "insert or ignore into pu(b, c) values(5, 'q')",
    // Generated columns.
    "insert into g(b, e) values(3, 'x')",
    "insert into g values(1, 2, 'z')",
    "insert into g(a, b) values(null, 7)",
    "insert into gs(x, w) values(4, 'w')",
    "insert into gs values(5, 6)",
    "insert into gv(p, r) values(1, 2)",
    "insert into gn(a, c) values(1, 2)",
    "insert or ignore into gn(a, c) values(null, 2)",
    "insert into gv default values",
    "delete from g",
    // WITHOUT ROWID.
    "insert into w1 values('a', 1, 2)",
    "insert into w1(a) values('b')",
    "insert or replace into w1 values('a', 3, 4)",
    "insert or ignore into w1 values('a', 3, 4)",
    "insert into w2 values(1, 2, 3)",
    "insert or replace into w2 values(1, 2, 3)",
    "insert into w3 values(1, 'x')",
    "insert into w3(v) values('y')",
    "delete from w1",
    "delete from w2",
    // INTEGER PRIMARY KEY DESC.
    "insert into dp values(1, 2)",
    "insert into dq values(1, 2)",
    "insert into dq(b) values(3)",
    "delete from dp",
    // UPDATE.
    "update pi set d = 3 where rowid = 1",
    "update pi set b = 5",
    "update pi set c = 1 where rowid = 2",
    "update pu set c = 'y' where a = 1",
    "update or replace pu set b = 2 where a = 1",
    "update g set b = 10 where a = 1",
    "update g set b = b + 1",
    "update g set e = 'q'",
    "update gs set x = 7",
    "update gs set w = 1",
    "update gv set p = 5 where rowid = 1",
    "update gv set r = 3",
    "update gn set a = 4",
    "update ck set b = 2",
    "update ck set a = 1",
    "update st set a = 3",
    "update st set b = 5 where rowid = 1",
    "update rp set b = 1 where a = 2",
    "update rq set a = 1 where a = 2",
    "update rq set c = 1",
    "update dp set b = 1 where a = 1",
    "update dq set b = 1 where a = 1",
    // RETURNING.
    "update rt set b = b + 1 returning *",
    "update rt set a = a + 10 where a = 1 returning a, b",
    "delete from rt where a = 1 returning *",
    "delete from rt returning a",
    // UPSERT.
    "insert into up values(1, 2, 3) on conflict(a) do update set c = excluded.c",
    "insert into up values(1, 2, 3) on conflict(b) do update set c = excluded.c + c where c < 10",
    "insert into up values(1, 2, 3) on conflict(b) do nothing on conflict(a) do update set b = excluded.b",
    "insert into up values(1, 2, 3) on conflict do update set c = 0",
    "insert into up2(x, y, z) values(1, 2, 3) on conflict(x, y) do update set n = n + 1",
    "insert into up2(x, y, z) values(1, 2, 3) on conflict(y, x) do update set z = excluded.z returning *",
    "insert into pu values(1, 2, 'x') on conflict(b) where c is not null do update set c = 'z'",
    "insert into g(a, b) values(1, 5) on conflict(a) do update set b = excluded.b + 1",
    "insert into w1 values('a', 1, 2) on conflict(a) do update set b = excluded.b",
    "insert into w2 values(1, 2, 3) on conflict(b) do update set a = 9",
];

/// Corpus/script statements allowed not to compile on the VM yet (when they
/// do compile they must still match).
const NOT_YET: &[&str] = &[
    // The planner does not use partial/expression indexes yet
    // (whereUsablePartialIndex), and refuses VIRTUAL columns with indexes
    // (the covering-index rewrite would need sqlite3StorageColumnToTable).
    "update pi set b = 5",
    "update gv set p = 5 where rowid = 1",
    "update gv set r = 3",
    // UPDATE of a WITHOUT ROWID table: OP_IdxInsert of the runtime does not
    // overwrite an entry with the same PRIMARY KEY yet.
    "insert into w1 values('a', 1, 2) on conflict(a) do update set b = excluded.b",
    "insert into w1 values('a', 5, 2) on conflict(a) do update set b = excluded.b",
    "insert into w2 values(1, 2, 3) on conflict(b) do update set a = 9",
    "insert into w2 values(4, 2, 5) on conflict(b) do update set a = 9",
    // Errors raised by the code generator (the legacy engine reports them).
    "update g set c = 1",
];

/// Tables dumped after every statement.
const TABLES: &[(&str, &str)] = &[
    ("pi", "select rowid, * from pi"),
    ("pu", "select rowid, * from pu"),
    ("g", "select rowid, * from g"),
    ("gs", "select rowid, * from gs"),
    ("gv", "select rowid, * from gv"),
    ("gn", "select rowid, * from gn"),
    ("w1", "select * from w1 order by a"),
    ("w2", "select * from w2 order by c, a"),
    ("w3", "select * from w3 order by id"),
    ("dp", "select rowid, * from dp"),
    ("dq", "select rowid, * from dq"),
    ("up", "select rowid, * from up"),
    ("up2", "select rowid, * from up2"),
    ("ck", "select rowid, * from ck"),
    ("st", "select rowid, * from st"),
    ("rp", "select rowid, * from rp"),
    ("rq", "select rowid, * from rq"),
    ("rt", "select rowid, * from rt"),
];

/// The result script (fixtures start with `insert` and need not run on
/// the VM).
const SCRIPT: &[&str] = &[
    // Partial / expression indexes.
    "insert into pi values(1, 2, 3, 4)",
    "insert into pi values(2, 3, 9, 4)",
    "insert into pi(a, c) values(5, 9)",
    "insert or replace into pi values(1, 2, 3, 4)",
    "insert into pu values(null, 1, 'x')",
    "insert into pu values(null, 1, null)",
    "insert into pu values(null, 2, 'X')",
    "insert or replace into pu values(1, 2, 'X')",
    "insert or ignore into pu(b, c) values(5, 'q')",
    "insert or ignore into pu(b, c) values(9, 'Q')",
    "delete from pi",
    // Generated columns.
    "insert into g(b, e) values(3, 'x')",
    "insert into g values(1, 2, 'z')",
    "insert into g(a, b) values(null, 7)",
    "insert into gs(x, w) values(4, 'w')",
    "insert into gs values(5, 6)",
    "insert into gv(p, r) values(1, 2)",
    "insert into gv default values",
    "insert into gn(a, c) values(1, 2)",
    "insert into gn(a, c) values(null, 2)",
    "insert or ignore into gn(a, c) values(null, 2)",
    "delete from g",
    // WITHOUT ROWID.
    "insert into w1 values('a', 1, 2)",
    "insert into w1(a) values('b')",
    "insert into w1 values('a', 9, 9)",
    "insert or replace into w1 values('a', 3, 4)",
    "insert or ignore into w1 values('a', 5, 6)",
    "insert into w2 values(1, 2, 3)",
    "insert into w2 values(4, 2, 5)",
    "insert or replace into w2 values(1, 2, 3)",
    "insert or replace into w2 values(7, 2, 8)",
    "insert into w3 values(1, 'x')",
    "insert into w3(v) values('y')",
    "delete from w1",
    "delete from w2",
    // INTEGER PRIMARY KEY DESC.
    "insert into dp values(1, 2)",
    "insert into dp values(1, 3)",
    "insert into dq values(1, 2)",
    "insert into dq(b) values(3)",
    "delete from dp",
    // UPDATE.
    "insert into pi values(1, 2, 3, 4)",
    "insert into pi values(2, 3, 9, 4)",
    "update pi set d = 3 where rowid = 1",
    "update pi set b = 5",
    "update pi set c = 1 where rowid = 2",
    "insert into pu values(null, 1, 'x')",
    "insert into pu values(null, 2, 'y')",
    "update pu set c = 'y' where a = 1",
    "update pu set c = 'Q' where a = 1",
    "update or replace pu set b = 2 where a = 1",
    "insert into g(b, e) values(3, 'x')",
    "update g set b = 10 where a = 1",
    "update g set b = b + 1",
    "update g set e = 'q'",
    "update g set c = 1",
    "insert into gs(x, w) values(4, 'w')",
    "update gs set x = 7",
    "update gs set w = 1",
    "insert into gv(p, r) values(1, 2)",
    "update gv set p = 5 where rowid = 1",
    "update gv set r = 3",
    "update gn set a = 4",
    "update gn set a = null",
    "insert into ck values(1, 1, 1)",
    "update ck set b = 2",
    "update ck set b = 0",
    "update ck set a = 1",
    "insert into st values(1, 'a', 2)",
    "update st set a = 3",
    "update st set a = 'x'",
    "update st set b = 5 where rowid = 1",
    "insert into rp values(1, 1, 1)",
    "insert into rp values(2, 2, 2)",
    "update rp set b = 1 where a = 2",
    "insert into rq values(1, 1, 1)",
    "insert into rq values(2, 2, 2)",
    "update rq set a = 1 where a = 2",
    "update rq set c = 1",
    "update dp set b = 1 where a = 1",
    "insert into dq values(1, 2)",
    "update dq set b = 1 where a = 1",
    // RETURNING.
    "insert into rt values(1, 1, 1)",
    "insert into rt values(2, 2, 2)",
    "update rt set b = b + 1 returning *",
    "update rt set a = a + 10 where a = 1 returning a, b",
    "delete from rt where a = 2 returning *",
    "delete from rt returning a",
    // UPSERT.
    "insert into up values(1, 2, 3) on conflict(a) do update set c = excluded.c",
    "insert into up values(1, 2, 4) on conflict(a) do update set c = excluded.c",
    "insert into up values(5, 2, 3) on conflict(b) do update set c = excluded.c + c where c < 10",
    "insert into up values(5, 2, 30) on conflict(b) do update set c = excluded.c + c where c < 10",
    "insert into up values(5, 2, 30) on conflict(b) do update set c = excluded.c + c where c < 10",
    "insert into up values(1, 7, 3) on conflict(b) do nothing on conflict(a) do update set b = excluded.b",
    "insert into up values(9, 7, 3) on conflict(b) do nothing on conflict(a) do update set b = excluded.b",
    "insert into up values(9, 8, 3) on conflict do update set c = 0",
    "insert into up values(9, 7, 3) on conflict do update set c = 0",
    "insert into up values(10, 7, 3) on conflict do update set c = 0",
    "insert into up2(x, y, z) values(1, 2, 3) on conflict(x, y) do update set n = n + 1",
    "insert into up2(x, y, z) values(1, 2, 3) on conflict(x, y) do update set n = n + 1",
    "insert into up2(x, y, z) values(1, 2, 5) on conflict(y, x) do update set z = excluded.z returning *",
    "delete from pu",
    "insert into pu values(1, 2, 'x') on conflict(b) where c is not null do update set c = 'z'",
    "insert into pu values(3, 2, 'w') on conflict(b) where c is not null do update set c = 'z'",
    "insert into g(a, b) values(1, 5) on conflict(a) do update set b = excluded.b + 1",
    "insert into g(a, b) values(1, 5) on conflict(a) do update set b = excluded.b + 1",
    "insert into w1 values('a', 1, 2) on conflict(a) do update set b = excluded.b",
    "insert into w1 values('a', 5, 2) on conflict(a) do update set b = excluded.b",
    "insert into w2 values(1, 2, 3) on conflict(b) do update set a = 9",
    "insert into w2 values(4, 2, 5) on conflict(b) do update set a = 9",
];

fn only() -> Option<String> {
    std::env::var("DML2_ONLY").ok()
}

fn selected(sql: &str) -> bool {
    only().is_none_or(|o| sql.contains(&o))
}

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("graphite-vm-dml2-{}-{tag}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

fn oracle_explain(db: &Path, sql: &str, pragma: Option<&str>) -> String {
    let mut cmd = Command::new("sqlite3");
    if let Some(pr) = pragma {
        cmd.arg("-cmd").arg(pr);
    }
    let out = cmd
        .arg("-cmd")
        .arg(".explain off")
        .arg("-list")
        .arg(db)
        .arg(format!("EXPLAIN {sql}"))
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

fn graphite_explain(db: &Path, sql: &str, pragma: Option<&str>) -> String {
    let mut conn = Connection::open(db.to_str().unwrap()).unwrap();
    if let Some(pr) = pragma {
        conn.execute(pr).unwrap();
    }
    if !conn.vm_compiles(sql) {
        return "(does not compile on the VM)".into();
    }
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
        let want = oracle_explain(&db, sql, None);
        let got = graphite_explain(&db, sql, None);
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

/// `PRAGMA ignore_check_constraints=ON` (`SQLITE_IgnoreChecks`): the CHECK
/// constraints are not coded, so the programs differ from the default ones.
#[test]
fn explain_matches_sqlite_ignore_checks() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    const STMTS: &[&str] = &[
        "insert into ck values(1, 0, 2)",
        "insert or ignore into ck values(1, 0, 2)",
        "update ck set b = 0",
        "update ck set a = 1",
        "insert into up values(1, 2, 3) on conflict(a) do update set c = excluded.c",
    ];
    let db = tmpdb("explain-ic");
    let st = Command::new("sqlite3")
        .arg(&db)
        .arg(SCHEMA.join(";\n"))
        .status()
        .unwrap();
    assert!(st.success());
    let pragma = "pragma ignore_check_constraints=1";
    let mut failures = Vec::new();
    for sql in STMTS {
        for pr in [None, Some(pragma)] {
            let want = oracle_explain(&db, sql, pr);
            let got = graphite_explain(&db, sql, pr);
            if want != got {
                failures.push(format!(
                    "--- {sql} ({pr:?})\n=== sqlite3:\n{want}\n=== graphite:\n{got}\n"
                ));
            }
        }
    }
    let _ = std::fs::remove_file(&db);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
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

/// Outcome of a statement: rows (for RETURNING), `ok:<changes()>`, or
/// `error`.
fn oracle_run(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".mode quote")
        .arg(db)
        .arg(format!("{sql}; select 'ok:' || changes()"))
        .output()
        .unwrap();
    if !out.status.success() || !out.stderr.is_empty() {
        return "error".into();
    }
    String::from_utf8_lossy(&out.stdout)
        .trim_end()
        .lines()
        .map(|l| {
            if l.starts_with("'ok:") {
                l.trim_matches('\'')
            } else {
                l
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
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
    if sql.contains(" returning ") {
        // UPDATE/DELETE … RETURNING compile on the VM, but the router still
        // runs them on the legacy engine.
        return match conn.execute_returning(sql, &Params::default()) {
            Ok(r) => {
                let mut lines: Vec<String> = r
                    .rows
                    .iter()
                    .map(|row| row.iter().map(quote).collect::<Vec<_>>().join(","))
                    .collect();
                let n = conn
                    .query("select changes()")
                    .map(|r| quote(&r.rows[0][0]))
                    .unwrap_or_default();
                lines.push(format!("ok:{n}"));
                lines.join("\n")
            }
            Err(e) => format!("error ({e})"),
        };
    }
    match conn.execute(sql) {
        Ok(n) => format!("ok:{n}"),
        Err(e) => format!("error ({e})"),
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
        .map(|(t, q)| {
            let rows = oracle_rows(db, q);
            format!("{t}:\n{rows}")
        })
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
    for sql in SCRIPT {
        if vm.vm_compiles(sql) {
            on_vm += 1;
        } else if !NOT_YET.contains(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
        }
        let want = oracle_run(&odb, sql);
        let got = graphite_run(&mut vm, sql);
        let ok = if want == "error" {
            got.starts_with("error")
        } else {
            want == got
        };
        if !ok {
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
    let ic = oracle_rows(&vdb, "pragma integrity_check");
    if ic != "'ok'" {
        failures.push(format!("integrity_check of the VM database: {ic}"));
    }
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
