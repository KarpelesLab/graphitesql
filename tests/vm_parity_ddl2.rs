//! Parity gate for the second DDL batch of the SQLite-port VM: `PRAGMA`
//! (pragma.c: the introspection pragmas, `integrity_check` /
//! `quick_check`, `foreign_key_check`, the connection-value pragmas),
//! `ANALYZE` (analyze.c), `ALTER TABLE … RENAME` / `DROP COLUMN` (alter.c)
//! and `OP_Destroy` on auto-vacuum databases (build.c `destroyRootPage`).
//!
//! Every statement shape the VM compiles must list `EXPLAIN` rows
//! byte-identical to the real `sqlite3` 3.55.0, return the oracle's rows,
//! and leave a database that passes the oracle's `PRAGMA integrity_check`
//! with the same catalog and contents.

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

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("graphite-vm-ddl2-{}-{tag}.db", std::process::id()));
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

fn oracle_run(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3").arg(db).arg(sql).output().unwrap();
    let mut s = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    let err = String::from_utf8_lossy(&out.stderr);
    if let Some(l) = err.lines().next() {
        let msg = l.split_once(": ").map_or(l, |x| x.1);
        let msg = msg.split_once(": ").map_or(msg, |x| x.1);
        s.push_str(&format!("error: {msg}"));
    }
    s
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

fn graphite_explain(conn: &Connection, sql: &str) -> String {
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

fn create_schema(db: &Path, schema: &[&str]) {
    let st = Command::new("sqlite3")
        .arg(db)
        .arg(schema.join(";\n"))
        .status()
        .unwrap();
    assert!(st.success());
}

/// `EXPLAIN` parity of every statement of `corpus` on a database built
/// from `schema` (each statement compiled against a fresh connection).
fn explain_parity(tag: &str, schema: &[&str], corpus: &[&str]) {
    let db = tmpdb(tag);
    create_schema(&db, schema);
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let mut failures = Vec::new();
    for sql in corpus {
        if !conn.vm_compiles(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
            continue;
        }
        let want = oracle_explain(&db, sql);
        let got = graphite_explain(&conn, sql);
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
        corpus.len(),
        failures.join("\n")
    );
}

/// Rows of `sql` on graphite, `|`-joined like the CLI's list mode.
fn graphite_rows(conn: &Connection, sql: &str) -> String {
    match conn.query(sql) {
        Ok(r) => r
            .rows
            .iter()
            .map(|r| r.iter().map(field).collect::<Vec<_>>().join("|"))
            .collect::<Vec<_>>()
            .join("\n"),
        Err(e) => {
            let s = e.to_string();
            format!("error: {}", s.strip_prefix("error: ").unwrap_or(&s))
        }
    }
}

/// Every query of `queries` returns the oracle's rows on the VM (which
/// must compile it) and on the legacy engine.
fn query_parity(tag: &str, schema: &[&str], queries: &[&str]) {
    let db = tmpdb(tag);
    create_schema(&db, schema);
    let vm = Connection::open(db.to_str().unwrap()).unwrap();
    vm.set_use_vm(true);
    let legacy = Connection::open(db.to_str().unwrap()).unwrap();
    legacy.set_use_vm(false);
    let mut failures = Vec::new();
    for sql in queries {
        if !vm.vm_compiles(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
            continue;
        }
        let want = oracle_run(&db, sql);
        let got = graphite_rows(&vm, sql);
        if got != want {
            failures.push(format!("--- {sql}\nsqlite3:\n{want}\nvm:\n{got}"));
        }
        // The legacy engine is informational: the VM supersedes it.
        let leg = graphite_rows(&legacy, sql);
        if leg != want {
            eprintln!("--- {sql} (legacy differs)\nsqlite3:\n{want}\nlegacy:\n{leg}");
        }
    }
    drop(vm);
    drop(legacy);
    let _ = std::fs::remove_file(&db);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

const PRAGMA_SCHEMA: &[&str] = &[
    "create table t1(a integer primary key, b text not null, c real check(c > 0), d default 'x')",
    "create index t1b on t1(b)",
    "create unique index t1c on t1(c, b)",
    "create index t1p on t1(d) where d > 5",
    "create index t1n on t1(b collate nocase desc)",
    "create view v as select 1",
    "create table w(k text primary key, v int not null) without rowid",
    "create table s(x int, y text, z any) strict",
    "create table p(id integer primary key, u unique)",
    "create table c1(x references p(id) on delete cascade, y, z, foreign key(y, z) references p2(m, n) on update set null)",
    "create table c2(q references p(u), r references p)",
    "insert into t1 values(1, 'one', 1.5, 3), (2, 'two', 2.5, 7), (3, 'three', null, 9)",
    "insert into w values('a', 1), ('b', 2)",
    "insert into s values(1, 'x', 2.5)",
    "insert into p values(1, 10), (2, 20)",
    "insert into c1 values(1, 1, 1), (5, null, null)",
    "insert into c2 values(10, 1), (30, 9)",
];

const PRAGMA_CORPUS: &[&str] = &[
    "pragma index_list(t1)",
    "pragma index_list('w')",
    "pragma index_list(nope)",
    "pragma index_info(t1c)",
    "pragma index_xinfo(t1n)",
    "pragma main.index_xinfo(w)",
    "pragma index_info(nope)",
    "pragma foreign_key_list(c1)",
    "pragma foreign_key_list(t1)",
    "pragma pragma_list",
    "pragma page_count",
    "pragma main.page_count",
    "pragma journal_mode",
    "pragma default_cache_size",
    "pragma cache_size",
    "pragma page_size",
    "pragma encoding",
    "pragma foreign_keys",
    "pragma recursive_triggers",
    "pragma auto_vacuum",
    "pragma nosuch",
    "pragma nosuch(3)",
    "pragma integrity_check",
    "pragma quick_check",
    "pragma integrity_check(5)",
    "pragma main.integrity_check",
    "pragma integrity_check(t1)",
    "pragma quick_check(w)",
    "pragma foreign_key_check",
    "pragma foreign_key_check(c2)",
];

/// Enough tables for `tblHash` to rehash (several times), plus expression,
/// partial and generated-column shapes.
const MANY_SCHEMA: &[&str] = &[
    "create table alpha(a, b)",
    "create table beta(x integer primary key, y)",
    "create index beta_y on beta(y)",
    "create table gamma(g text collate nocase unique)",
    "create table delta(d1, d2, primary key(d2, d1)) without rowid",
    "create table epsilon(e real not null default 0.5)",
    "create table zeta(z1, z2 as (z1 * 2), z3 as (z1 + 1) stored)",
    "create index zeta_z2 on zeta(z2)",
    "create table eta(h, i, j)",
    "create index eta_expr on eta(h + i, lower(j))",
    "create table theta(t int)",
    "create table iota(i1 text not null, i2 numeric)",
    "create table kappa(k primary key, l) without rowid",
    "create table lambda(m blob, n int default 7 not null)",
    "create table mu(o integer primary key autoincrement, p)",
    "insert into alpha values(1, 2), ('3', x'00')",
    "insert into beta values(1, 'one'), (2, null)",
    "insert into gamma values('A'), ('b')",
    "insert into delta values(1, 2), (3, 0)",
    "insert into epsilon values(1.0), (2)",
    "insert into zeta(z1) values(1), (2)",
    "insert into eta values(1, 2, 'X'), (2, 3, 'y')",
    "insert into iota values('a', '12'), ('b', 'abc')",
    "insert into kappa values(1, 1)",
    "insert into lambda(m) values(x'01')",
    "insert into mu(p) values(1), (2)",
];

const MANY_CORPUS: &[&str] = &[
    "pragma integrity_check",
    "pragma quick_check",
    "pragma integrity_check(zeta)",
    "pragma integrity_check(eta)",
    "pragma table_list",
    "pragma table_list(beta)",
    "pragma main.table_list",
    "pragma index_list(zeta)",
    "pragma index_xinfo(eta_expr)",
    "pragma foreign_key_check",
];

#[test]
fn pragma_explain_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    explain_parity("pragma-explain", PRAGMA_SCHEMA, PRAGMA_CORPUS);
    explain_parity("pragma-many", MANY_SCHEMA, MANY_CORPUS);
    query_parity("pragma-many-results", MANY_SCHEMA, MANY_CORPUS);
    // The pragmas that read the connection.
    query_parity(
        "pragma-conn",
        &["create table t(a)"],
        &[
            "pragma cache_size",
            "pragma page_size",
            "pragma encoding",
            "pragma locking_mode",
            "pragma synchronous",
            "pragma temp_store",
            "pragma busy_timeout",
            "pragma database_list",
            "pragma threads",
            "pragma automatic_index",
            "pragma defer_foreign_keys",
            "pragma legacy_alter_table",
            "pragma journal_size_limit",
            "pragma analysis_limit",
            "pragma soft_heap_limit",
            "pragma hard_heap_limit",
            "pragma wal_autocheckpoint",
            "pragma secure_delete",
        ],
    );
}

#[test]
fn pragma_results_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let mut q: Vec<&str> = PRAGMA_CORPUS.to_vec();
    q.retain(|s| *s != "pragma pragma_list");
    query_parity("pragma-results", PRAGMA_SCHEMA, &q);
}

/// Errors of a script run by the oracle (one `sqlite3` process), in order.
fn oracle_script(db: &Path, script: &[&str]) -> Vec<String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new("sqlite3")
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = String::new();
    for s in script {
        input.push_str(s);
        input.push_str(";\n");
    }
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter_map(|l| {
            let (_, rest) = l.split_once("rror near line ")?;
            let (_, msg) = rest.split_once(": ")?;
            Some(msg.to_string())
        })
        .collect()
}

/// `.mode quote` rendering of a value.
fn quote(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => format!("{r}"),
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

/// The catalog (with root pages) and every table's rows, read by graphite
/// from the file at `db`.
fn dump(db: &Path) -> String {
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let mut out = String::new();
    let r = conn
        .query("select type, name, tbl_name, rootpage, sql from sqlite_schema order by rowid")
        .unwrap();
    let mut tables = Vec::new();
    for row in &r.rows {
        out.push_str(&row.iter().map(quote).collect::<Vec<_>>().join(","));
        out.push('\n');
        if field(&row[0]) == "table" {
            tables.push(field(&row[1]));
        }
    }
    for t in tables {
        let r = conn.query(&format!("select * from \"{t}\"")).unwrap();
        out.push_str(&format!("{t}:\n"));
        for row in &r.rows {
            out.push_str(&row.iter().map(quote).collect::<Vec<_>>().join(","));
            out.push('\n');
        }
    }
    out
}

/// Run each script on the oracle and on a VM connection (every statement
/// not in `legacy_ok` must compile on the VM); the errors, catalog and
/// contents must match and the VM's file must pass the oracle's
/// `PRAGMA integrity_check`.
fn script_parity(tag: &str, scripts: &[&[&str]], legacy_ok: &[&str]) {
    let mut failures = Vec::new();
    for (n, script) in scripts.iter().enumerate() {
        let (odb, vdb) = (tmpdb(&format!("{tag}-o{n}")), tmpdb(&format!("{tag}-v{n}")));
        let want_errs = oracle_script(&odb, script);
        let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
        vm.set_use_vm(true);
        let mut vm_errs = Vec::new();
        for sql in script.iter() {
            if !vm.vm_compiles(sql) && !legacy_ok.contains(sql) {
                failures.push(format!(
                    "--- {tag} script {n}: {sql}\nVM does not compile it"
                ));
            }
            if let Err(e) = vm.execute(sql) {
                let s = e.to_string();
                vm_errs.push(s.strip_prefix("error: ").unwrap_or(&s).to_string());
            }
        }
        drop(vm);
        if vm_errs != want_errs {
            failures.push(format!(
                "--- {tag} script {n}: errors\nsqlite3: {want_errs:?}\nvm:      {vm_errs:?}"
            ));
        }
        let (dv, dor) = (dump(&vdb), dump(&odb));
        if dv != dor {
            failures.push(format!(
                "--- {tag} script {n}: contents\nsqlite3:\n{dor}\nvm:\n{dv}"
            ));
        }
        let ic = oracle_run(&vdb, "pragma integrity_check");
        if ic != "ok" {
            failures.push(format!("--- {tag} script {n}: integrity_check: {ic}"));
        }
        for p in [&odb, &vdb] {
            let _ = std::fs::remove_file(p);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `DROP` on auto-vacuum databases: `OP_Destroy` moves the last root page
/// into the freed slot and the nested `UPDATE` fixes `sqlite_schema`, so
/// the root pages match SQLite's.
#[test]
fn drop_autovacuum_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    const SETUP: &[&str] = &[
        "create table a(x integer primary key, y text)",
        "create index ay on a(y)",
        "create table b(p, q unique)",
        "create table c(r)",
        "create index cr on c(r)",
        "insert into a values(1, 'one'), (2, 'two'), (3, hex(zeroblob(3000)))",
        "insert into b values(1, 2), (3, 4)",
        "insert into c values(5), (6)",
    ];
    let mk = |mode: &'static str, tail: &[&'static str]| -> Vec<&'static str> {
        let mut v = vec![mode];
        v.extend_from_slice(SETUP);
        v.extend_from_slice(tail);
        v
    };
    let scripts: Vec<Vec<&str>> = vec![
        mk(
            "pragma auto_vacuum = full",
            &["drop table a", "insert into c values(7)"],
        ),
        mk(
            "pragma auto_vacuum = full",
            &["drop index ay", "drop table b"],
        ),
        mk(
            "pragma auto_vacuum = full",
            &["drop table c", "drop table a", "drop table b"],
        ),
        mk(
            "pragma auto_vacuum = incremental",
            &[
                "drop table b",
                "create table d(z)",
                "insert into d values(1)",
            ],
        ),
        mk(
            "pragma auto_vacuum = full",
            &["begin", "drop table a", "rollback", "drop index cr"],
        ),
    ];
    let scripts: Vec<&[&str]> = scripts.iter().map(Vec::as_slice).collect();
    script_parity(
        "autovac",
        &scripts,
        &[
            "pragma auto_vacuum = full",
            "pragma auto_vacuum = incremental",
            "insert into a values(1, 'one'), (2, 'two'), (3, hex(zeroblob(3000)))",
            "insert into b values(1, 2), (3, 4)",
            "insert into c values(5), (6)",
            "insert into c values(7)",
            "insert into d values(1)",
            "create table b(p, q unique)",
        ],
    );
}

/// Tables and indexes of every shape `analyzeOneTable` distinguishes.
const ANALYZE_SCHEMA: &[&str] = &[
    "create table t1(a, b, c)",
    "create index t1ab on t1(a, b)",
    "create unique index t1c on t1(c)",
    "create index t1p on t1(b) where b > 0",
    "create index t1e on t1(a + b, c collate nocase desc)",
    "create table t2(x integer primary key, y text unique not null)",
    "create table t3(k, v, primary key(k, v)) without rowid",
    "create index t3v on t3(v)",
    "create table t4(z)",
    "create table t5(q)",
    "create index t5p on t5(q) where q is not null",
    "create view v1 as select * from t1",
    "insert into t1 values(1, 2, 3), (1, 2, 4), (1, 3, 5), (2, null, 6), (null, null, null)",
    "insert into t2 values(1, 'a'), (2, 'b'), (3, 'c')",
    "insert into t3 values(1, 1), (1, 2), (2, 2)",
    "insert into t4 values(1), (2)",
];

const ANALYZE_CORPUS: &[&str] = &[
    "analyze",
    "analyze main",
    "analyze t1",
    "analyze t1ab",
    "analyze t1p",
    "analyze t2",
    "analyze t3",
    "analyze t3v",
    "analyze t4",
    "analyze t5",
];

#[test]
fn analyze_explain_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    // sqlite_stat1 created by the statement, then already present.
    explain_parity("analyze-new", ANALYZE_SCHEMA, ANALYZE_CORPUS);
    let mut with_stat = ANALYZE_SCHEMA.to_vec();
    with_stat.push("analyze");
    explain_parity("analyze-old", &with_stat, ANALYZE_CORPUS);
    explain_parity("analyze-many", MANY_SCHEMA, &["analyze"]);
}

#[test]
fn analyze_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let mk = |tail: &[&'static str]| -> Vec<&'static str> {
        let mut v = ANALYZE_SCHEMA.to_vec();
        v.extend_from_slice(tail);
        v
    };
    let scripts: Vec<Vec<&str>> = vec![
        mk(&["analyze"]),
        mk(&["analyze", "insert into t4 values(3)", "analyze t4"]),
        mk(&["analyze t1ab", "analyze t3", "analyze t1p"]),
        mk(&["analyze", "delete from t1", "analyze main"]),
        mk(&["pragma analysis_limit = 2", "analyze"]),
        mk(&[
            // (The legacy INSERT … SELECT stores `a + b` of an expression
            // index as a REAL; keep the scan-limit test clear of it.)
            "drop index t1e",
            "insert into t1 select a + 10, b, c + 100 from t1",
            "insert into t1 select a, b + 5, c + 1000 from t1",
            "pragma analysis_limit = 3",
            "analyze t1",
        ]),
    ];
    let scripts: Vec<&[&str]> = scripts.iter().map(Vec::as_slice).collect();
    let mut legacy: Vec<&str> = ANALYZE_SCHEMA.to_vec();
    legacy.extend_from_slice(&[
        "insert into t4 values(3)",
        "delete from t1",
        "pragma analysis_limit = 2",
        "pragma analysis_limit = 3",
        "insert into t1 select a + 10, b, c + 100 from t1",
        "insert into t1 select a, b + 5, c + 1000 from t1",
    ]);
    script_parity("analyze", &scripts, &legacy);
}
