//! Parity gates for virtual tables and table-valued functions on the
//! SQLite-port VM (`src/vm/codegen/vtab.rs`, `src/vm/planner/wherevtab.rs`,
//! `src/vm/vdbe/exec_vtab.rs`, `src/vtab/vm_modules.rs`):
//!
//! * `explain_matches_sqlite`: `EXPLAIN` and `EXPLAIN QUERY PLAN` of every
//!   corpus statement are identical to the real `sqlite3` (3.55.0) output
//!   (the `vtab:<address>` P4 of `OP_VOpen` normalized), and every corpus
//!   statement compiles on the VM.
//! * `results_match_sqlite_and_legacy`: query rows must match `sqlite3`
//!   exactly and the legacy engine as a multiset.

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
    "create table j(id integer primary key, doc text)",
];

const DATA: &[&str] = &[
    "insert into t values(1, 2, 'x')",
    "insert into t values(2, 5, 'y')",
    "insert into t values(3, 7, '[1,2]')",
    "insert into j values(1, '{\"a\":1,\"b\":[1,2,{\"c\":3}],\"d\":\"str\"}')",
    "insert into j values(2, '[10,20.5,null,true,\"x\"]')",
    "insert into j values(3, '{}')",
];

/// Statements whose `EXPLAIN` / `EXPLAIN QUERY PLAN` must match `sqlite3`
/// and whose results must match `sqlite3` and the legacy engine.
const CORPUS: &[&str] = &[
    // generate_series.
    "select * from generate_series(1,10)",
    "select value from generate_series(1,10) where value>3",
    "select value from generate_series(1,20,3)",
    "select value from generate_series(10,1,-2)",
    "select * from generate_series(1,100) where value between 5 and 9",
    "select value from generate_series(1,10) where value=4",
    "select value from generate_series(1,10) order by value desc",
    "select value from generate_series(1,10) order by value",
    "select value from generate_series(1,50) limit 5",
    "select value from generate_series(1,50) limit 5 offset 3",
    "select value, start, stop, step from generate_series(2,8,2)",
    "select rowid, value from generate_series(5,7)",
    "select count(*), sum(value) from generate_series(1,1000)",
    "select a, value from t, generate_series(1, t.b)",
    "select a, value from t join generate_series(1, 3) on value = a",
    "select * from generate_series(1,5) as g where g.value % 2 = 0",
    "select value from generate_series(1,10) where value > 2 and value < 6",
    "select value from generate_series(1,10) where value != 4",
    "select x.value, y.value from generate_series(1,3) x, generate_series(1,2) y",
    "select (select count(*) from generate_series(1, a)) from t",
    "select * from t where a in (select value from generate_series(1,2))",
    "select * from generate_series(1,3) left join t on t.a = value",
    // json_each / json_tree.
    "select * from json_each('[1,2,3]')",
    "select key, value, type from json_each('{\"x\":1,\"y\":[2,3]}')",
    "select * from json_tree('{\"x\":1,\"y\":[2,{\"z\":3}]}')",
    "select key, value from json_each('{\"a\":{\"b\":1}}', '$.a')",
    "select fullkey, atom from json_tree('[1,[2,[3]]]')",
    "select j.id, e.key, e.value from j, json_each(j.doc) e",
    "select j.id, count(*) from j, json_tree(j.doc) group by j.id",
    "select value from json_each('[5,3,9]') order by value",
    "select value from json_each('[5,3,9]') where value > 4",
    "select json, root from json_each('[1]')",
    "select rowid, key from json_each('[7,8]')",
    "select * from jsonb_each('[1,{\"a\":2}]')",
    "select key, type from jsonb_tree('{\"a\":[1]}')",
    "select value from json_each('[1,[2],{\"a\":3}]')",
    "select json_type(value) from json_each('[1,[2],{\"a\":3}]')",
    "select key from json_each(null)",
    "select * from j where exists (select 1 from json_each(j.doc) where type = 'array')",
    // pragma_* table-valued functions.
    "select * from pragma_table_info('t')",
    "select name from pragma_table_info('t') order by cid desc",
    "select * from pragma_index_list('t')",
    "select * from pragma_index_info('tb')",
    "select name, type from pragma_table_xinfo('j')",
    "select count(*) from pragma_table_list",
    "select name, builtin, type, enc, narg from pragma_function_list where name = 'abs'",
    "select m.name, c.name from (select 't' as name union all select 'j') m, pragma_table_info(m.name) c",
    "select m.name, c.name from (select 't' as name union all select 'j') m join pragma_table_info as c on c.arg = m.name",
    "select * from pragma_table_info where arg = 't'",
    "select cid, name from pragma_table_info('t') where name like 'b%'",
    // Joins, constraints and shapes around virtual tables.
    "select a, value from t left join generate_series(1, 2) on value = t.b",
    "select a, e.value from t left join json_each(t.c) e",
    "select value from generate_series(1,10) where value = 3 or value = 7",
    "select value from generate_series(1,10) where value in (2, 4)",
    "select value from generate_series(1,10) where value like '1%'",
    "select key from json_each('{\"ab\":1,\"b\":2}') where key glob 'a*'",
    "select key from json_each('{\"ab\":1,\"b\":2}') where key is not null and value <> 2",
    "select value from generate_series(1,10) where value is 5",
    "select value from generate_series(1,10) where value is not 5",
    "select value from generate_series(1, 30, 7) where value > 9 order by value desc limit 2",
    "select distinct value % 3 from generate_series(1,10)",
    "select value % 3, count(*) from generate_series(1,10) group by 1",
    "select * from generate_series(1,3) union all select * from generate_series(7,8)",
    "select value from generate_series(1,3) where value > (select min(b) from t)",
    "select e.value, f.value from json_each('[[1,2],[3]]') e, json_each(e.value) f",
    "select * from json_tree('{\"a\":[1,2]}', '$.a')",
    "select key, path from json_tree('{\"a\":{\"b\":[1]}}') where type = 'integer'",
    "select * from json_each('[1,2,3]') where rowid = 1",
    "select * from generate_series(1, 5) where value > ?1",
    "select * from generate_series(?1, ?2)",
    "select value from generate_series(0, 1000000000) limit 3",
    "select a, (select group_concat(value) from generate_series(1, t.a)) from t",
    "with c(x) as (select 3) select value from c, generate_series(1, c.x)",
    "select max(value), min(value) from generate_series(3, 9)",
    "select min(value) from generate_series(3, 9)",
    "select g.* from generate_series(1, 2) g",
    "select * from generate_series(1, 2) g, t where g.value = t.a",
    "select * from (select value from generate_series(1, 3)) where value > 1",
    "select * from (select value v from generate_series(1, 4)) s, generate_series(1, s.v) g2",
    "select a from t where exists (select 1 from generate_series(1, 6) where value = t.b)",
    "select a, (select key from json_each(t.c) where value = 2) from t",
    "select * from json_each('[1,2]') natural join json_each('[1,3]')",
    "select * from pragma_page_size",
    "select * from pragma_table_info('t', 'main')",
];

/// Statements on which the legacy engine is known to disagree with
/// `sqlite3` (the VM agrees).
const LEGACY_DIFFERS: &[&str] = &["select * from generate_series(?1, ?2)"];

/// Statements that must fail on `sqlite3` and the VM alike.
const ERRORS: &[&str] = &[
    "select * from generate_series",
    "select * from json_each('[1]', 'x')",
    "select * from json_each('[1', '$')",
    "select * from t(1)",
    "select * from generate_series(1,2,3,4)",
    "select * from json_each()",
    "select * from json_each('[1]') where json = '[2]' and root = 'x'",
    "select * from pragma_nosuchpragma",
    "select * from pragma_table_info('t', 'main', 3)",
];

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("graphite-vm-vtab-{}-{tag}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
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

/// Replace the `vtab:<hex address>` P4 of `OP_VOpen` by `vtab:*`.
fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("vtab:") {
        out.push_str(&rest[..i + 5]);
        out.push('*');
        rest = rest[i + 5..].trim_start_matches(|c: char| c.is_ascii_hexdigit());
    }
    out.push_str(rest);
    out
}

fn oracle_explain(db: &Path, kw: &str, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".explain off")
        .arg("-list")
        .arg(db)
        .arg(format!("{kw} {sql}"))
        .output()
        .unwrap();
    normalize(String::from_utf8_lossy(&out.stdout).trim_end())
}

fn graphite_explain(conn: &Connection, kw: &str, sql: &str) -> String {
    let r = match conn.query(&format!("{kw} {sql}")) {
        Ok(r) => r,
        Err(e) => return format!("error: {e}"),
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
    normalize(
        &r.rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|v| caret(field(v)))
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn setup_oracle(db: &Path) {
    let st = Command::new("sqlite3")
        .arg(db)
        .arg([SCHEMA, DATA].concat().join(";"))
        .status()
        .unwrap();
    assert!(st.success());
}

#[test]
fn explain_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb("explain");
    setup_oracle(&db);
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let mut failures = Vec::new();
    for sql in CORPUS {
        if let Err(e) = conn.vm_compile_error(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it: {e}"));
            continue;
        }
        for kw in ["EXPLAIN", "EXPLAIN QUERY PLAN"] {
            let want = oracle_explain(&db, kw, sql);
            let got = graphite_explain(&conn, kw, sql);
            if want != got {
                failures.push(format!(
                    "--- {kw} {sql}\n=== sqlite3:\n{want}\n=== graphite:\n{got}\n"
                ));
            }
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
        Err(_) => "error".into(),
    }
}

fn sorted(s: &str) -> Vec<&str> {
    let mut v: Vec<&str> = s.lines().collect();
    v.sort_unstable();
    v
}

#[test]
fn results_match_sqlite_and_legacy() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let (odb, vdb, ldb) = (tmpdb("oracle"), tmpdb("vm"), tmpdb("legacy"));
    setup_oracle(&odb);
    let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
    let mut legacy = Connection::create(ldb.to_str().unwrap()).unwrap();
    vm.set_use_vm(true);
    legacy.set_use_vm(false);
    for sql in SCHEMA.iter().chain(DATA) {
        vm.execute(sql).unwrap();
        legacy.execute(sql).unwrap();
    }
    let mut failures = Vec::new();
    for sql in CORPUS {
        if let Err(e) = vm.vm_compile_error(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it: {e}"));
        }
        let want = oracle_run(&odb, sql);
        let got = graphite_run(&mut vm, sql);
        let got_legacy = graphite_run(&mut legacy, sql);
        if want != got {
            failures.push(format!("--- {sql}\nsqlite3:\n{want}\nvm:\n{got}"));
        }
        // The legacy engine has no jsonb_each / jsonb_tree, and its
        // generate_series treats a NULL bound as 0.
        if got_legacy != "error"
            && !LEGACY_DIFFERS.contains(sql)
            && sorted(&got) != sorted(&got_legacy)
        {
            failures.push(format!("--- {sql}\nlegacy:\n{got_legacy}\nvm:\n{got}"));
        }
    }
    for sql in ERRORS {
        let want = oracle_run(&odb, sql);
        let got = graphite_run(&mut vm, sql);
        if want != got {
            failures.push(format!("--- {sql}\nsqlite3:\n{want}\nvm:\n{got}"));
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
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// A trigger whose body scans a table-valued function, fired by a
/// statement that scans one too (the trigger frame has its own virtual
/// table cursors).
#[test]
fn trigger_with_table_valued_function() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let script: &[&str] = &[
        "create table src(doc)",
        "create table log(x, y)",
        "create trigger tr after insert on src begin \
         insert into log select new.doc, value from json_each(new.doc); end",
        "insert into src select value from json_each('[\"[1]\",\"[2,3]\",\"[]\"]')",
        "insert into src select json_array(value, value * 10) from generate_series(4, 5)",
    ];
    let (odb, vdb) = (tmpdb("trig-oracle"), tmpdb("trig-vm"));
    let st = Command::new("sqlite3")
        .arg(&odb)
        .arg(script.join(";"))
        .status()
        .unwrap();
    assert!(st.success());
    let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
    vm.set_use_vm(true);
    for sql in script {
        vm.execute(sql).unwrap();
    }
    for sql in &script[3..] {
        if let Err(e) = vm.vm_compile_error(sql) {
            panic!("{sql}: VM does not compile it: {e}");
        }
    }
    let q = "select * from log order by rowid";
    let want = oracle_run(&odb, q);
    let got = graphite_run(&mut vm, q);
    drop(vm);
    let ic = oracle_run(&vdb, "pragma integrity_check");
    for p in [&odb, &vdb] {
        let _ = std::fs::remove_file(p);
    }
    assert_eq!(want, got);
    assert_eq!(ic, "'ok'");
}
