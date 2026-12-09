//! Parity gate for the connection-state pragmas on the SQLite-port VM
//! (pragma.c): the flag pragmas, the value pragmas (`busy_timeout`,
//! `cache_size`, `cache_spill`, `threads`, the heap limits, …),
//! `journal_mode` / `wal_checkpoint` / `incremental_vacuum` /
//! `auto_vacuum` / `optimize`, and `function_list` / `module_list`.
//!
//! Every statement must compile on the VM with `EXPLAIN` rows identical to
//! the real `sqlite3` 3.55.0, and a script of them run through the
//! `graphitesql` shell must print what the `sqlite3` shell prints.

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
    p.push(format!(
        "graphite-vm-pragma2-{}-{tag}.db",
        std::process::id()
    ));
    for suffix in ["", "-wal", "-journal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", p.display()));
    }
    p
}

fn cleanup(p: &Path) {
    for suffix in ["", "-wal", "-journal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", p.display()));
    }
}

/// Stdout then stderr of a shell run of `sql` on `db`.
fn shell(bin: &str, db: &str, sql: &str) -> String {
    // (The graphitesql shell on the VM, whatever GRAPHITESQL_VM says.)
    let out = Command::new(bin)
        .env("GRAPHITESQL_VM", "1")
        .arg(db)
        .arg(sql)
        .output()
        .unwrap();
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    // The error location differs between the shells' argument parsers:
    // compare the message.
    for l in String::from_utf8_lossy(&out.stderr).lines() {
        let msg = l.rsplit_once(": ").map_or(l, |x| x.1);
        s.push_str(&format!("error: {msg}\n"));
    }
    s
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

fn graphite_explain(conn: &Connection, sql: &str) -> String {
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

fn oracle_explain(db: &str, sql: &str) -> String {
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

/// Every statement compiles on the VM, with the oracle's `EXPLAIN`.
fn explain_parity(tag: &str, schema: &str, corpus: &[&str]) {
    let db = tmpdb(tag);
    let st = Command::new("sqlite3")
        .arg(&db)
        .arg(schema)
        .status()
        .unwrap();
    assert!(st.success());
    let path = db.to_str().unwrap();
    let conn = Connection::open(path).unwrap();
    let mut failures = Vec::new();
    for sql in corpus {
        if let Err(e) = conn.vm_compile_error(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it: {e}"));
            continue;
        }
        let want = oracle_explain(path, sql);
        let got = graphite_explain(&conn, sql);
        if want != got {
            failures.push(format!(
                "--- {sql}\n=== sqlite3:\n{want}\n=== graphite:\n{got}\n"
            ));
        }
    }
    drop(conn);
    cleanup(&db);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The `graphitesql` shell prints what the `sqlite3` shell prints for
/// `script`, on a new file database and on `:memory:`.
fn script_parity(tag: &str, script: &str) {
    let bin = env!("CARGO_BIN_EXE_graphitesql");
    for file in [true, false] {
        let (a, b) = (tmpdb(&format!("{tag}-o")), tmpdb(&format!("{tag}-g")));
        let (da, db) = if file {
            (a.to_str().unwrap(), b.to_str().unwrap())
        } else {
            (":memory:", ":memory:")
        };
        let want = shell("sqlite3", da, script);
        let got = shell(bin, db, script);
        cleanup(&a);
        cleanup(&b);
        assert_eq!(
            got,
            want,
            "{tag} ({}): graphitesql vs sqlite3",
            if file { "file" } else { ":memory:" }
        );
    }
}

#[test]
fn flag_pragmas() {
    if !sqlite3_available() {
        return;
    }
    let corpus = [
        "PRAGMA foreign_keys",
        "PRAGMA foreign_keys=ON",
        "PRAGMA recursive_triggers=off",
        "PRAGMA count_changes=1",
        "PRAGMA writable_schema=1",
        "PRAGMA cell_size_check",
        "PRAGMA main.foreign_keys=1",
    ];
    explain_parity("flags", "CREATE TABLE t(a)", &corpus);
    script_parity(
        "flags",
        "PRAGMA foreign_keys; PRAGMA foreign_keys=ON; PRAGMA foreign_keys;
         PRAGMA count_changes=1; PRAGMA count_changes; PRAGMA count_changes=0;
         PRAGMA full_column_names=yes; PRAGMA full_column_names;
         PRAGMA full_column_names=no; PRAGMA short_column_names;
         PRAGMA trusted_schema; PRAGMA writable_schema=1; PRAGMA writable_schema;
         PRAGMA recursive_triggers=on; PRAGMA recursive_triggers;
         PRAGMA cell_size_check=1; PRAGMA cell_size_check;
         PRAGMA automatic_index=0; PRAGMA automatic_index;
         PRAGMA defer_foreign_keys=1; PRAGMA defer_foreign_keys;
         PRAGMA query_only=1; PRAGMA query_only; PRAGMA query_only=0;
         PRAGMA ignore_check_constraints=1; PRAGMA ignore_check_constraints;
         PRAGMA read_uncommitted=true; PRAGMA read_uncommitted;
         PRAGMA empty_result_callbacks=1; PRAGMA empty_result_callbacks;
         PRAGMA fullfsync=1; PRAGMA fullfsync; PRAGMA checkpoint_fullfsync;
         BEGIN; PRAGMA foreign_keys=OFF; PRAGMA foreign_keys; COMMIT;",
    );
}

#[test]
fn value_pragmas() {
    if !sqlite3_available() {
        return;
    }
    let corpus = [
        "PRAGMA busy_timeout=250",
        "PRAGMA busy_timeout",
        "PRAGMA threads=100",
        "PRAGMA soft_heap_limit=1000000",
        "PRAGMA hard_heap_limit",
        "PRAGMA analysis_limit=40",
        "PRAGMA wal_autocheckpoint=0",
        "PRAGMA cache_size=50",
        "PRAGMA cache_size",
        "PRAGMA cache_spill",
        "PRAGMA cache_spill=0",
        "PRAGMA temp_store=memory",
        "PRAGMA synchronous=off",
        "PRAGMA secure_delete=fast",
        "PRAGMA journal_size_limit=-7",
        "PRAGMA locking_mode",
        "PRAGMA mmap_size",
        "PRAGMA page_size",
        "PRAGMA default_cache_size=-77",
        "PRAGMA temp_store_directory",
        "PRAGMA shrink_memory",
        "PRAGMA case_sensitive_like=1",
        "PRAGMA user_version=abc",
        "PRAGMA application_id=0x10",
    ];
    explain_parity("values", "CREATE TABLE t(a)", &corpus);
    script_parity(
        "values",
        "PRAGMA busy_timeout=250; PRAGMA busy_timeout; PRAGMA busy_timeout=-5;
         PRAGMA threads=100; PRAGMA threads; PRAGMA threads=-1;
         PRAGMA soft_heap_limit=1000000; PRAGMA soft_heap_limit;
         PRAGMA hard_heap_limit=500000; PRAGMA soft_heap_limit; PRAGMA hard_heap_limit;
         PRAGMA analysis_limit=-1; PRAGMA analysis_limit=40;
         PRAGMA wal_autocheckpoint=0; PRAGMA wal_autocheckpoint;
         PRAGMA wal_autocheckpoint=500;
         PRAGMA cache_spill; PRAGMA cache_size=50; PRAGMA cache_size;
         PRAGMA cache_spill; PRAGMA cache_spill=0; PRAGMA cache_spill;
         PRAGMA cache_spill=7; PRAGMA cache_spill;
         PRAGMA temp_store=memory; PRAGMA temp_store; PRAGMA temp_store=1;
         PRAGMA synchronous=off; PRAGMA synchronous; PRAGMA synchronous=extra;
         PRAGMA synchronous;
         PRAGMA secure_delete; PRAGMA secure_delete=fast; PRAGMA secure_delete;
         PRAGMA journal_size_limit=-7; PRAGMA journal_size_limit=4096;
         PRAGMA journal_size_limit;
         PRAGMA locking_mode; PRAGMA locking_mode=bogus;
         PRAGMA mmap_size=1000000; PRAGMA mmap_size; PRAGMA mmap_size=-1;
         PRAGMA mmap_size; PRAGMA page_size;
         PRAGMA default_cache_size; PRAGMA default_cache_size=-77;
         PRAGMA default_cache_size; PRAGMA cache_size;
         PRAGMA temp_store_directory; PRAGMA temp_store_directory='';
         PRAGMA shrink_memory; PRAGMA case_sensitive_like=1;
         SELECT 'a' LIKE 'A'; PRAGMA case_sensitive_like=0; SELECT 'a' LIKE 'A';
         PRAGMA user_version=abc; PRAGMA user_version; PRAGMA user_version=12x;
         PRAGMA user_version; PRAGMA application_id=0x10; PRAGMA application_id;
         PRAGMA freelist_count=9; PRAGMA encoding; PRAGMA encoding='UTF-8';
         BEGIN; PRAGMA synchronous=1; COMMIT; PRAGMA bogus_pragma=1;",
    );
}

#[test]
fn journal_and_checkpoint() {
    if !sqlite3_available() {
        return;
    }
    let corpus = [
        "PRAGMA journal_mode",
        "PRAGMA journal_mode=wal",
        "PRAGMA journal_mode=persist",
        "PRAGMA main.journal_mode=delete",
        "PRAGMA journal_mode=bogus",
        "PRAGMA wal_checkpoint",
        "PRAGMA wal_checkpoint(TRUNCATE)",
        "PRAGMA main.wal_checkpoint(full)",
        "PRAGMA incremental_vacuum",
        "PRAGMA incremental_vacuum(5)",
        "PRAGMA auto_vacuum",
        "PRAGMA auto_vacuum=full",
        "PRAGMA auto_vacuum=incremental",
        "PRAGMA auto_vacuum=none",
    ];
    explain_parity("journal", "CREATE TABLE t(a)", &corpus);
    script_parity(
        "journal",
        "PRAGMA journal_mode; PRAGMA journal_mode=persist; PRAGMA journal_mode;
         PRAGMA journal_mode=truncate; PRAGMA journal_mode=delete;
         PRAGMA wal_checkpoint; PRAGMA wal_checkpoint(TRUNCATE);
         PRAGMA journal_mode=wal; PRAGMA journal_mode;
         CREATE TABLE t(a); INSERT INTO t VALUES(1);
         PRAGMA wal_checkpoint(TRUNCATE); SELECT * FROM t;
         BEGIN; PRAGMA journal_mode=wal; COMMIT;",
    );
}

#[test]
fn auto_vacuum_and_incremental_vacuum() {
    if !sqlite3_available() {
        return;
    }
    script_parity(
        "autovac",
        "PRAGMA auto_vacuum=incremental; PRAGMA auto_vacuum;
         CREATE TABLE t(x);
         WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<400)
           INSERT INTO t SELECT randomblob(300) FROM c;
         DELETE FROM t;
         PRAGMA freelist_count; PRAGMA incremental_vacuum(2); PRAGMA freelist_count;
         PRAGMA incremental_vacuum; PRAGMA freelist_count;
         PRAGMA auto_vacuum=full; PRAGMA auto_vacuum;
         PRAGMA auto_vacuum=none; PRAGMA auto_vacuum; PRAGMA integrity_check;",
    );
}

#[test]
fn optimize() {
    if !sqlite3_available() {
        return;
    }
    explain_parity(
        "optimize",
        "CREATE TABLE t(a,b); CREATE INDEX ta ON t(a); CREATE TABLE u(x);
         CREATE TABLE v(p, q); CREATE INDEX vp ON v(p); INSERT INTO v VALUES(1,2);
         ANALYZE v;",
        &[
            "PRAGMA optimize",
            "PRAGMA optimize(0x10002)",
            "PRAGMA optimize(-1)",
            "PRAGMA optimize(1)",
            "PRAGMA main.optimize",
        ],
    );
    script_parity(
        "optimize",
        "CREATE TABLE t(a,b); CREATE INDEX ta ON t(a);
         INSERT INTO t VALUES(1,2),(3,4),(5,6);
         CREATE TABLE e(a); CREATE INDEX ea ON e(a);
         PRAGMA optimize(-1); PRAGMA optimize;
         SELECT * FROM sqlite_stat1 ORDER BY tbl, idx;
         PRAGMA optimize(0x10003);",
    );
}

#[test]
fn function_and_module_lists() {
    if !sqlite3_available() {
        return;
    }
    explain_parity(
        "lists",
        "CREATE TABLE t(a)",
        // (`module_list` lists graphitesql's subset of the oracle's
        // modules: `pragma_introspection_lists` checks its order.)
        &["PRAGMA pragma_list"],
    );
    let conn = Connection::open_memory().unwrap();
    for sql in ["PRAGMA function_list", "PRAGMA module_list"] {
        conn.vm_compile_error(sql).unwrap();
    }
}

/// `sqlite3FkDropTable`: DDL with foreign keys enforced runs on the VM.
#[test]
fn ddl_with_foreign_keys() {
    if !sqlite3_available() {
        return;
    }
    let bin = env!("CARGO_BIN_EXE_graphitesql");
    let db = tmpdb("fkddl");
    let path = db.to_str().unwrap();
    let schema = "CREATE TABLE p(id INTEGER PRIMARY KEY, v);
         CREATE TABLE c(x REFERENCES p(id));
         CREATE TABLE d(y REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TABLE lone(z);
         INSERT INTO p VALUES(1,'a'),(2,'b'); INSERT INTO c VALUES(1);";
    let st = Command::new("sqlite3")
        .arg(&db)
        .arg(schema)
        .status()
        .unwrap();
    assert!(st.success());
    let mut conn = Connection::open(path).unwrap();
    conn.execute("PRAGMA foreign_keys=ON").unwrap();
    let mut failures = Vec::new();
    for sql in [
        "DROP TABLE p",
        "DROP TABLE c",
        "DROP TABLE d",
        "DROP TABLE lone",
        "CREATE INDEX ci ON c(x)",
        "ALTER TABLE lone RENAME TO lone2",
    ] {
        if let Err(e) = conn.vm_compile_error(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it: {e}"));
            continue;
        }
        let out = Command::new("sqlite3")
            .arg("-cmd")
            .arg(".explain off")
            .arg("-list")
            .arg(&db)
            .arg(format!("PRAGMA foreign_keys=ON; EXPLAIN {sql}"))
            .output()
            .unwrap();
        let want = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
        let got = graphite_explain(&conn, sql);
        if want != got {
            failures.push(format!(
                "--- {sql}\n=== sqlite3:\n{want}\n=== graphite:\n{got}\n"
            ));
        }
    }
    drop(conn);
    cleanup(&db);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let _ = bin;
    script_parity(
        "fkddl",
        "PRAGMA foreign_keys=ON;
         CREATE TABLE p(id INTEGER PRIMARY KEY, v);
         CREATE TABLE c(x REFERENCES p(id) ON DELETE CASCADE);
         CREATE TABLE k(x REFERENCES p(id));
         CREATE TABLE d(y REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO p VALUES(1,'a'),(2,'b'); INSERT INTO c VALUES(1),(2);
         INSERT INTO k VALUES(2);
         DROP TABLE p;
         SELECT count(*) FROM p; SELECT count(*) FROM c;
         DELETE FROM k; DROP TABLE p; SELECT count(*) FROM c;
         SELECT name FROM sqlite_schema ORDER BY name;
         BEGIN; INSERT INTO d VALUES(5); DROP TABLE d; COMMIT;
         CREATE TABLE q(id INTEGER PRIMARY KEY); CREATE TABLE r(z REFERENCES q);
         INSERT INTO q VALUES(1); INSERT INTO r VALUES(1);
         PRAGMA defer_foreign_keys=ON; BEGIN; DROP TABLE q; ROLLBACK;
         SELECT count(*) FROM q; PRAGMA integrity_check;",
    );
}

/// `ANALYZE` / `REINDEX` of any database, `integrity_check` arguments,
/// `table_list` with attached databases, and the TEMP-trigger hash order.
#[test]
fn multi_database_statements() {
    if !sqlite3_available() {
        return;
    }
    script_parity(
        "multidb",
        "CREATE TABLE t(a, b); CREATE INDEX ta ON t(a);
         INSERT INTO t VALUES(1,2),(1,3),(2,4);
         ATTACH ':memory:' AS aux;
         CREATE TABLE aux.u(x COLLATE NOCASE); CREATE INDEX aux.ux ON u(x);
         INSERT INTO aux.u VALUES('a'),('A'),('b');
         ANALYZE aux.u; SELECT * FROM aux.sqlite_stat1;
         ANALYZE main.ta; SELECT * FROM main.sqlite_stat1;
         ANALYZE aux; ANALYZE; ANALYZE nope; ANALYZE aux.nope; ANALYZE bogus.t;
         SELECT tbl, idx, stat FROM sqlite_stat1 ORDER BY 1, 2;
         REINDEX aux.u; REINDEX nocase; REINDEX ux; REINDEX; REINDEX nope;
         REINDEX aux.ta; REINDEX bogus.t;
         PRAGMA table_list; PRAGMA aux.table_list; PRAGMA table_list('u');
         PRAGMA integrity_check(5); PRAGMA integrity_check(-3);
         PRAGMA integrity_check(t); PRAGMA aux.integrity_check(u);
         PRAGMA integrity_check(nope); PRAGMA main.quick_check(nope);
         PRAGMA quick_check(sqlite_schema); PRAGMA aux.integrity_check;
         PRAGMA aux.journal_mode; PRAGMA aux.page_size; PRAGMA aux.auto_vacuum;
         CREATE TEMP TABLE log(x);
         CREATE TEMP TRIGGER t1 AFTER INSERT ON main.t BEGIN INSERT INTO log VALUES(1); END;
         CREATE TEMP TRIGGER t2 AFTER INSERT ON main.t BEGIN INSERT INTO log VALUES(2); END;
         CREATE TEMP TRIGGER t3 AFTER INSERT ON main.t BEGIN INSERT INTO log VALUES(3); END;
         CREATE TEMP TRIGGER t4 AFTER INSERT ON main.t BEGIN INSERT INTO log VALUES(4); END;
         CREATE TEMP TRIGGER t5 AFTER INSERT ON main.t BEGIN INSERT INTO log VALUES(5); END;
         CREATE TEMP TRIGGER t6 AFTER INSERT ON main.t BEGIN INSERT INTO log VALUES(6); END;
         INSERT INTO t VALUES(9,9); SELECT group_concat(x) FROM log;",
    );
    // The six TEMP triggers fire in the order of their hash.
    let conn = Connection::open_memory().unwrap();
    let mut c = conn;
    c.execute("CREATE TABLE t(a)").unwrap();
    for i in 1..=6 {
        c.execute(&format!(
            "CREATE TEMP TRIGGER t{i} AFTER INSERT ON main.t BEGIN SELECT {i}; END"
        ))
        .unwrap();
    }
    c.vm_compile_error("INSERT INTO t VALUES(1)").unwrap();
}

/// `PRAGMA page_size` / `encoding` on a database without content, and
/// `integrity_check` over an FTS5 table.
#[test]
fn fresh_database_and_fts5_integrity() {
    if !sqlite3_available() {
        return;
    }
    script_parity(
        "fresh",
        "PRAGMA page_size=1024; PRAGMA encoding='UTF-16le'; PRAGMA encoding='bogus';
         CREATE TABLE t(a); INSERT INTO t VALUES('x');
         PRAGMA page_size; PRAGMA encoding; PRAGMA page_size=8192; PRAGMA page_size;
         PRAGMA encoding='UTF-8'; PRAGMA encoding; SELECT * FROM t;",
    );
    script_parity(
        "fts5ic",
        "CREATE VIRTUAL TABLE f USING fts5(a); INSERT INTO f VALUES('hello world');
         PRAGMA integrity_check; PRAGMA quick_check; PRAGMA integrity_check(f);",
    );
    explain_parity(
        "fts5ic",
        "CREATE VIRTUAL TABLE f USING fts5(a); INSERT INTO f VALUES('x');",
        &["PRAGMA integrity_check", "PRAGMA quick_check"],
    );
}
