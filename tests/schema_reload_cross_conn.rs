//! Regression: a connection must re-read its schema after ANOTHER connection
//! (in this process or another one) changed it.
//!
//! SQLite remembers the schema cookie (header offset 40) its catalog was
//! loaded at and compares it at every transaction start (`OP_Transaction`
//! p5 → `SQLITE_SCHEMA` → re-prepare). graphitesql's legacy engine used to keep
//! its catalog until it ran DDL itself, so after a foreign `DROP TABLE` +
//! `CREATE TABLE` reusing root pages its writes went to stale root pages and
//! failed with "index b-tree contains a table page" (or, in other shapes,
//! wrote into the wrong tree).
//!
//! Each scenario interleaves statements over two connections and checks the
//! file against stock sqlite3: an interleaving of autocommit statements is
//! equivalent to running them in order on one connection, so the same script
//! replayed by `sqlite3` must produce the same contents, and the file our
//! connections wrote must pass sqlite3's `PRAGMA integrity_check`.
#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

fn sqlite_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_graphitesql")
}

fn temp_path(name: &str) -> String {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphitesql-schema-reload-{}-{name}.db",
        std::process::id()
    ));
    p.to_string_lossy().into_owned()
}

fn cleanup(db: &str) {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{db}{suffix}"));
    }
}

/// Run `sql` through a `program` process (sqlite3 or the graphitesql CLI)
/// against `db`; panics on failure.
fn run_cli(program: &str, db: &str, sql: &str) -> String {
    let out = Command::new(program).arg(db).arg(sql).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success() && stderr.is_empty(),
        "{program} {db} {sql:?} failed: {stdout}{stderr}"
    );
    stdout
}

fn render(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => format!("{r}"),
        Value::Text(t) => t.as_str().to_string(),
        Value::Blob(b) => format!("{b:?}"),
    }
}

/// Rows of `sql` in sqlite3's default list format.
fn rows(c: &Connection, sql: &str) -> String {
    let r = c.query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    r.rows
        .iter()
        .map(|row| row.iter().map(render).collect::<Vec<_>>().join("|") + "\n")
        .collect()
}

/// Which connection runs a step.
#[derive(Clone, Copy)]
enum Who {
    A,
    B,
}

/// Run `steps` interleaved over two in-process connections to one file, then
/// replay the same statements in order through sqlite3 and compare the
/// queried `checks` plus the schema, and run sqlite3's integrity_check on our
/// file. `vm` forces the VM router on for both connections.
fn scenario(name: &str, setup: &str, steps: &[(Who, &str)], checks: &[&str], vm: bool) {
    let ours = temp_path(&format!("{name}-ours"));
    let theirs = temp_path(&format!("{name}-theirs"));
    cleanup(&ours);
    cleanup(&theirs);
    {
        let mut a = Connection::create(&ours).unwrap();
        a.set_use_vm(vm);
        a.execute_batch(setup).unwrap();
        let mut b = Connection::open(&ours).unwrap();
        b.set_use_vm(vm);
        // B loads (and caches) the schema as it stands before A's DDL.
        for chk in checks {
            let _ = b.query(chk);
        }
        for (who, sql) in steps {
            let c = match who {
                Who::A => &mut a,
                Who::B => &mut b,
            };
            let res = if sql.trim_start().to_ascii_uppercase().starts_with("SELECT") {
                c.query(sql).map(|_| ())
            } else {
                c.execute_batch(sql)
            };
            res.unwrap_or_else(|e| panic!("{name}: {sql}: {e:?}"));
        }
        // Both connections see the final state; compare against each other.
        for chk in checks {
            assert_eq!(rows(&a, chk), rows(&b, chk), "{name}: A vs B on {chk}");
        }
        assert_eq!(rows(&b, "PRAGMA integrity_check"), "ok\n", "{name}");
    }
    if sqlite_available() {
        let mut script = String::from(setup);
        script.push('\n');
        for (_, sql) in steps {
            script.push_str(sql);
            script.push_str(";\n");
        }
        run_cli("sqlite3", &theirs, &script);
        let c = Connection::open(&ours).unwrap();
        for chk in checks
            .iter()
            .chain(&["SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name"])
        {
            let want = run_cli("sqlite3", &theirs, chk);
            assert_eq!(rows(&c, chk), want, "{name}: vs sqlite3 on {chk}");
        }
        assert_eq!(
            run_cli("sqlite3", &ours, "PRAGMA integrity_check"),
            "ok\n",
            "{name}: sqlite3 integrity_check"
        );
    }
    cleanup(&ours);
    cleanup(&theirs);
}

const SETUP: &str = "CREATE TABLE t(a, b);
CREATE INDEX ti ON t(a);
CREATE TABLE keep(k INTEGER PRIMARY KEY, v);
INSERT INTO t VALUES(1, 2), (3, 4);
INSERT INTO keep VALUES(1, 'one');";

const CHECKS: &[&str] = &[
    "SELECT * FROM t ORDER BY 1",
    "SELECT * FROM keep ORDER BY 1",
];

/// DROP + CREATE on A reuses the freed root pages with a different shape
/// (an index where B's catalog has a table and vice versa); B's writes must
/// land in the new trees.
fn drop_recreate(vm: bool) {
    scenario(
        if vm {
            "drop-recreate-vm"
        } else {
            "drop-recreate"
        },
        SETUP,
        &[
            (Who::A, "DROP TABLE t"),
            (Who::A, "CREATE TABLE u(x)"),
            (Who::A, "CREATE TABLE t(a, b, c)"),
            (Who::A, "CREATE INDEX tc ON t(c)"),
            (Who::B, "INSERT INTO t VALUES(5, 6, 7)"),
            (Who::B, "INSERT INTO keep VALUES(2, 'two')"),
            (Who::B, "UPDATE t SET c = c + 1"),
            (Who::A, "INSERT INTO t VALUES(8, 9, 10)"),
            (Who::B, "DELETE FROM t WHERE a = 8"),
            (Who::B, "SELECT * FROM t"),
        ],
        CHECKS,
        vm,
    );
}

#[test]
fn drop_and_recreate_reusing_root_pages() {
    drop_recreate(false);
}

#[test]
fn drop_and_recreate_reusing_root_pages_vm() {
    drop_recreate(true);
}

/// A read-only use of the stale catalog: B's SELECT must see A's new column
/// and a dropped table must be reported missing.
#[test]
fn reader_sees_alter_and_drop() {
    let db = temp_path("reader");
    cleanup(&db);
    {
        let mut a = Connection::create(&db).unwrap();
        a.execute_batch(SETUP).unwrap();
        let b = Connection::open(&db).unwrap();
        assert_eq!(rows(&b, "SELECT * FROM t ORDER BY 1"), "1|2\n3|4\n");
        a.execute("ALTER TABLE t ADD COLUMN c DEFAULT 'x'").unwrap();
        assert_eq!(rows(&b, "SELECT * FROM t ORDER BY 1"), "1|2|x\n3|4|x\n");
        a.execute("DROP TABLE keep").unwrap();
        let err = b.query("SELECT * FROM keep").unwrap_err();
        assert!(format!("{err}").contains("no such table: keep"), "{err}");
    }
    cleanup(&db);
}

/// The schema change lands between B's BEGIN and its first statement, and
/// between two of B's explicit transactions.
#[test]
fn explicit_transaction_after_foreign_ddl() {
    scenario(
        "explicit-tx",
        SETUP,
        &[
            (Who::A, "DROP TABLE t"),
            (Who::A, "CREATE TABLE t(a, b, c)"),
            (Who::B, "BEGIN"),
            (Who::B, "INSERT INTO t VALUES(5, 6, 7)"),
            (Who::B, "COMMIT"),
            (Who::A, "DROP INDEX IF EXISTS ti"),
            (Who::A, "CREATE INDEX tb ON t(b)"),
            (Who::B, "BEGIN"),
            (Who::A, "CREATE TABLE late(z)"),
            (Who::B, "INSERT INTO late VALUES(1)"),
            (Who::B, "INSERT INTO t SELECT z, z, z FROM late"),
            (Who::B, "COMMIT"),
        ],
        &["SELECT * FROM t ORDER BY 1", "SELECT * FROM late"],
        false,
    );
}

/// Another *process* runs the DDL (both stock sqlite3 and the graphitesql
/// CLI); this process's connection must notice through the file.
#[test]
fn foreign_process_ddl() {
    let mut programs = vec![bin()];
    if sqlite_available() {
        programs.push("sqlite3");
    }
    for (i, prog) in programs.into_iter().enumerate() {
        let db = temp_path(&format!("process-{i}"));
        cleanup(&db);
        {
            let mut b = Connection::create(&db).unwrap();
            b.execute_batch(SETUP).unwrap();
            assert_eq!(rows(&b, "SELECT * FROM t ORDER BY 1"), "1|2\n3|4\n");
            run_cli(
                prog,
                &db,
                "DROP TABLE t; CREATE TABLE u(x); CREATE TABLE t(a, b, c); CREATE INDEX tc ON t(c);",
            );
            b.execute("INSERT INTO t VALUES(5, 6, 7)").unwrap();
            b.execute("UPDATE t SET c = c * 2").unwrap();
            assert_eq!(rows(&b, "SELECT * FROM t ORDER BY 1"), "5|6|14\n");
            run_cli(prog, &db, "ALTER TABLE t ADD COLUMN d DEFAULT 9;");
            assert_eq!(rows(&b, "SELECT * FROM t ORDER BY 1"), "5|6|14|9\n");
            b.execute("INSERT INTO t VALUES(1, 1, 1, 1)").unwrap();
            assert_eq!(rows(&b, "PRAGMA integrity_check"), "ok\n");
        }
        if sqlite_available() {
            assert_eq!(run_cli("sqlite3", &db, "PRAGMA integrity_check"), "ok\n");
            assert_eq!(
                run_cli("sqlite3", &db, "SELECT * FROM t ORDER BY 1"),
                "1|1|1|1\n5|6|14|9\n"
            );
        }
        cleanup(&db);
    }
}

/// The same DROP + CREATE shape in WAL mode, where page 1 is read through the
/// WAL snapshot rather than the main file.
#[test]
fn drop_and_recreate_wal() {
    let setup = format!("PRAGMA journal_mode=WAL;\n{SETUP}");
    scenario(
        "drop-recreate-wal",
        &setup,
        &[
            (Who::A, "DROP TABLE t"),
            (Who::A, "CREATE TABLE u(x)"),
            (Who::A, "CREATE TABLE t(a, b, c)"),
            (Who::A, "CREATE INDEX tc ON t(c)"),
            (Who::B, "INSERT INTO t VALUES(5, 6, 7)"),
            (Who::B, "UPDATE t SET c = c + 1"),
            (Who::A, "INSERT INTO t VALUES(8, 9, 10)"),
            (Who::B, "DELETE FROM t WHERE a = 8"),
        ],
        CHECKS,
        false,
    );
}

/// The VM's prepared programs (cached per catalog, with a text-keyed fast
/// path for a re-run `SELECT`) must be dropped when another connection
/// changes the schema: B re-runs the very same SELECT and INSERT texts
/// before and after A's DROP + CREATE and ALTER, with the VM on and off.
#[test]
fn cached_programs_follow_foreign_ddl() {
    use graphitesql::exec::eval::Params;
    for vm in [true, false] {
        let db = temp_path(&format!("cached-{vm}"));
        cleanup(&db);
        {
            let mut a = Connection::create(&db).unwrap();
            a.execute_batch(SETUP).unwrap();
            let mut b = Connection::open(&db).unwrap();
            b.set_use_vm(vm);
            let sel = "SELECT * FROM t ORDER BY 1";
            let ins = "INSERT INTO t(a, b) VALUES(?1, ?2)";
            let p = |x: i64, y: i64| Params {
                positional: vec![Value::Integer(x), Value::Integer(y)],
                named: Vec::new(),
            };
            // Warm the program cache and the text fast path.
            for _ in 0..3 {
                assert_eq!(rows(&b, sel), "1|2\n3|4\n");
            }
            b.execute_params(ins, &p(5, 6)).unwrap();
            assert_eq!(rows(&b, sel), "1|2\n3|4\n5|6\n");
            if vm {
                assert!(b.vm_compiles(sel) && b.vm_compiles(ins));
            }
            a.execute_batch(
                "DROP TABLE t; CREATE TABLE u(x); CREATE TABLE t(a, b, c); \
                 CREATE INDEX tc ON t(c);",
            )
            .unwrap();
            assert_eq!(rows(&b, sel), "");
            b.execute_params(ins, &p(7, 8)).unwrap();
            assert_eq!(rows(&b, sel), "7|8|\n");
            a.execute("ALTER TABLE t ADD COLUMN d DEFAULT 'x'").unwrap();
            assert_eq!(rows(&b, sel), "7|8||x\n");
            b.execute_params(ins, &p(9, 10)).unwrap();
            assert_eq!(rows(&b, sel), "7|8||x\n9|10||x\n");
            assert_eq!(rows(&a, sel), "7|8||x\n9|10||x\n");
            assert_eq!(rows(&b, "PRAGMA integrity_check"), "ok\n");
        }
        if sqlite_available() {
            assert_eq!(run_cli("sqlite3", &db, "PRAGMA integrity_check"), "ok\n");
        }
        cleanup(&db);
    }
}
