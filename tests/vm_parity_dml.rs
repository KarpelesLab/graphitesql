//! Parity gates for the VM's UPDATE and DELETE code generators (ports of
//! update.c and delete.c):
//!
//! * `explain_matches_sqlite`: `EXPLAIN` of every corpus statement must be
//!   byte-identical to the `sqlite3` 3.55.0 oracle's listing.
//! * `results_match_sqlite_and_legacy`: a DML script runs on the oracle, on
//!   graphite with the VM forced on, and on graphite's legacy engine; after
//!   every statement the outcome, `changes()`, and every table's content must
//!   agree, and the VM-written file must pass the oracle's
//!   `PRAGMA integrity_check`. Every script statement must compile on the VM
//!   (unless listed in `LEGACY_OK`).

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
    "create table u(x int, y real, z)",
    "create table w(p text not null, q int unique, r blob, s numeric default 7)",
    "create index wpq on w(p, q)",
    // The conflict-order table: an index on v, a UNIQUE w.
    "create table v(id integer primary key, v int, w int unique, n text not null)",
    "create index vv on v(v)",
    // Partial and expression indexes.
    "create table pi(a, b, c, d)",
    "create index pib on pi(b) where c > 5",
    "create index pie on pi(a+b)",
    // Shapes DELETE handles but UPDATE does not (yet).
    "create table ai(id integer primary key autoincrement, x)",
    "create table st(a int, b text) strict",
    "create table ck(a, b check(b > 0))",
    "create table nn(a integer primary key, b not null on conflict ignore, c unique on conflict fail)",
];

/// The statements whose bytecode must match.
const CORPUS: &[&str] = &[
    // DELETE: truncate, one-pass single/multi, index scans, IDX_ONLY loops.
    "delete from t",
    "delete from u",
    "delete from w",
    "delete from t where a = 5",
    "delete from t where a > 10",
    "delete from t where a >= 2 and a < 9",
    "delete from t where rowid = ?",
    "delete from t where b = 3",
    "delete from t where b > 1 and c < 'm'",
    "delete from u where x > 3",
    "delete from u where x is null",
    "delete from w where q = 4",
    "delete from w where p = 'z'",
    "delete from w where p = 'z' and q > 1",
    "delete from w where s = 7",
    "delete from v where v < 59",
    "delete from v where w = 3",
    "delete from v where n = 'x'",
    // DELETE: partial and expression indexes.
    "delete from pi where a = 1",
    "delete from pi where c > 5",
    "delete from pi",
    // DELETE: tables UPDATE/INSERT do not handle yet.
    "delete from ai where x = 1",
    "delete from ai",
    "delete from st where a = 2",
    "delete from ck where b > 3",
    "delete from nn where b = 1",
    // UPDATE: one-pass.
    "update t set c = 'y' where a = 5",
    "update u set x = x + 1 where z = 'q'",
    "update t set b = 9 where c = 'z'",
    "update w set r = null",
    "update w set p = 'n' where q = 1",
    "update t set c = b where b > 3",
    "update u set z = 'n'",
    "update v set n = 'k' where v < 59",
    "update v set w = w + 1 where v < 59",
    "update ai set x = 1 where id = 3",
    // UPDATE: two-pass (the scan index changes).
    "update w set q = q + 1 where p = 'a'",
    "update t set b = b + 1 where b > 2",
    "update v set v = v + 1 where v < 59",
    "update v set v = v - 1, w = w + 1 where v > 10",
    // UPDATE: the rowid changes.
    "update t set a = a + 1 where b = 3",
    "update t set a = 3 where a = 1",
    "update t set rowid = rowid + 100",
    "update u set rowid = 7 where x = 1",
    "update v set id = id * 2 where w > 3",
    "update t set a = a + 1 where a >= 500",
    "update t set rowid = 5, a = 6",
    "update t set a = null",
    // UPDATE: aliases, parameters, repeated columns.
    "update t as x set c = x.b where x.a > 0",
    "update t set c = ?, b = ?2 where a = :k",
    "update t set b = 1, b = 2, c = c || c",
    "delete from t as x where x.b = 2",
    "delete from t where a = ? and c = ?",
    "delete from t where 1",
    "delete from u where 0",
    "update u set x = 1 where 0",
    "update u set x = 1 where 1",
    "delete from t where a is null",
    "update w set q = null where q is null",
    // UPDATE OR <conflict>.
    "update or ignore t set a = 5 where c = 'x'",
    "update or ignore v set w = w + 1 where v < 59",
    "update or ignore v set v = v + 1, w = w + 1 where v < 59",
    "update or fail v set w = 3",
    "update or abort v set w = w * 2",
    "update or rollback w set q = 1 where p = 'z'",
    "update or ignore w set p = null",
    "update nn set b = null where a = 1",
    "update nn set c = 5",
    "update or abort nn set b = null",
    // UPDATE: partial and expression indexes that do not change.
    "update pi set d = 3 where a = 1",
    "update pi set d = a + b",
];

/// Corpus/script statements allowed not to compile on the VM yet (when they
/// do compile they must still match). Partial and expression indexes: the
/// codegen side (delete.c / update.c) is ported, but the VM schema
/// (`create_index_from_ast`) does not model these indexes until the planner
/// ports `whereUsablePartialIndex` and indexed-expression matching.
const NOT_YET: &[&str] = &[
    "delete from pi where a = 1",
    "delete from pi where c > 5",
    "delete from pi",
    "update pi set d = 3 where a = 1",
    "update pi set d = a + b",
    "update pi set d = 30 where a = 1",
];

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("graphite-vm-dml-{}-{tag}.db", std::process::id()));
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
    for sql in CORPUS {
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

/// Tables dumped (in rowid order) after every statement.
const TABLES: &[&str] = &["t", "u", "w", "v", "pi", "ai", "st", "ck", "nn"];

/// The script. Every DML statement must compile on the VM.
const SCRIPT: &[&str] = &[
    // Fixtures (INSERT may or may not run on the VM: not checked).
    "insert into t values(1, 2, 'x')",
    "insert into t values(2, 5, 'y')",
    "insert into t values(3, 3, 'q')",
    "insert into t values(4, 3, 'z')",
    "insert into t values(10, 7, 'm')",
    "insert into t values(20, '7', 12)",
    "insert into t values(21, 7.0, 'z')",
    "insert into u values(1, 2, 'q')",
    "insert into u values('3', '2.5', 'q')",
    "insert into u values(4.0, 7, 'r')",
    "insert into u values(null, 1, 'q')",
    "insert into w values('a', 1, x'00', 3)",
    "insert into w values('a', 2, null, 4)",
    "insert into w values('z', 3, null, 5)",
    "insert into w values('k', 5, null, '12')",
    "insert into w values('k', 6, null, 'x1')",
    // v: rowid order and v order disagree, so the scan order decides which
    // conflicting row wins.
    "insert into v values(1, 20, 1, 'a')",
    "insert into v values(2, 10, 2, 'b')",
    "insert into v values(3, 40, 10, 'c')",
    "insert into v values(4, 30, 11, 'd')",
    "insert into v values(5, 70, 5, 'e')",
    "insert into v values(6, 5, 7, 'f')",
    "insert into pi values(1, 2, 9, null)",
    "insert into pi values(2, 2, 1, null)",
    "insert into pi values(3, 4, 6, null)",
    "insert into pi values(1, 5, 7, null)",
    "insert into ai(x) values(1)",
    "insert into ai(x) values(2)",
    "insert into ai(x) values(1)",
    "insert into st values(1, 'a')",
    "insert into st values(2, 'b')",
    "insert into ck values(1, 2)",
    "insert into ck values(2, 5)",
    "insert into nn values(1, 1, 1)",
    "insert into nn values(2, 2, 2)",
    "insert into nn values(3, 3, 3)",
    // UPDATE: one-pass.
    "update t set c = 'upd' where a = 2",
    "update t set b = 9 where c = 'z'",
    "update t set c = b where b > 3",
    "update u set x = x + 1 where z = 'q'",
    "update u set z = 'n'",
    "update w set r = null",
    "update w set p = 'n' where q = 1",
    "update w set p = null where q = 2",
    "update w set q = 2 where q = 3",
    "update v set n = n || '!' where v < 59",
    // Two-pass (vv changes): rowid order decides the conflicts.
    "update or ignore v set v = v + 1, w = w + 1 where v < 59",
    "update v set v = v + 1 where v < 59",
    // UPDATE: two-pass over an index that changes.
    "update w set q = q + 10 where p = 'k'",
    "update t set b = b + 1 where b > 2",
    // UPDATE: the rowid changes.
    "update t set a = a + 100 where b = 4",
    "update t set a = 3 where a = 1",
    "update t set a = 30 where a = 1",
    "update v set id = id * 10 where w > 3",
    "update v set id = 3 where id = 10",
    "update or ignore v set id = 2 where id = 20",
    "insert into t values(500, 1, 'p')",
    "insert into t values(501, 2, 'p')",
    "update t set a = a + 1 where a >= 500",
    "update t set a = a - 1 where a >= 500",
    "update t set a = 'x' where a = 1003",
    // Constraint failures: OR ABORT / OR FAIL / OR ROLLBACK / IGNORE.
    "update v set w = 3",
    "update or fail v set w = w * 0 + 99",
    "update or rollback w set q = 15 where q = 16",
    "update or ignore w set p = null",
    "update w set p = null",
    "update nn set b = null where a = 1",
    "update nn set c = 5",
    "update or abort nn set b = null where a = 2",
    "update nn set c = c + 10",
    // UPDATE of a partial/expression-indexed table (indexes unchanged).
    "update pi set d = 30 where a = 1",
    "update ai set x = 7 where id = 2",
    // DELETE.
    "delete from t where a = 5",
    "delete from t where a = 1002",
    "delete from u where x > 3",
    "delete from w where q = 16",
    "delete from w where p = 'z'",
    "delete from t where b > 1 and c < 'm'",
    "delete from v where v < 59",
    "delete from pi where a = 1",
    "delete from pi where c > 5",
    "delete from ai where x = 1",
    "delete from st where a = 2",
    "delete from ck where b > 3",
    "delete from nn where b = 1",
    "delete from u",
    "delete from t",
    "delete from pi",
    "insert into t values(null, 1, 'again')",
    // The scan order decides which conflicting rows win. The legacy engine
    // walks rowid order (wrong); SQLite walks index vv here (one-pass), so
    // row 2 (v=10) moves w 2 -> 3 before row 1 (v=20) moves w 1 -> 2.
    "delete from v",
    "insert into v values(1, 20, 1, 'a')",
    "insert into v values(2, 10, 2, 'b')",
    "insert into v values(3, 40, 10, 'c')",
    "insert into v values(4, 30, 11, 'd')",
    "insert into v values(5, 5, 7, 'f')",
    "update or ignore v set w = w + 1 where v < 59",
    // Two-pass (vv changes): rowid order.
    "update or ignore v set v = v - 1, w = w - 1 where v < 59",
    "update t set rowid = rowid + 1000 where a < 50",
    "update t set a = a - 1000",
    "insert into u values(2, 2, 'q')",
    "update u set rowid = 70 where x = 2",
    "update u set oid = oid + 1",
    "update t set a = null",
    "update t set a = 2.5",
    "update t set a = '77'",
    "update t set b = 1, b = 2, c = c || c",
    "update t set rowid = 5, a = 6",
    "update t as x set c = x.b where x.a > 0",
    "update t not indexed set c = 'ni' where b = 2",
    "delete from t as x where x.b = 2",
];

/// Script statements the VM declines today (they run on legacy).
const LEGACY_OK: &[&str] = &[
    // The planner does not port NOT INDEXED yet.
    "update t not indexed set c = 'ni' where b = 2",
];

/// Script statements where the legacy engine diverges from the oracle (a
/// legacy bug the VM does not share). From the first one on, the legacy
/// database is no longer compared.
const LEGACY_DIVERGES: &[&str] = &[
    // legacy walks rowid order instead of the vv index.
    "update or ignore v set w = w + 1 where v < 59",
    // legacy: "no such column: rowid" on a rowid assignment.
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

/// Outcome of a statement: rows, or `ok:<changes()>` for DML, or `error`.
fn oracle_run(db: &Path, sql: &str) -> String {
    let is_query = sql.trim_start().to_ascii_lowercase().starts_with("select");
    let full = if is_query {
        sql.to_string()
    } else {
        format!("{sql}; select 'ok:' || changes()")
    };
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

fn graphite_dump(conn: &Connection) -> String {
    TABLES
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

fn oracle_dump(db: &Path) -> String {
    TABLES
        .iter()
        .map(|t| {
            let rows = oracle_rows(db, &format!("select rowid, * from {t}"));
            format!("{t}:\n{rows}")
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
        assert!(oracle_run(&odb, ddl).starts_with("ok"), "{ddl}");
        vm.execute(ddl).unwrap();
        legacy.execute(ddl).unwrap();
    }
    let mut failures = Vec::new();
    let mut on_vm = 0;
    let mut checked = 0;
    let mut legacy_live = true;
    for sql in SCRIPT {
        if LEGACY_DIVERGES.contains(sql) {
            legacy_live = false;
        }
        let fixture = sql.starts_with("insert");
        if !fixture {
            checked += 1;
            if vm.vm_compiles(sql) {
                on_vm += 1;
            } else if !LEGACY_OK.contains(sql) && !NOT_YET.contains(sql) {
                failures.push(format!("--- {sql}\nVM does not compile it"));
            }
        }
        let want = oracle_run(&odb, sql);
        let (got_vm, err_vm) = graphite_run(&mut vm, sql);
        let (got_legacy, err_legacy) = graphite_run(&mut legacy, sql);
        if want != got_vm {
            failures.push(format!(
                "--- {sql}\nsqlite3: {want}\nvm:      {got_vm} {err_vm:?}"
            ));
        }
        if legacy_live
            && (got_vm != got_legacy
                || err_vm.as_ref().map(|e| e.0) != err_legacy.as_ref().map(|e| e.0))
        {
            failures.push(format!(
                "--- {sql}\nlegacy: {got_legacy} {err_legacy:?}\nvm:     {got_vm} {err_vm:?}"
            ));
        }
        if let (Some(a), Some(b)) = (&err_vm, &err_legacy)
            && legacy_live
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
            graphite_dump(&vm),
            graphite_dump(&legacy),
            oracle_dump(&odb),
        );
        if dv != dor || (legacy_live && dv != dl) {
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
    assert!(
        failures.is_empty(),
        "{} failures ({on_vm} of {checked} statements ran on the VM):\n{}",
        failures.len(),
        failures.join("\n")
    );
    eprintln!("{on_vm} of {checked} DML statements ran on the VM");
}
