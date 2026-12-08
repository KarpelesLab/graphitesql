//! Parity gates for the VM's triggers and foreign keys (ports of trigger.c,
//! fkey.c and the `OP_Program` machinery of vdbe.c):
//!
//! * `trigger_explain_matches_sqlite`: `EXPLAIN` of every corpus statement
//!   (main program and trigger sub-programs) must be byte-identical to the
//!   `sqlite3` 3.55.0 oracle's listing.
//! * `trigger_results_match_sqlite_and_legacy`: a DML script runs on the
//!   oracle, on graphite with the VM forced on, and on graphite's legacy
//!   engine; after every statement the outcome, `changes()`, and every
//!   table's content must agree, and the VM-written file must pass the
//!   oracle's `PRAGMA integrity_check`. Every script statement must compile
//!   on the VM (unless listed in `LEGACY_OK`).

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

/// The schema both gates run against.
const SCHEMA: &[&str] = &[
    "create table t(a integer primary key, b, c text)",
    "create index tb on t(b)",
    "create table log(id integer primary key, ev text, x, y)",
    "create table u(x int, y real, z)",
    "create table cnt(k text primary key, n int)",
    "insert into cnt values('u', 0)",
    // INSERT triggers: BEFORE / AFTER, WHEN, RAISE, nested.
    "create trigger t_ai after insert on t begin insert into log(ev, x, y) values('t+', new.a, new.b); end",
    "create trigger t_bi before insert on t when new.b < 0 begin select raise(abort, 'negative b'); end",
    "create trigger t_bi2 before insert on t when new.c = 'skip' begin select raise(ignore); end",
    // UPDATE triggers: UPDATE OF, old/new, RAISE(IGNORE) in BEFORE.
    "create trigger t_au after update of b on t begin insert into log(ev, x, y) values('tb', old.b, new.b); end",
    "create trigger t_bu before update on t when new.c = 'frozen' or old.c = 'frozen' begin select raise(ignore); end",
    // DELETE triggers.
    "create trigger t_bd before delete on t begin insert into log(ev, x, y) values('t-', old.a, old.c); end",
    "create trigger t_ad after delete on t when old.b > 100 begin select raise(fail, 'big b'); end",
    // u: a trigger whose body updates another table (nested statements).
    "create trigger u_ai after insert on u begin update cnt set n = n + 1 where k = 'u'; delete from log where ev = 'u-'; end",
    "create trigger u_ad after delete on u begin insert into log(ev, x, y) values('u-', old.x, old.y); update cnt set n = n - 1 where k = 'u'; end",
    "create trigger u_bu before update of y on u begin insert into log(ev, x, y) values('uy', old.y, new.y); end",
    // A trigger that fires another trigger (cnt's triggers on log).
    "create table w(a, b)",
    "create trigger w_ai after insert on w begin insert into u values(new.a, new.b, 'w'); end",
    "create trigger w_bd before delete on w begin delete from u where x = old.a; end",
    // Self-recursion (fires once without recursive_triggers).
    "create table r(n int)",
    "create trigger r_ai after insert on r when new.n < 5 begin insert into r values(new.n + 1); end",
    // RAISE(ROLLBACK).
    "create table rb(a)",
    "create trigger rb_bi before insert on rb when new.a = 'boom' begin select raise(rollback, 'rolled back'); end",
    // Trigger steps with their own ON CONFLICT.
    "create table q(a integer primary key, b unique)",
    "create table qs(a, b)",
    "create trigger qs_ai after insert on qs begin insert or replace into q values(new.a, new.b); insert or ignore into q values(new.a + 100, new.b); end",
    // REPLACE deleting rows through DELETE triggers (with recursive
    // triggers), UPSERT DO UPDATE and RETURNING next to row triggers.
    "create table ru(a integer primary key, b unique, c)",
    "create trigger ru_ai after insert on ru begin insert into log(ev, x, y) values('ru+', new.a, new.b); end",
    "create trigger ru_au after update on ru begin insert into log(ev, x, y) values('ru~', old.c, new.c); end",
    "create trigger ru_bd before delete on ru begin insert into log(ev, x, y) values('ru-', old.a, old.b); end",
];

/// The statements whose bytecode must match.
const CORPUS: &[&str] = &[
    "insert into t values(1, 2, 'x')",
    "insert into t(b, c) values(5, 'y')",
    "insert into t values(null, 3, 'z'), (7, 4, 'w')",
    "insert or ignore into t values(1, 2, 'x')",
    "insert or replace into t values(1, 2, 'x')",
    "update t set b = b + 1",
    "update t set c = 'k' where a = 3",
    "update t set b = 9, c = 'q' where a > 2",
    "update t set a = a + 10 where a = 1",
    "update or ignore t set c = 'f'",
    "delete from t where a = 1",
    "delete from t",
    "delete from t where b > 3",
    "insert into u values(1, 2.5, 'a')",
    "update u set y = y * 2",
    "update u set z = 'n'",
    "delete from u where x = 1",
    "delete from u",
    "insert into w values(1, 2)",
    "delete from w",
    "insert into r values(1)",
    "insert into rb values('boom')",
    "insert into qs values(1, 2)",
    "insert into log(ev) values('plain')",
    "insert or replace into ru values(1, 2, 'r')",
    "insert into ru values(5, 2, 'x') on conflict(b) do update set c = excluded.c",
    "insert into ru values(5, 2, 'x') on conflict(b) do update set c = 'u' returning *",
    "update ru set c = 'v' returning a, c",
    "delete from ru returning a",
    "insert into ru values(1, 2, 'x') returning b",
];

/// Corpus/script statements allowed not to compile on the VM yet (when they
/// do compile they must still match).
const NOT_YET: &[&str] = &[];

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-trigger-{}-{tag}.db",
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

fn graphite_explain(db: &Path, sql: &str) -> String {
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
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

fn create_schema(db: &Path, schema: &[&str]) {
    let st = Command::new("sqlite3")
        .arg(db)
        .arg(schema.join(";\n"))
        .status()
        .unwrap();
    assert!(st.success());
}

fn explain_corpus(schema: &[&str], corpus: &[&str], pragmas: &str, tag: &str) -> Vec<String> {
    let db = tmpdb(tag);
    create_schema(&db, schema);
    let mut failures = Vec::new();
    for sql in corpus {
        let want = if pragmas.is_empty() {
            oracle_explain(&db, sql)
        } else {
            let out = Command::new("sqlite3")
                .arg("-cmd")
                .arg(".explain off")
                .arg("-list")
                .arg(&db)
                .arg(format!("{pragmas}; EXPLAIN {sql}"))
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim_end().to_string()
        };
        let got = if pragmas.is_empty() {
            graphite_explain(&db, sql)
        } else {
            let mut conn = Connection::open(db.to_str().unwrap()).unwrap();
            for p in pragmas.split(';') {
                conn.execute(p).unwrap();
            }
            graphite_explain_conn(&conn, sql)
        };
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
    failures
}

fn graphite_explain_conn(conn: &Connection, sql: &str) -> String {
    if !conn.vm_compiles(sql) {
        return "(does not compile on the VM)".into();
    }
    let r = match conn.query(&format!("EXPLAIN {sql}")) {
        Ok(r) => r,
        Err(e) => return format!("error: {e}"),
    };
    r.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| match v {
                    Value::Null => String::new(),
                    Value::Integer(i) => i.to_string(),
                    Value::Real(r) => r.to_string(),
                    Value::Text(t) => String::from_utf8_lossy(t.as_bytes()).into_owned(),
                    Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn trigger_explain_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let mut failures = explain_corpus(SCHEMA, CORPUS, "", "explain");
    failures.extend(explain_corpus(
        SCHEMA,
        RECURSIVE_CORPUS,
        "pragma recursive_triggers = 1",
        "explain-rec",
    ));
    let n = CORPUS.len() + RECURSIVE_CORPUS.len();
    assert!(
        failures.is_empty(),
        "{} of {n} statements differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Statements listed with `PRAGMA recursive_triggers = 1`.
const RECURSIVE_CORPUS: &[&str] = &[
    "insert into r values(1)",
    "insert into w values(1, 2)",
    "insert or replace into ru values(1, 2, 'r')",
    "insert into ru values(1, 3, 'r')",
    "update or replace ru set b = 3 where a = 1",
    "update or replace ru set a = 4 where b = 2",
];

/// Tables dumped (in rowid order) after every statement.
const TABLES: &[&str] = &["t", "log", "u", "cnt", "w", "r", "rb", "q", "qs", "ru"];

/// The script. Every DML statement must compile on the VM.
const SCRIPT: &[&str] = &[
    "insert into t values(1, 2, 'x')",
    "insert into t(b, c) values(5, 'y')",
    "insert into t values(null, 3, 'z'), (7, 4, 'w')",
    "insert into t values(8, -1, 'neg')",
    "insert into t values(9, 1, 'skip')",
    "insert or ignore into t values(1, 2, 'x')",
    "insert or replace into t values(1, 20, 'x2')",
    "update t set b = b + 1",
    "update t set c = 'k' where a = 3",
    "update t set c = 'frozen' where a = 7",
    "update t set b = 99 where a = 7",
    "update t set b = 9, c = 'q' where a > 2",
    "update t set a = a + 10 where a = 1",
    "update or ignore t set c = 'f'",
    "update t set b = 200 where a = 2",
    "delete from t where a = 2",
    "delete from t where a = 11",
    "delete from t where b > 3",
    "delete from t",
    "insert into u values(1, 2.5, 'a')",
    "insert into u values(2, 3, 'b')",
    "update u set y = y * 2",
    "update u set z = 'n'",
    "delete from u where x = 1",
    "insert into w values(1, 2)",
    "insert into w values(3, 4)",
    "delete from w where a = 1",
    "delete from w",
    "delete from u",
    "insert into r values(1)",
    "insert into rb values('ok')",
    "insert into rb values('boom')",
    "insert into qs values(1, 2)",
    "insert into qs values(3, 2)",
    "insert into log(ev) values('plain')",
    "insert into ru values(1, 2, 'a'), (2, 3, 'b')",
    "insert or replace into ru values(3, 2, 'c')",
    "insert into ru values(4, 3, 'd') on conflict(b) do update set c = excluded.c",
    "update or replace ru set b = 2 where a = 2",
];

/// Script statements the VM declines today (they run on legacy).
const LEGACY_OK: &[&str] = &[];

/// Statements on which the legacy engine is known to diverge from sqlite3
/// (the VM matches it): from the first one on, a script is compared against
/// the oracle only.
///
/// * Legacy deletes REPLACE's conflicting rows without firing their DELETE
///   triggers, even with `recursive_triggers` on.
/// * Legacy accepts a REPLACE whose deleted parent row is the target of a
///   child's `ON DELETE SET DEFAULT` (sqlite3 fails the FK check).
const LEGACY_DIVERGES: &[&str] = &[
    "insert or replace into ru values(3, 2, 'c')",
    "insert or replace into p values(30, 'd2', 8)",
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

/// Outcome of a statement: `ok:<changes()>` for DML, or `error`.
fn oracle_run(db: &Path, pragmas: &str, sql: &str) -> String {
    let full = format!("{pragmas}{sql}; select 'ok:' || changes()");
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".mode list")
        .arg(db)
        .arg(&full)
        .output()
        .unwrap();
    if !out.status.success() || !out.stderr.is_empty() {
        return "error".into();
    }
    let s = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    if s.is_empty() { "ok".into() } else { s }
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

fn graphite_run(conn: &mut Connection, sql: &str) -> (String, Option<(i32, String)>) {
    match conn.execute(sql) {
        Ok(n) => (format!("ok:{n}"), None),
        Err(e) => ("error".into(), Some((e.extended_code(), e.to_string()))),
    }
}

fn graphite_dump(conn: &Connection, tables: &[&str]) -> String {
    tables
        .iter()
        .map(|t| {
            let r = conn.query(&format!("select rowid, * from {t}")).unwrap();
            let rows = r
                .rows
                .iter()
                .map(|row| row.iter().map(quote).collect::<Vec<_>>().join(","))
                .collect::<Vec<_>>()
                .join("\n");
            format!("{t}:\n{rows}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn oracle_dump(db: &Path, tables: &[&str]) -> String {
    tables
        .iter()
        .map(|t| {
            let rows = oracle_rows(db, &format!("select rowid, * from {t}"));
            format!("{t}:\n{rows}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Run `script` on the oracle, the VM and the legacy engine; returns the
/// failures and the number of statements that ran on the VM.
fn run_script(
    tag: &str,
    schema: &[&str],
    tables: &[&str],
    pragmas: &[&str],
    script: &[&str],
    legacy_ok: &[&str],
) -> (Vec<String>, usize, usize) {
    let (odb, vdb, ldb) = (
        tmpdb(&format!("{tag}-oracle")),
        tmpdb(&format!("{tag}-vm")),
        tmpdb(&format!("{tag}-legacy")),
    );
    let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
    let mut legacy = Connection::create(ldb.to_str().unwrap()).unwrap();
    vm.set_use_vm(true);
    legacy.set_use_vm(false);
    for p in pragmas {
        vm.execute(p).unwrap();
        legacy.execute(p).unwrap();
    }
    let opragmas: String = pragmas.iter().map(|p| format!("{p}; ")).collect();
    create_schema(&odb, schema);
    for ddl in schema {
        vm.execute(ddl).unwrap();
        legacy.execute(ddl).unwrap();
    }
    let mut failures = Vec::new();
    let mut on_vm = 0;
    let mut checked = 0;
    let mut compare_legacy = true;
    for sql in script {
        checked += 1;
        compare_legacy &= !LEGACY_DIVERGES.contains(sql);
        if vm.vm_compiles(sql) {
            on_vm += 1;
        } else if !legacy_ok.contains(sql) && !NOT_YET.contains(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
        }
        let want = oracle_run(&odb, &opragmas, sql);
        let (got_vm, err_vm) = graphite_run(&mut vm, sql);
        let (got_legacy, err_legacy) = graphite_run(&mut legacy, sql);
        if want != got_vm {
            failures.push(format!(
                "--- {sql}\nsqlite3: {want}\nvm:      {got_vm} {err_vm:?}"
            ));
        }
        let code_differs = err_vm.as_ref().map(|e| e.0) != err_legacy.as_ref().map(|e| e.0);
        if compare_legacy && (got_vm != got_legacy || code_differs) {
            failures.push(format!(
                "--- {sql}\nlegacy: {got_legacy} {err_legacy:?}\nvm:     {got_vm} {err_vm:?}"
            ));
        }
        if let (Some(a), Some(b)) = (&err_vm, &err_legacy)
            && compare_legacy
            && a.1 != b.1
        {
            failures.push(format!("--- {sql}\nerror text: legacy {b:?} vm {a:?}"));
        }
        let ic = oracle_rows(&vdb, "pragma integrity_check");
        if ic != "'ok'" {
            failures.push(format!(
                "--- after {sql}\nintegrity_check of the VM database: {ic}"
            ));
            break;
        }
        let (dv, dl, dor) = (
            graphite_dump(&vm, tables),
            graphite_dump(&legacy, tables),
            oracle_dump(&odb, tables),
        );
        if dv != dor || (compare_legacy && dv != dl) {
            failures.push(format!(
                "--- after {sql}\nsqlite3:\n{dor}\nvm:\n{dv}\nlegacy:\n{dl}"
            ));
            // Later dumps would repeat the same divergence.
            break;
        }
    }
    drop(vm);
    let ic = oracle_rows(&vdb, "pragma integrity_check");
    if ic != "'ok'" {
        failures.push(format!("integrity_check of the VM database: {ic}"));
    }
    for p in [&odb, &vdb, &ldb] {
        let _ = std::fs::remove_file(p);
    }
    (failures, on_vm, checked)
}

#[test]
fn trigger_results_match_sqlite_and_legacy() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let (mut failures, mut on_vm, mut checked) =
        run_script("results", SCHEMA, TABLES, &[], SCRIPT, LEGACY_OK);
    let (f2, v2, c2) = run_script(
        "results-rec",
        SCHEMA,
        TABLES,
        &["pragma recursive_triggers = 1"],
        RECURSIVE_SCRIPT,
        LEGACY_OK,
    );
    failures.extend(f2);
    on_vm += v2;
    checked += c2;
    assert!(
        failures.is_empty(),
        "{} failures ({on_vm} of {checked} statements ran on the VM):\n{}",
        failures.len(),
        failures.join("\n")
    );
    eprintln!("{on_vm} of {checked} DML statements ran on the VM");
}

/// Run with `PRAGMA recursive_triggers = 1`.
const RECURSIVE_SCRIPT: &[&str] = &[
    "insert into r values(1)",
    "insert into w values(1, 2)",
    "delete from w",
    "insert into ru values(1, 2, 'a'), (2, 3, 'b'), (5, 6, 'e')",
    "insert or replace into ru values(3, 2, 'c')",
    "insert or replace into ru values(5, 3, 'f')",
    "update or replace ru set b = 3 where a = 3",
    "update or replace ru set a = 3 where a = 5",
];

/// The foreign-key schema (run with `PRAGMA foreign_keys = 1`).
const FK_SCHEMA: &[&str] = &[
    "create table p(id integer primary key, k text unique, n int)",
    "create table c1(x integer primary key, pid int references p on delete cascade on update cascade)",
    "create index c1p on c1(pid)",
    "create table c2(y, pk text references p(k) on delete set null on update restrict)",
    "create table pc(u, v, w, unique(u, v))",
    "create table c3(z, a, b, foreign key(a, b) references pc(u, v) deferrable initially deferred)",
    "create table c4(q references p on delete restrict)",
    "create table c5(s, t default 7 references p on delete set default)",
    "create table tree(id integer primary key, parent int references tree(id) on delete cascade)",
    "create table cs(a, b text references p(k))",
];

const FK_TABLES: &[&str] = &["p", "c1", "c2", "pc", "c3", "c4", "c5", "tree", "cs"];

const FK_CORPUS: &[&str] = &[
    "insert into p values(1, 'a', 1)",
    "insert into p values(2, 'b', 2), (3, 'c', 3)",
    "insert into c1 values(1, 1)",
    "insert into c2 values(1, 'a')",
    "insert into c3 values(1, 1, 2)",
    "insert into c4 values(1)",
    "insert into cs values(1, 'a')",
    "insert into pc values(1, 2, 3)",
    "insert into tree values(1, null)",
    "update p set id = 5 where id = 1",
    "update p set k = 'z' where id = 1",
    "update p set n = 3",
    "update c1 set pid = 2",
    "update c2 set y = 4",
    "update tree set parent = 3 where id = 2",
    "delete from p where id = 1",
    "delete from p",
    "delete from c1",
    "delete from c3",
    "delete from pc",
    "delete from tree where id = 1",
    "insert or replace into p values(1, 'a', 9)",
    "insert or replace into p values(9, 'a', 9)",
    "update or replace p set k = 'a' where id = 2",
];

/// Listed with `PRAGMA defer_foreign_keys = 1` as well.
const FK_DEFER_CORPUS: &[&str] = &[
    "insert into c1 values(1, 1)",
    "delete from p",
    "update p set k = 'q'",
];

#[test]
fn fkey_explain_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let mut failures = explain_corpus(FK_SCHEMA, FK_CORPUS, "pragma foreign_keys = 1", "fk");
    failures.extend(explain_corpus(
        FK_SCHEMA,
        FK_DEFER_CORPUS,
        "pragma foreign_keys = 1; begin; pragma defer_foreign_keys = 1",
        "fk-defer",
    ));
    assert!(
        failures.is_empty(),
        "{} of {} statements differ:\n{}",
        failures.len(),
        FK_CORPUS.len() + FK_DEFER_CORPUS.len(),
        failures.join("\n")
    );
}

const FK_SCRIPT: &[&str] = &[
    "insert into p values(1, 'a', 1), (2, 'b', 2), (3, 'c', 3), (7, 'd', 7)",
    "insert into c1 values(10, 1), (11, 2), (12, null)",
    "insert into c1 values(13, 99)",
    "insert into c2 values(1, 'a'), (2, 'b')",
    "insert into c2 values(3, 'zz')",
    "insert into pc values(1, 2, 0), (3, 4, 0)",
    "insert into c3 values(1, 1, 2)",
    "insert into c3 values(2, 5, 6)",
    "insert into c4 values(3)",
    "insert into c5 values(1, 2)",
    "insert into tree values(1, null), (2, 1), (3, 2), (4, 1)",
    "insert into tree values(5, 5)",
    "insert into tree values(6, 9)",
    "insert into cs values(1, 'b')",
    "update p set id = 21 where id = 1",
    "update p set k = 'bb' where id = 2",
    "update p set n = 9",
    "delete from p where id = 3",
    "delete from p where id = 2",
    "delete from cs",
    "delete from p where id = 2",
    "update pc set u = 8 where u = 1",
    "delete from pc where u = 3",
    "delete from tree where id = 1",
    "update c1 set pid = 7",
    "update c1 set pid = 70",
    "delete from c4",
    "insert or replace into p values(7, 'd2', 8)",
    "insert into c1 values(14, 7), (15, 3)",
    "insert or replace into p values(31, 'c', 8)",
    "insert or replace into p values(30, 'd2', 8)",
    "insert into c2 values(4, 'd2')",
    "update or replace p set k = 'd2' where id = 21",
    "delete from p",
];

#[test]
fn fkey_results_match_sqlite_and_legacy() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let (failures, on_vm, checked) = run_script(
        "fk",
        FK_SCHEMA,
        FK_TABLES,
        &["pragma foreign_keys = 1"],
        FK_SCRIPT,
        LEGACY_OK,
    );
    assert!(
        failures.is_empty(),
        "{} failures ({on_vm} of {checked} statements ran on the VM):\n{}",
        failures.len(),
        failures.join("\n")
    );
    eprintln!("{on_vm} of {checked} FK statements ran on the VM");
}

/// Deferred keys inside a transaction: the VM leaves the violation to
/// COMMIT, which fails until it is repaired.
#[test]
fn fkey_deferred_in_transaction() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb("fk-tx");
    let mut c = Connection::create(db.to_str().unwrap()).unwrap();
    c.set_use_vm(true);
    c.execute("pragma foreign_keys = 1").unwrap();
    for ddl in FK_SCHEMA {
        c.execute(ddl).unwrap();
    }
    let ins_deferred = "insert into c3 values(1, 5, 6)";
    let ins_immediate = "insert into c1 values(1, 99)";
    assert!(c.vm_compiles(ins_deferred) && c.vm_compiles(ins_immediate));
    // Autocommit: a deferred violation fails the statement.
    assert!(c.execute(ins_deferred).is_err());
    c.execute("begin").unwrap();
    assert_eq!(c.execute(ins_deferred).unwrap(), 1);
    assert!(c.execute("commit").is_err());
    c.execute("insert into pc values(5, 6, 0)").unwrap();
    c.execute("commit").unwrap();
    // `defer_foreign_keys` defers the immediate keys of the transaction.
    c.execute("begin").unwrap();
    c.execute("pragma defer_foreign_keys = 1").unwrap();
    assert!(c.vm_compiles(ins_immediate));
    assert_eq!(c.execute(ins_immediate).unwrap(), 1);
    assert!(c.execute("commit").is_err());
    c.execute("delete from c1").unwrap();
    c.execute("commit").unwrap();
    // Back in autocommit the key is immediate again.
    assert!(c.execute(ins_immediate).is_err());
    drop(c);
    let rows = oracle_rows(&db, "select count(*) from c3; select count(*) from c1");
    assert_eq!(rows, "1\n0");
    assert_eq!(oracle_rows(&db, "pragma integrity_check"), "'ok'");
    assert_eq!(oracle_rows(&db, "pragma foreign_key_check"), "");
    let _ = std::fs::remove_file(&db);
}
