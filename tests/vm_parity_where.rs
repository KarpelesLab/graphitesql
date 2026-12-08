//! Parity gates for the WHERE planner and joins of the SQLite-port VM
//! (`src/vm/planner`, `src/vm/codegen/from.rs`):
//!
//! * `explain_matches_sqlite`: `EXPLAIN` of every corpus statement is
//!   byte-identical to the real `sqlite3` (3.55.0) listing, and every corpus
//!   statement compiles on the VM.
//! * `results_match_sqlite_and_legacy`: a script runs on `sqlite3`, on the
//!   VM and on the legacy executor; query rows must match `sqlite3` exactly
//!   (same plan, same order) and the legacy engine as a multiset, and the
//!   VM-written database must pass the real `PRAGMA integrity_check`.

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

/// The schema of both gates.
const SCHEMA: &[&str] = &[
    "create table t(a integer primary key, b, c text)",
    "create index tb on t(b)",
    "create table u(x int, y real, z)",
    "create table w(p text not null, q int unique, r blob, s numeric default 7)",
    "create index wpq on w(p, q)",
    "create table v(k integer primary key, m text collate nocase, n int not null)",
    "create index vmn on v(m, n)",
];

/// Statements whose `EXPLAIN` must match `sqlite3`.
const CORPUS: &[&str] = &[
    // Inner joins: rowid lookups, index lookups, automatic indexes.
    "select * from t, u where t.a = u.x",
    "select t.c, u.z from t join u on t.a = u.x",
    "select * from u, t where u.x = t.a and t.c = 'q'",
    "select * from t, u where t.b = u.x",
    "select a, z from t, u where b = x and y > 2",
    "select * from u, w where u.x = w.s",
    "select * from u, w where u.z = w.p",
    "select * from w, u where w.q = u.x",
    "select * from t, u",
    "select x from t cross join u where a = 3",
    "select * from t, u, w where t.a = u.x and w.q = t.b",
    "select * from t, u, w, v where t.a = u.x and w.q = t.b and v.k = w.s",
    "select * from t as t1, t as t2 where t1.a = t2.b",
    "select t1.c from t t1, t t2 where t1.b = t2.a and t2.c = 'x'",
    // Transitive constraints.
    "select * from t, u where t.a = u.x and u.x > 5",
    "select * from t, u where t.b = u.x and u.x < 5",
    "select * from t, u where t.a = u.x and u.x = u.y",
    "select * from u, t where t.b = u.x and t.b > 2",
    // LEFT JOIN.
    "select * from u left join t on t.b = u.x",
    "select * from u left join t on t.a = u.x",
    "select * from t left join u on u.x = t.a",
    "select * from u left join t on t.a = u.x where t.c is null",
    "select * from u left join t on t.a = u.x where t.c = 'x'",
    "select * from u left join t on t.a = u.x and t.c = 'x' where u.y > 1",
    "select * from t left join u on u.x = t.a left join w on w.q = u.y",
    "select * from u left outer join w on w.p = u.z",
    // USING and NATURAL.
    "select * from t join v on t.a = v.k",
    "select * from t natural join t as t2",
    "select * from u join u as u2 using (x)",
    "select * from u left join u as u2 using (x, y)",
    "select x, y from u natural join u as u2",
    "select t.*, u.z from t, u where a = x",
    "select u.* from t, u where a = x",
    // BETWEEN, IS NOT NULL, ranges.
    "select * from t where b between 2 and 5",
    "select * from t, u where t.a between u.x and u.y",
    "select * from t where a between 2 and 10",
    "select * from t where b is not null",
    "select * from w where p is not null and q > 2",
    "select * from t where c = 'x' and a > 2",
    // More join shapes.
    "select t.a from t left join w on w.q = t.b",
    "select t.a from t left join w on w.q = t.b and w.p = 'x'",
    "select * from u, w where u.z = w.p and u.y > 1",
    "select * from u, w where u.z = w.p and w.s > 1",
    "select * from u, v where u.z = v.m",
    "select * from v, u where v.m = u.z collate nocase",
    "select * from u, u as u2 where u.x = u2.y",
    "select * from u, u as u2, u as u3 where u.x = u2.y and u2.z = u3.z",
    "select * from u, w, v where u.x = w.q and v.n = u.y",
    "select * from t, u, w where t.b = u.x and u.z = w.p and w.q > 1",
    "select * from t, u where t.b = u.x and t.c = u.z",
    "select * from t, u where t.b is u.x",
    "select * from t, u where t.a = u.x or 0",
    "select * from u left join t on t.a = u.x left join v on v.k = t.b",
    "select * from u left join t on t.b = u.x where u.z is not null",
    "select * from u left join w on w.p = u.z where w.s is null",
    "select * from u left join w on w.q = u.x and u.y > 1",
    "select * from u left join w on 1 where w.q = 2",
    "select u.z, w.r from u join w on w.p = u.z and w.q = u.x",
    "select * from w join u on u.x = w.q join t on t.a = u.y",
    "select * from t where a = 1 and b = 2",
    "select * from t, u where t.a = 1 and u.x = 2",
    "select * from t, u where t.a = u.x and t.a > 2 and t.a < 10",
    "select * from t, w where t.b = w.q and w.p = 'k'",
    "select * from w, t where t.b = w.q and w.p = 'k'",
    "select * from u where x between y and z",
    "select * from w where p between 'a' and 'k' and q is not null",
    "select * from t, u, w, v where u.x = t.b and w.s = u.y and v.n = w.q and t.c = 'x'",
    // Constant WHERE terms.
    "select * from t, u where 1 = 2",
    "select * from t, u where t.a = u.x and 1",
];

/// A fresh temp database path.
fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("graphite-vm-where-{}-{tag}.db", std::process::id()));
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
    let r = match conn.query(&format!("EXPLAIN {sql}")) {
        Ok(r) => r,
        Err(e) => return format!("error: {e}"),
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
        .arg(SCHEMA.join(";"))
        .status()
        .unwrap();
    assert!(st.success());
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

/// Tables dumped after every write.
const TABLES: &[&str] = &["t", "u", "w", "v"];

/// The result-parity script (writes use the planner through DELETE and
/// UPDATE; the queries are joins).
const SCRIPT: &[&str] = &[
    "insert into t values(1, 2, 'x')",
    "insert into t values(2, 5, 'y')",
    "insert into t values(3, 5, 'q')",
    "insert into t values(5, null, 'x')",
    "insert into t values(10, '7', 'm')",
    "insert into t values(20, 1, null)",
    "insert into u values(1, 2, 'q')",
    "insert into u values('3', '2.5', 'x')",
    "insert into u values(5, 7, 'a')",
    "insert into u values(null, 1, 'k')",
    "insert into u values(2, null, 'y')",
    "insert into u values(7, 7, 'zz')",
    "insert into u values(5, 2, 'b')",
    "insert into w values('a', 1, x'00', 3)",
    "insert into w values('q', 2, null, 5)",
    "insert into w values('x', 5, null, '7')",
    "insert into w values('k', 7, null, 1)",
    "insert into w values('zz', null, null, 2)",
    "insert into v values(1, 'A', 1)",
    "insert into v values(5, 'b', 2)",
    "insert into v values(7, 'a', 3)",
];

/// Writes run after the queries, then the queries run again.
const WRITES: &[&str] = &[
    "delete from u where x between 2 and 5",
    "update t set c = 'between' where b between 1 and 5",
    "delete from w where q is not null and s > 4",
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

fn graphite_run(conn: &mut Connection, sql: &str) -> String {
    if sql.trim_start().to_ascii_lowercase().starts_with("select") {
        match conn.query(sql) {
            Ok(r) => {
                let s = r
                    .rows
                    .iter()
                    .map(|row| row.iter().map(quote).collect::<Vec<_>>().join(","))
                    .collect::<Vec<_>>()
                    .join("\n");
                if s.is_empty() { "ok".into() } else { s }
            }
            Err(e) => format!("error {e}"),
        }
    } else {
        match conn.execute(sql) {
            Ok(_) => "ok".into(),
            Err(e) => format!("error {e}"),
        }
    }
}

fn sorted(s: &str) -> Vec<&str> {
    let mut v: Vec<&str> = s.lines().collect();
    v.sort_unstable();
    v
}

fn graphite_dump(conn: &mut Connection) -> String {
    TABLES
        .iter()
        .map(|t| {
            format!(
                "{t}:\n{}",
                graphite_run(conn, &format!("select rowid, * from {t}"))
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn oracle_dump(db: &Path) -> String {
    TABLES
        .iter()
        .map(|t| {
            format!(
                "{t}:\n{}",
                oracle_run(db, &format!("select rowid, * from {t}"))
            )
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
    let mut check = |sql: &str, vm: &mut Connection, legacy: &mut Connection, must_vm: bool| {
        if vm.vm_compiles(sql) {
            on_vm += 1;
        } else if must_vm {
            failures.push(format!("--- {sql}\nVM does not compile it"));
        }
        let want = oracle_run(&odb, sql);
        let got = graphite_run(vm, sql);
        let got_legacy = graphite_run(legacy, sql);
        if want != got {
            failures.push(format!("--- {sql}\nsqlite3:\n{want}\nvm:\n{got}"));
        }
        if sorted(&got) != sorted(&got_legacy) {
            failures.push(format!("--- {sql}\nlegacy:\n{got_legacy}\nvm:\n{got}"));
        }
        if !sql.starts_with("select") {
            let (dv, dl, dor) = (graphite_dump(vm), graphite_dump(legacy), oracle_dump(&odb));
            if dv != dor || dv != dl {
                failures.push(format!(
                    "--- after {sql}\nsqlite3:\n{dor}\nvm:\n{dv}\nlegacy:\n{dl}"
                ));
            }
        }
    };
    for sql in SCRIPT {
        check(sql, &mut vm, &mut legacy, false);
    }
    for sql in CORPUS {
        check(sql, &mut vm, &mut legacy, true);
    }
    for sql in WRITES {
        check(sql, &mut vm, &mut legacy, true);
    }
    for sql in CORPUS {
        check(sql, &mut vm, &mut legacy, true);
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
        "{} failures ({on_vm} statements ran on the VM):\n{}",
        failures.len(),
        failures.join("\n")
    );
    eprintln!("{on_vm} statements ran on the VM");
}
