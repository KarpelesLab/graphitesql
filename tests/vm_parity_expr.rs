//! Parity gate for the VM's expressions and functions (expr.c, the
//! expression parts of resolve.c, func.c / callback.c function lookup):
//!
//! * an `EXPLAIN` corpus whose listings must be byte-identical to the real
//!   `sqlite3` (3.55.0) engine;
//! * a result script run on the oracle, on graphite with the VM forced on and
//!   on graphite's legacy executor, whose rows (and table contents after
//!   writes, plus the oracle's `PRAGMA integrity_check` of the VM-written
//!   file) must agree. Every script statement must compile on the VM unless
//!   it is listed in `LEGACY_OK`.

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
    "create table n(k text collate nocase, v)",
];

/// Statements whose `EXPLAIN` must match the oracle byte for byte.
const EXPLAIN_CORPUS: &[&str] = &[
    // functions: plain, constant-factored, volatile, NEEDCOLL, length/typeof
    "select abs(x), upper(z) from u",
    "select abs(-5), random(), x from u",
    "select abs(-5)",
    "select length(z), typeof(y), octet_length(z) from u",
    "select max(x, y), min(1, x, 2) from u",
    "select max(k, 'b') from n",
    "select nullif(x, 1) from u",
    "select substr(z, 1, 2), replace(z, 'a', 'b'), instr(z, 'q') from u",
    "select round(y), round(y, 1), hex(z), quote(z) from u",
    "select printf('%d-%s', x, z), char(65, 66) from u",
    "select concat(x, z), concat_ws('-', x, y, z) from u",
    "select changes(), total_changes(), last_insert_rowid()",
    "select sqlite_version()",
    "select date('2024-01-01'), datetime(x, 'unixepoch') from u",
    "select ABS(x), Upper(z) from u",
    "select zeroblob(2), unhex('41'), unicode(z) from u",
    "select json_extract('{\"a\":1}', '$.a'), json(z) from u",
    // inline functions
    "select coalesce(x, y, z) from u",
    "select ifnull(x, 7) from u",
    "select iif(x > 1, 'a', 'b'), if(x, 1, 2) from u",
    "select likely(x), unlikely(y), likelihood(z, 0.5) from u",
    "select coalesce(x, 1) + 1 from u",
    // LIKE / GLOB / -> / ->>
    "select z like 'a%', z glob 'a*', z not like 'b%' from u",
    "select x from u where z like 'q%'",
    "select x from u where z glob 'q*'",
    "select z like 'a!%' escape '!' from u",
    "select z -> '$.a', z ->> '$.b' from u",
    // IN (list)
    "select x in (1, 2, 3) from u",
    "select x in (1, 2) from u",
    "select x not in (1, 2, 3) from u",
    "select x from u where x in (1, 2, 3)",
    "select x from u where x not in (1, 2, 3)",
    "select x from u where x in (1, y)",
    "select x in (y, z, 3) from u",
    "select x in (1) from u",
    "select x in () from u",
    "select 1 in (1, 2, 3)",
    "select z in ('a', 'b', 'c') from u",
    "select k in ('a', 'b', 'c') from n",
    "select c from t where c in ('a', 'b', 'c', 'd')",
    // row values / vector comparisons
    "select (x, y) = (1, 2) from u",
    "select (x, y) < (1, 2), (x, y) >= (1, 2) from u",
    "select (x, y, z) <> (1, 2, 3) from u",
    "select (x, y) is (1, 2), (x, y) is not (1, 2) from u",
    "select x from u where (x, y) > (1, 2)",
    "select (x, y) between (1, 2) and (3, 4) from u",
    // IS [NOT] DISTINCT FROM
    "select x is distinct from y, x is not distinct from y from u",
    // CASE / CAST / COLLATE edge cases
    "select case x when 1 then 'a' when 2 then 'b' else 'c' end from u",
    "select case when x then 1 end from u",
    "select cast(x as text), cast(y as integer), cast(z as real) from u",
    "select z collate nocase = 'A' from u",
    "select x from u where z = 'a' collate nocase",
    // DML with functions
    "insert into u values(abs(-1), random(), upper('a'))",
    "insert into u values(coalesce(?, 1), 2, 3)",
    "update u set z = upper(z) where x in (1, 2, 3)",
    "update u set x = abs(x) where z like 'a%'",
    "delete from u where lower(z) = 'q'",
    "delete from u where x in (1, 2, 3, 4)",
    // joins
    "select a, x from t, u where a = x and upper(c) = 'A'",
    "select a, x from t join u on a = x where x in (1, 2, 3)",
    "select a, x from t, u where (a, b) = (x, y) and coalesce(z, c) <> 'q'",
    "select a, k from t left join n on c = k where abs(a) > 1",
    "select a, x, max(a, x) from t, u where c in ('a', 'b', 'c', 'd') and x = a",
];

/// Statements that run on the result script.
const SCRIPT: &[&str] = &[
    "insert into u values(1, 2.5, 'q')",
    "insert into u values(-3, null, 'Abc')",
    "insert into u values(null, 7, 'zzz')",
    "insert into u values(4, 1.5, '{\"a\":[1,2],\"b\":\"x\"}')",
    "insert into u values(abs(-9), length('hello'), upper('mixed'))",
    "insert into u values(coalesce(null, 11), ifnull(null, 3), lower('LOW'))",
    "insert into t values(1, 2, 'a')",
    "insert into t values(2, 'x', 'b')",
    "insert into t values(3, null, 'c')",
    "insert into t values(4, 2.5, 'd')",
    "insert into n values('Apple', 1)",
    "insert into n values('banana', 2)",
    "insert into n values('CHERRY', 3)",
    "select abs(x), upper(z), lower(z) from u",
    "select abs(-5), x from u",
    "select length(z), typeof(y), typeof(x), octet_length(z) from u",
    "select max(x, y), min(1, x, 2) from u",
    "select nullif(x, 1), ifnull(y, 'none') from u",
    "select nullif(z, 'ABC' collate nocase), max(z collate nocase, 'ZZ'), max(z, 'ZZ') from u",
    "select min(k, 'b'), max('B', k), nullif(k, 'apple') from n",
    "select substr(z, 1, 2), replace(z, 'a', 'b'), instr(z, 'q') from u",
    "select round(y), round(y, 1), hex(z), quote(z), quote(y) from u",
    "select printf('%d-%s', x, z), char(65, 66) from u",
    "select concat(x, z), concat_ws('-', x, y, z) from u",
    "select coalesce(x, y, z), ifnull(x, 7) from u",
    "select iif(x > 1, 'a', 'b'), if(x, 1, 2) from u",
    "select likely(x), unlikely(y), likelihood(z, 0.5) from u",
    "select z like 'a%', z glob 'A*', z not like 'b%', z like 'Q' from u",
    "select x from u where z like 'q%'",
    "select x from u where z glob '*z*'",
    "select z like 'a!%' escape '!' from u",
    "select json_extract(z, '$.a'), z -> '$.a', z ->> '$.b', z -> '$.a[1]' from u where x = 4",
    "select json_array(json(z)), json_object('k', z -> '$.a') from u where x = 4",
    "select x in (1, 2, 3), x not in (1, 2, 3), x in (1, y), x in (1) from u",
    "select x from u where x in (1, 4, 9)",
    "select x from u where x not in (1, 4, 9)",
    "select x, y in (2.5, 7) from u",
    "select z in ('q', 'zzz', 'nope'), x in () from u",
    "select k in ('apple', 'x', 'y'), k from n",
    "select c from t where c in ('a', 'c', 'q', 'r')",
    "select b in (2, 'x', 2.5, 99) from t",
    "select (x, y) = (1, 2.5), (x, y) < (4, 0), (x, y) >= (1, 2.5) from u",
    "select (x, y, z) <> (1, 2.5, 'q'), (x, y) is (null, 7), (x, y) is not (1, 2.5) from u",
    "select x from u where (x, y) > (1, 2)",
    "select (x, y) between (1, 2) and (4, 4) from u",
    "select x is distinct from y, x is not distinct from 1 from u",
    "select case x when 1 then 'a' when 4 then 'b' else 'c' end from u",
    "select cast(x as text), cast(y as integer), cast(z as real) from u",
    "select z collate nocase = 'abc' from u",
    "select date('2024-01-31', '+1 day'), datetime(1700000000, 'unixepoch')",
    "select sqlite_version() = sqlite_version(), typeof(random()), length(randomblob(4))",
    "select a, x from t, u where a = x and upper(c) <> 'Q'",
    "select a, x, max(a, x) from t, u where x = a and c in ('a', 'b', 'd', 'e')",
    "select a, k, v from t left join n on c = lower(k) where abs(a) > 0",
    "select a, x from t, u where (a, c) <> (x, z) and x in (1, 4, 9)",
    "update u set z = upper(z) where x in (1, 4, 9)",
    "update u set y = round(y * 2) where z like 'a%'",
    "update u set x = coalesce(x, 0) + 1",
    "delete from u where lower(z) = 'zzz'",
    "delete from u where x in (2, 3)",
    "select typeof(changes()), typeof(total_changes()), typeof(last_insert_rowid())",
    "select * from u",
];

/// Statements the VM declines today because a WHERE-clause `IN` term needs
/// the planner (whereexpr.c `exprAnalyze` of `TK_IN`), which is not ported
/// yet: they run on legacy. In the `EXPLAIN` corpus they are compared only
/// once they compile, so they start being checked as soon as the planner
/// accepts them.
const LEGACY_OK: &[&str] = &[
    // An IN term driving a loop, and splitting a row-value WHERE term into
    // its columns (whereexpr.c), are not ported by the planner yet.
    "select a, x from t join u on a = x where x in (1, 2, 3)",
    "select a, x from t, u where (a, b) = (x, y) and coalesce(z, c) <> 'q'",
    // The planner does not port the LIKE/GLOB optimization (whereexpr.c
    // isLikeOrGlob) yet and declines any LIKE/GLOB WHERE term.
    "select x from u where z like 'q%'",
    "select x from u where z glob 'q*'",
    "select x from u where z glob '*z*'",
    "update u set x = abs(x) where z like 'a%'",
    "update u set y = round(y * 2) where z like 'a%'",
    "select x from u where x in (1, 2, 3)",
    "select x from u where x not in (1, 2, 3)",
    "select x from u where x in (1, y)",
    "select c from t where c in ('a', 'b', 'c', 'd')",
    "update u set z = upper(z) where x in (1, 2, 3)",
    "delete from u where x in (1, 2, 3, 4)",
    "select x from u where x in (1, 4, 9)",
    "select x from u where x not in (1, 4, 9)",
    "select c from t where c in ('a', 'c', 'q', 'r')",
    "select a, x from t, u where a = x and upper(c) <> 'Q'",
    "select a, x, max(a, x) from t, u where x = a and c in ('a', 'b', 'd', 'e')",
    "select a, k, v from t left join n on c = lower(k) where abs(a) > 0",
    "select a, x from t, u where (a, c) <> (x, z) and x in (1, 4, 9)",
    "update u set z = upper(z) where x in (1, 4, 9)",
    "delete from u where x in (2, 3)",
];

/// Statements where graphite's legacy executor diverges from sqlite3 (its
/// scalar `min()`/`max()` ignore the arguments' collation; it picks another
/// join order, so unordered rows come out differently): the VM is compared
/// with the oracle only.
const LEGACY_DIFFERS: &[&str] = &[
    "select a, x from t, u where (a, c) <> (x, z) and x in (1, 4, 9)",
    "select nullif(z, 'ABC' collate nocase), max(z collate nocase, 'ZZ'), max(z, 'ZZ') from u",
    "select min(k, 'b'), max('B', k), nullif(k, 'apple') from n",
];

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("graphite-vm-expr-{}-{tag}.db", std::process::id()));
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
        return "VM does not compile it".into();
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
fn expr_explain_matches_sqlite() {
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
    let mut failures = Vec::new();
    for sql in EXPLAIN_CORPUS {
        let want = oracle_explain(&db, sql);
        let got = graphite_explain(&db, sql);
        if LEGACY_OK.contains(sql) && got == "VM does not compile it" {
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
        EXPLAIN_CORPUS.len(),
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

const TABLES: &[&str] = &["t", "u", "w", "n"];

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
fn expr_results_match_sqlite_and_legacy() {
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
        if !LEGACY_DIFFERS.contains(sql)
            && (got_vm != got_legacy
                || err_vm.as_ref().map(|e| e.0) != err_legacy.as_ref().map(|e| e.0))
        {
            failures.push(format!(
                "--- {sql}\nlegacy: {got_legacy} {err_legacy:?}\nvm:     {got_vm} {err_vm:?}"
            ));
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
