//! INSERT parity gate for the SQLite-port VM (`src/vm/codegen/insert.rs` and
//! friends): every INSERT shape the VM compiles must list `EXPLAIN` rows
//! byte-identical to the real `sqlite3` 3.55.0, and a script of INSERTs must
//! give the same results / errors / table contents on the VM, on the oracle
//! and on the legacy engine, with the VM-written database passing the
//! oracle's `PRAGMA integrity_check`.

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

/// The schema every statement runs against.
const SCHEMA: &[&str] = &[
    "create table t(a integer primary key, b, c text)",
    "create index tb on t(b)",
    "create table u(x int, y real, z)",
    "create table w(p text not null, q int unique, r blob, s numeric default 7)",
    "create index wpq on w(p, q)",
    "create table ai(id integer primary key autoincrement, v)",
    "create table ck(a int check(a>0), b text constraint bpos check(b<>'bad'), c int, check(a<100))",
    "create table st(a integer, b text, c any, d real, e int) strict",
    "create table nn(a int not null on conflict replace default 5, b text not null on conflict ignore, c not null on conflict fail, d not null default 'x')",
    "create table rp(a integer primary key on conflict replace, b unique on conflict replace, c)",
    "create table ig(a integer primary key on conflict ignore, b unique on conflict ignore, c)",
    "create table u2(x int, y real, z)",
    "create table t2(a integer primary key, b, c text)",
    "create table m(a, b unique, c unique)",
    "create table st2(k text primary key, v any, w int) strict",
    "create table ck2(id integer primary key check(id < 1000), v check(v is not null) default 1)",
];

/// Tables dumped (in rowid order) after every statement.
const TABLES: &[&str] = &[
    "t",
    "u",
    "w",
    "ai",
    "sqlite_sequence",
    "ck",
    "st",
    "nn",
    "rp",
    "ig",
    "u2",
    "t2",
    "m",
    "st2",
    "ck2",
];

/// INSERT shapes whose bytecode must match the oracle's.
const CORPUS: &[&str] = &[
    // single-row VALUES, column lists, DEFAULT VALUES
    "insert into t values(1,2,'x')",
    "insert into t values(null,2,'x')",
    "insert into t(b,c) values(5,'q')",
    "insert into t(c,a) values('q', ?)",
    "insert into t(rowid, b) values(7, 8)",
    "insert into u values(1,2,'x')",
    "insert into u(z) values(3)",
    "insert into u default values",
    "insert into w values('a', 1, x'00', 3)",
    "insert into w(p) values('a')",
    "insert into w(q, p) values(2, 'b')",
    "insert into w default values",
    // conflict clauses
    "insert or ignore into t values(1,2,'x')",
    "insert or replace into t values(1,2,'x')",
    "replace into t values(1,2,'x')",
    "insert or fail into t values(1,2,'x')",
    "insert or rollback into t values(1,2,'x')",
    "insert or abort into t values(1,2,'x')",
    "insert or ignore into w values('a', 1, x'00', 3)",
    "insert or replace into w values('a', 1, x'00', 3)",
    "insert or fail into w(p) values(null)",
    "insert or replace into w(q) values(1)",
    "insert into rp values(1, 2, 3)",
    "insert into rp(b, c) values(2, 3)",
    "insert or abort into rp values(1, 2, 3)",
    "insert or ignore into rp values(1, 2, 3)",
    "insert into ig values(1, 2, 3)",
    "insert into ig(b) values(2)",
    "insert or replace into ig values(1, 2, 3)",
    "insert into nn values(null, null, null, null)",
    "insert into nn(c) values(1)",
    "insert or replace into nn(c) values(1)",
    "insert or ignore into nn(c) values(1)",
    "insert into m values(1, 2, 3)",
    "insert or replace into m values(1, 2, 3)",
    // multi-row VALUES (the co-routine)
    "insert into t values(1,2,'x'),(3,4,'y')",
    "insert into t values(null,2,'x'),(null,4,'y'),(5,6,'z')",
    "insert into t(c,b) values('x',1),('y',2)",
    "insert into t(b,c) values(1,'x'),(2,'y')",
    "insert into u values(1,2.5,'a'),(?,?,?)",
    "insert into u(z) values(1),(2),(3)",
    "insert into w values('a',1,x'00',3),('b',2,null,4)",
    "insert or ignore into w values('a',1,x'00',3),('b',2,null,4)",
    "insert or replace into w(q, p) values(1,'a'),(2,'b')",
    "insert into ai(v) values(1),(2)",
    // AUTOINCREMENT
    "insert into ai(v) values(1)",
    "insert into ai values(null, 2)",
    "insert into ai values(10, 3)",
    "insert into ai(id, v) values(?, ?)",
    "insert or replace into ai values(10, 3)",
    // CHECK constraints
    "insert into ck values(1, 'x', 3)",
    "insert or ignore into ck values(1, 'x', 3)",
    "insert or fail into ck values(1, 'x', 3)",
    "insert or replace into ck values(1, 'x', 3)",
    "insert into ck(b) values('y')",
    // STRICT tables
    "insert into st values(1, 'a', x'00', 1.5, 2)",
    "insert into st(b) values('b')",
    "insert into st values(1,'a',3,4,5),(6,'b',7,8,9)",
    "insert into st2 values('a', 5.0, 1)",
    "insert into ck2(v) values(2)",
    "insert into ck2 default values",
    "insert into t default values",
    "insert or replace into t2(a, b) values(1, 2)",
    // RETURNING
    "insert into t values(1,2,3) returning a, b+1",
    "insert into t values(1,2,3) returning *",
    "insert into u values(1,2,3) returning rowid, y, z",
    "insert or ignore into w values('a',1,2,3) returning p, s",
    "insert into t values(1,2,'x'),(3,4,'y') returning c",
    "insert into ai(v) values(5) returning id",
    // UPSERT: DO NOTHING
    "insert into w values('a',1,x'00',3) on conflict do nothing",
    "insert into w values('a',1,x'00',3) on conflict(q) do nothing",
    "insert into t values(1,2,3) on conflict(a) do nothing",
    "insert into t values(1,2,3) on conflict do nothing",
    "insert into m values(1,2,3) on conflict(c) do nothing",
    "insert into m values(1,2,3) on conflict(c) do nothing on conflict(b) do nothing",
    "insert into m values(1,2,3) on conflict(c) do nothing on conflict do nothing",
    "insert into rp values(1,2,3) on conflict(b) do nothing",
    // the transfer optimization
    "insert into u2 select * from u",
    "insert into t2 select * from t",
];

/// The script. Every statement must compile on the VM unless listed in
/// [`LEGACY_OK`].
const SCRIPT: &[&str] = &[
    "insert into t values(1, 2, 'x')",
    "insert into t values(null, 5, 'y')",
    "insert into t(b, c) values(5, 'q')",
    "insert into t(c, a) values('m', 10)",
    "insert into t(rowid, b) values(30, 8)",
    "insert into t values(1, 0, 'dup')",
    "insert or ignore into t values(1, 0, 'ign')",
    "insert or replace into t values(1, 9, 'rep')",
    "replace into t values(2, 9, 'rep2')",
    "insert or fail into t values(40, 1, 'a'), (1, 1, 'b')",
    "insert or abort into t values(41, 1, 'a'), (1, 1, 'b')",
    "insert or rollback into t values(42, 1, 'a'), (1, 1, 'b')",
    "insert into t values(50,1,'a'),(51,2,'b'),(null,3,'c')",
    "insert into t(c,b) values('x',1),('y',2)",
    "insert into t values(60,1,'a'),(60,2,'b')",
    "insert into u values(1, 2, 'q')",
    "insert into u values('3', '2.5', 'q')",
    "insert into u(z) values(3)",
    "insert into u default values",
    "insert into u values(1,2.5,'a'),(2,3,'b'),('7','8','c')",
    "insert into w values('a', 1, x'00', 3)",
    "insert into w(p) values('a')",
    "insert into w(q, p) values(2, 'b')",
    "insert into w(q, p) values(2, 'c')",
    "insert into w(q) values(3)",
    "insert or ignore into w values('d', 2, null, 1)",
    "insert or replace into w values('e', 2, null, 1)",
    "insert or fail into w values('f', 7, null, 1), ('g', 1, null, 1)",
    "insert or ignore into w values('h',1,null,1),('i',8,null,2)",
    "insert into w values('j', 9, null, 1) on conflict do nothing",
    "insert into w values('k', 9, null, 1) on conflict(q) do nothing",
    "insert into w values('k', 10, null, 1) on conflict(q) do nothing",
    "insert into t values(1, 2, 3) on conflict(a) do nothing",
    "insert into t values(70, 2, 3) on conflict do nothing",
    "insert into rp values(1, 2, 3)",
    "insert into rp values(1, 4, 5)",
    "insert into rp values(2, 4, 6)",
    "insert into rp(b, c) values(4, 7)",
    "insert or abort into rp values(2, 8, 9)",
    "insert or ignore into rp values(3, 4, 9)",
    "insert into rp values(9, 4, 1) on conflict(b) do nothing",
    "insert into ig values(1, 2, 3)",
    "insert into ig values(1, 5, 6)",
    "insert into ig values(2, 2, 6)",
    "insert into ig(b) values(9)",
    "insert or replace into ig values(1, 9, 9)",
    "insert into nn values(null, 'b', 'c', null)",
    "insert into nn values(1, null, 'c', 'd')",
    "insert into nn values(1, 'b', null, 'd')",
    "insert into nn(b, c) values('b', 'c')",
    "insert or replace into nn(b, c) values('b', 'c')",
    "insert or ignore into nn(c) values(1)",
    "insert into m values(1, 2, 3)",
    "insert into m values(4, 5, 6)",
    "insert or replace into m values(7, 2, 6)",
    "insert into m values(8, 2, 9) on conflict(c) do nothing",
    "insert into m values(8, 2, 9) on conflict(c) do nothing on conflict(b) do nothing",
    "insert into m values(8, 11, 9) on conflict(c) do nothing on conflict do nothing",
    "insert into ai(v) values(1)",
    "insert into ai values(null, 2)",
    "insert into ai values(10, 3)",
    "insert into ai(v) values(4),(5)",
    "delete from ai where id > 5",
    "insert into ai(v) values(6)",
    "insert or replace into ai values(3, 33)",
    "insert into ck values(1, 'x', 3)",
    "insert into ck values(0, 'x', 3)",
    "insert into ck values(5, 'bad', 3)",
    "insert into ck values(200, 'x', 3)",
    "insert into ck values(null, null, null)",
    "insert or ignore into ck values(0, 'x', 3)",
    "insert or fail into ck values(7, 'y', 1), (-1, 'z', 1)",
    "insert into st values(1, 'a', x'00', 1.5, 2)",
    "insert into st values('1', 'a', 3, 2, '7')",
    "insert into st values('x', 'a', 3, 2, 1)",
    "insert into st values(1, 2, 3, 4, 5)",
    "insert into st values(1, 'a', 3, 'z', 5)",
    "insert into st(b) values('b')",
    "insert into st2 values('a', 5.0, 1)",
    "insert into st2 values('b', '5.0', '1')",
    "insert into st2 values(null, 1, 1)",
    "insert into st2 values('a', 1, 1)",
    "insert into ck2(v) values(2)",
    "insert into ck2 values(5000, 1)",
    "insert into ck2 values(5, null)",
    "insert into ck2 default values",
    "insert into u2 select * from u",
    "insert into t2 select * from t",
    "insert into t2 select * from t",
    "insert into t values(80, 81, 'r') returning a, b + 1, c",
    "insert into t values(null, 1, 'r') returning *",
    "insert into u values(1, 2, 3) returning rowid, y, z",
    "insert or ignore into w values('a', 1, 2, 3) returning p, s",
    "insert into t values(90,1,'x'),(91,2,'y') returning c, a",
    "insert into ai(v) values(7) returning id, v",
    "insert into t values(1, 1, 'r') returning a",
    "select * from sqlite_sequence",
];

/// Statements in the script the VM declines today (they run on legacy).
const LEGACY_OK: &[&str] = &[
    "delete from ai where id > 5",
    "select * from sqlite_sequence",
];

/// Statements where the legacy engine is known to diverge from SQLite (the
/// VM must still match the oracle); legacy dumps are not compared after one.
const LEGACY_DIFF: &[&str] = &[
    // legacy misses the implied NOT NULL of a STRICT table's PRIMARY KEY
    "insert into st2 values(null, 1, 1)",
];

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-insert-{}-{tag}.db",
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

fn create_schema(db: &Path) {
    let st = Command::new("sqlite3")
        .arg(db)
        .arg(SCHEMA.join(";\n"))
        .status()
        .unwrap();
    assert!(st.success());
}

#[test]
fn insert_explain_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb("explain");
    create_schema(&db);
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let mut failures = Vec::new();
    for sql in CORPUS {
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

/// Outcome of a statement on the oracle: rows, `ok`, or `error`, plus the
/// error message.
fn oracle_run_msg(db: &Path, sql: &str) -> (String, Option<String>) {
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".mode quote")
        .arg(db)
        .arg(sql)
        .output()
        .unwrap();
    if !out.status.success() || !out.stderr.is_empty() {
        let err = String::from_utf8_lossy(&out.stderr).trim_end().to_string();
        // "Error in 2nd command line argument: <message>"
        let msg = err
            .split_once(": ")
            .map_or(err.clone(), |(_, m)| m.to_string());
        return ("error".into(), Some(msg));
    }
    let s = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    (if s.is_empty() { "ok".into() } else { s }, None)
}

/// Outcome of a statement on the oracle: rows, `ok`, or `error`.
fn oracle_run(db: &Path, sql: &str) -> String {
    oracle_run_msg(db, sql).0
}

fn rows_text(rows: &[Vec<Value>]) -> String {
    rows.iter()
        .map(|row| row.iter().map(quote).collect::<Vec<_>>().join(","))
        .collect::<Vec<_>>()
        .join("\n")
}

fn graphite_run(conn: &mut Connection, sql: &str) -> (String, Option<(i32, String)>) {
    let lower = sql.to_ascii_lowercase();
    if lower.starts_with("select") {
        match conn.query(sql) {
            Ok(r) => {
                let s = rows_text(&r.rows);
                (if s.is_empty() { "ok".into() } else { s }, None)
            }
            Err(e) => ("error".into(), Some((e.extended_code(), e.to_string()))),
        }
    } else if lower.contains(" returning ") {
        match conn.execute_returning(sql, &Params::default()) {
            Ok(r) => {
                let s = rows_text(&r.rows);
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
            format!("{t}:\n{}", rows_text(&r.rows))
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
fn insert_results_match_sqlite_and_legacy() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let (odb, vdb, ldb) = (tmpdb("oracle"), tmpdb("vm"), tmpdb("legacy"));
    let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
    let mut legacy = Connection::create(ldb.to_str().unwrap()).unwrap();
    vm.set_use_vm(true);
    legacy.set_use_vm(false);
    create_schema(&odb);
    for ddl in SCHEMA {
        vm.execute(ddl).unwrap();
        legacy.execute(ddl).unwrap();
    }
    let mut failures = Vec::new();
    let mut on_vm = 0;
    let mut legacy_ok = true;
    for sql in SCRIPT {
        if vm.vm_compiles(sql) {
            on_vm += 1;
        } else if !LEGACY_OK.contains(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
        }
        let (want, want_msg) = oracle_run_msg(&odb, sql);
        let (got_vm, err_vm) = graphite_run(&mut vm, sql);
        let (got_legacy, err_legacy) = graphite_run(&mut legacy, sql);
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
        if LEGACY_DIFF.contains(sql) {
            legacy_ok = false;
        }
        if legacy_ok
            && (got_vm != got_legacy
                || err_vm.as_ref().map(|e| e.0) != err_legacy.as_ref().map(|e| e.0))
        {
            failures.push(format!(
                "--- {sql}\nlegacy: {got_legacy} {err_legacy:?}\nvm:     {got_vm} {err_vm:?}"
            ));
        }
        // The VM's error message must be SQLite's (the legacy engine's
        // wording is not checked: it is being retired).
        if let (Some(a), Some(m)) = (&err_vm, &want_msg)
            && &a.1 != m
        {
            failures.push(format!("--- {sql}\nerror text: sqlite3 {m:?} vm {a:?}"));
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
        if dv != dor || (legacy_ok && dv != dl) {
            failures.push(format!(
                "--- after {sql}\nsqlite3:\n{dor}\nvm:\n{dv}\nlegacy:\n{dl}"
            ));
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
