//! Result parity gate for the SQLite-port VM (`src/vm`): a script of DML and
//! queries runs three times — on the real `sqlite3` (3.55.0), on graphite with
//! the VM enabled, and on graphite's legacy executor — and after every
//! statement each engine's table contents (and every query's rows) must agree.
//! Every statement marked as a VM statement must actually compile on the VM,
//! so the run cannot silently fall back to legacy. The VM-written database
//! must pass the real `PRAGMA integrity_check`.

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

const SCHEMA: &[&str] = &[
    "create table t(a integer primary key, b, c text)",
    "create index tb on t(b)",
    "create table u(x int, y real, z)",
    "create table w(p text not null, q int unique, r blob, s numeric default 7)",
    "create index wpq on w(p, q)",
];

/// Tables dumped (in rowid order) after every statement.
const TABLES: &[&str] = &["t", "u", "w"];

/// The script. Every statement must compile on the VM.
const SCRIPT: &[&str] = &[
    // INSERT
    "insert into t values(1, 2, 'x')",
    "insert into t values(null, 5, 'y')",
    "insert into t(b, c) values(5, 'q')",
    "insert into t(c, a) values('m', 10)",
    "insert into t values(20, '7', 12)",
    "insert into t values(21, 7.0, 'z')",
    "insert into t values(22, 'abc', 'z')",
    "insert into t values(23, x'0102', null)",
    "insert into t values(1, 0, 'dup')",
    "insert into t values('nope', 0, 0)",
    "insert into t values(9223372036854775807, 1, 'max')",
    "delete from t where a = 9223372036854775807",
    "insert into u values(1, 2, 'q')",
    "insert into u values('3', '2.5', 'q')",
    "insert into u values(4.0, 7, 'r')",
    "insert into u(z) values(3)",
    "insert into u default values",
    "insert into u values(-5, -1, x'00')",
    "insert into w values('a', 1, x'00', 3)",
    "insert into w(p) values('a')",
    "insert into w(q, p) values(2, 'b')",
    "insert into w(q, p) values(2, 'c')",
    "insert into w(q) values(3)",
    "insert into w values('k', 5, null, '12')",
    "insert into w values('k', 6, null, 'x1')",
    "insert into w values('k', '7', null, 1.5)",
    // SELECT
    "select 1, 'a', null, 2.5, x'ff'",
    "select 1 + 2 * 3, 7 / 2, 7 % 3, -(4), 1 < 2, 'a' = 'a', null is null",
    "select * from t",
    "select a, c from t where a = 2",
    "select a, c from t where a > 3 and a <= 21",
    "select c from t where b = 5",
    "select a from t where b = 7",
    "select a from t where b > 4",
    "select * from u",
    "select x from u where y > 2.5 and z = 'q'",
    "select x, z from u where x = 3",
    "select x from u where x is null",
    "select x, y from u where not (x = 1)",
    "select * from w where p = 'k'",
    "select r, s from w where p = 'k' and q > 5",
    "select p from w where q = 2",
    "select case when x > 2 then 'big' else 'small' end from u where x is not null",
    "select cast(y as text), x between 1 and 3 from u",
    // UPDATE
    "update t set c = 'upd' where a = 2",
    "update t set b = 9 where c = 'z'",
    "update t set c = b where b > 3",
    "update u set x = x + 1 where z = 'q'",
    "update u set z = 'n'",
    "update w set r = null",
    "update w set p = 'n' where q = 1",
    "update w set p = null where q = 2",
    "update w set q = 6 where q = 5",
    "update t set a = 3 where a = 1",
    // DELETE
    "delete from t where a = 5",
    "delete from t where a = 2",
    "delete from u where x > 3",
    "delete from w where q = 6",
    "delete from w where p = 'k'",
    "delete from t where b > 1 and c < 'm'",
    "select * from t",
    "delete from u",
    "insert into u values(1, 1, 1)",
    "delete from t",
    "insert into t values(null, 1, 'again')",
];

/// Statements in the script the VM declines today (they run on legacy).
const LEGACY_OK: &[&str] = &["update t set a = 3 where a = 1"];

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-result-{}-{tag}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&p);
    p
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

fn graphite_run(conn: &mut Connection, sql: &str) -> (String, Option<(i32, String)>) {
    let is_query = sql.trim_start().to_ascii_lowercase().starts_with("select");
    if is_query {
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
    } else {
        match conn.execute(sql) {
            Ok(n) => (format!("ok:{n}"), None),
            Err(e) => ("error".into(), Some((e.extended_code(), e.to_string()))),
        }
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
            let rows = oracle_run(db, &format!("select rowid, * from {t}"));
            let rows = if rows == "ok" { String::new() } else { rows };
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
        assert_eq!(oracle_run(&odb, ddl), "ok");
        vm.execute(ddl).unwrap();
        legacy.execute(ddl).unwrap();
    }
    let mut failures = Vec::new();
    let mut on_vm = 0;
    for sql in SCRIPT {
        if vm.vm_compiles(sql) {
            on_vm += 1;
        } else if !LEGACY_OK.contains(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
        }
        let want = oracle_run(&odb, sql);
        let (got_vm, err_vm) = graphite_run(&mut vm, sql);
        let (got_legacy, err_legacy) = graphite_run(&mut legacy, sql);
        let strip = |s: &str| s.split(':').next().unwrap().to_string();
        let got_norm = if got_vm.starts_with("ok:") {
            "ok".to_string()
        } else {
            got_vm.clone()
        };
        if want != got_norm {
            failures.push(format!(
                "--- {sql}\nsqlite3: {want}\nvm:      {got_vm} {err_vm:?}"
            ));
        }
        if got_vm != got_legacy || err_vm.as_ref().map(|e| e.0) != err_legacy.as_ref().map(|e| e.0)
        {
            failures.push(format!(
                "--- {sql}\nlegacy: {got_legacy} {err_legacy:?}\nvm:     {got_vm} {err_vm:?}"
            ));
        }
        if let (Some(a), Some(b)) = (&err_vm, &err_legacy)
            && strip(&a.1) != strip(&b.1)
        {
            failures.push(format!("--- {sql}\nerror text: legacy {b:?} vm {a:?}"));
        }
        if !sql.starts_with("select") {
            let ic = oracle_run(&vdb, "pragma integrity_check");
            if ic != "'ok'" {
                failures.push(format!(
                    "--- after {sql}\nintegrity_check of the VM database: {ic}"
                ));
                break;
            }
        }
        let (dv, dl, dor) = (
            graphite_dump(&vm),
            graphite_dump(&legacy),
            oracle_dump(&odb),
        );
        if dv != dor || dv != dl {
            failures.push(format!(
                "--- after {sql}\nsqlite3:\n{dor}\nvm:\n{dv}\nlegacy:\n{dl}"
            ));
            // Later dumps would repeat the same divergence.
            break;
        }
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
        "{} failures ({on_vm} of {} statements ran on the VM):\n{}",
        failures.len(),
        SCRIPT.len(),
        failures.join("\n")
    );
    eprintln!("{on_vm} of {} statements ran on the VM", SCRIPT.len());
}
