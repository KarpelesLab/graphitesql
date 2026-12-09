//! Parity gates for the last statements the fallback census
//! (`docs/vm-fallbacks.md`, `GRAPHITESQL_VM_TRACE`) showed on the legacy
//! executor: INSERT / UPDATE / DELETE on views through INSTEAD OF triggers,
//! unknown functions and modules (`no such function`, `no such module`,
//! including a schema virtual table whose module is not registered), the
//! schema a failed ALTER TABLE reloads inside a transaction, deep
//! expressions, and the connection's registered virtual-table modules and
//! aggregate functions.
//!
//! The scripts run through the real `sqlite3` (3.55.0) shell and the
//! `graphitesql` shell (VM forced on): the two outputs must be identical, and
//! no statement may fall back to the legacy executor. The registered modules
//! and aggregates have no `sqlite3` counterpart; they are checked through the
//! library (`Connection::vm_compile_error`: every statement compiles on the
//! VM).

#![cfg(feature = "std")]

use graphitesql::vtab::{
    IndexPlan, VTabChange, VTabCursor, VTabModule, VTabRow, VTabSchema, VTabStore,
};
use graphitesql::{AggregateFunction, Connection, Error, Result, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmp(tag: &str, ext: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("graphitesql_vm_parity_census_zero");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{tag}_{}.{ext}", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

/// Run `script` through `cmd` on `db` (stdout then stderr).
fn run(cmd: &str, db: &Path, trace: Option<&Path>, script: &str) -> String {
    use std::io::Write;
    let mut c = Command::new(cmd);
    c.arg(db);
    if let Some(t) = trace {
        c.env("GRAPHITESQL_VM", "1").env("GRAPHITESQL_VM_TRACE", t);
    }
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Both shells agree on `script` (run on a database `setup` prepared with
/// `sqlite3`, when given), and the VM ran every statement of it.
fn check_on(tag: &str, setup: Option<&str>, script: &str) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let a = tmp(&format!("{tag}_a"), "db");
    let b = tmp(&format!("{tag}_b"), "db");
    let t = tmp(tag, "trace");
    if let Some(setup) = setup {
        run("sqlite3", &a, None, setup);
        std::fs::copy(&a, &b).unwrap();
    }
    let want = run("sqlite3", &a, None, script);
    let got = run(env!("CARGO_BIN_EXE_graphitesql"), &b, Some(&t), script);
    let trace = std::fs::read_to_string(&t).unwrap_or_default();
    for p in [&a, &b, &t] {
        let _ = std::fs::remove_file(p);
    }
    if want != got {
        let w: Vec<&str> = want.lines().collect();
        let g: Vec<&str> = got.lines().collect();
        let i = w
            .iter()
            .zip(&g)
            .position(|(x, y)| x != y)
            .unwrap_or(w.len().min(g.len()));
        panic!(
            "{tag}: output differs at line {i}\n sqlite3: {:?}\n graphite: {:?}",
            w.get(i),
            g.get(i)
        );
    }
    let fallbacks: Vec<&str> = trace
        .lines()
        .filter(|l| !l.contains("PRAGMA function_list") && !l.contains("PRAGMA module_list"))
        .collect();
    assert!(
        fallbacks.is_empty(),
        "{tag}: statements fell back to the legacy executor:\n{}",
        fallbacks.join("\n")
    );
}

fn check(tag: &str, script: &str) {
    check_on(tag, None, script);
}

#[test]
fn dml_on_views_through_instead_of_triggers() {
    check(
        "views",
        "
CREATE TABLE t(a, b);
INSERT INTO t VALUES(1, 2), (3, 4);
CREATE VIEW v AS SELECT a, b FROM t;
CREATE TABLE log(x);
CREATE TRIGGER ti INSTEAD OF INSERT ON v BEGIN
  INSERT INTO t VALUES(new.a * 10, new.b); INSERT INTO log VALUES('ins ' || new.a);
END;
CREATE TRIGGER tu INSTEAD OF UPDATE ON v BEGIN
  UPDATE t SET b = new.b WHERE a = old.a; INSERT INTO log VALUES('upd ' || old.a || '->' || new.b);
END;
CREATE TRIGGER td INSTEAD OF DELETE ON v WHEN old.a <> 99 BEGIN
  DELETE FROM t WHERE a = old.a; INSERT INTO log VALUES('del ' || old.a);
END;
INSERT INTO v VALUES(5, 6);
SELECT changes(), total_changes();
INSERT INTO v SELECT 7, 8 UNION ALL SELECT 9, 10;
INSERT INTO v(b) VALUES(77);
UPDATE v SET b = b + 100 WHERE a > 2;
SELECT changes(), total_changes();
DELETE FROM v WHERE a = 1;
UPDATE v SET b = 0 FROM (SELECT 30 AS z) WHERE a = z;
INSERT INTO v VALUES(1, 2) RETURNING *;
UPDATE v SET a = a RETURNING a, b;
DELETE FROM v WHERE a = 50 RETURNING b;
SELECT * FROM t ORDER BY a;
SELECT * FROM log;
INSERT INTO v VALUES(1, 1) ON CONFLICT DO NOTHING;
UPDATE v INDEXED BY foo SET a = 1;
DELETE FROM v AS x WHERE x.a = 10;
CREATE VIEW w AS SELECT 1 AS x;
INSERT INTO w VALUES(1);
UPDATE w SET x = 2;
DELETE FROM w;
CREATE TEMP TRIGGER tt INSTEAD OF INSERT ON w BEGIN INSERT INTO log VALUES('w' || new.x); END;
INSERT INTO w VALUES(42);
DELETE FROM w;
SELECT * FROM log;
EXPLAIN INSERT INTO v VALUES(1, 2);
EXPLAIN UPDATE v SET b = 1 WHERE a = 3;
EXPLAIN DELETE FROM v WHERE a = 10;
EXPLAIN UPDATE v SET b = 0 FROM (SELECT 30 AS z) WHERE a = z;
EXPLAIN QUERY PLAN DELETE FROM v WHERE a = 10;
DROP VIEW v;
SELECT name FROM sqlite_master ORDER BY name;
PRAGMA integrity_check;
",
    );
}

#[test]
fn views_with_the_authorizer() {
    check(
        "view_auth",
        "
CREATE TABLE t(a, b);
INSERT INTO t VALUES(1, 2), (3, 4);
CREATE VIEW v AS SELECT a, b, a + b AS s FROM t WHERE a > 0;
CREATE TABLE u(x);
CREATE TRIGGER vi INSTEAD OF INSERT ON v BEGIN INSERT INTO u VALUES(new.a); END;
CREATE TRIGGER vu INSTEAD OF UPDATE OF b ON v BEGIN INSERT INTO u VALUES(old.s); END;
CREATE TRIGGER vd INSTEAD OF DELETE ON v BEGIN INSERT INTO u VALUES(-old.a); END;
.auth on
INSERT INTO v(a) VALUES(5);
UPDATE v SET b = 9 WHERE a = 1;
UPDATE v SET a = 9;
DELETE FROM v WHERE s > 4;
.auth off
SELECT * FROM u;
",
    );
}

#[test]
fn unknown_functions_and_modules() {
    check(
        "unknown",
        "
CREATE TABLE t3(a);
SELECT nofunc(1);
SELECT 'x', bogusfn(1);
SELECT * FROM t3 WHERE a = nofunc(1);
SELECT foo(a), foo(a) FROM t3;
CREATE TABLE t(a, CHECK(unknownfn(a)));
CREATE TABLE t2(a, b GENERATED ALWAYS AS (unknownfn(a)));
CREATE INDEX i ON t3(unknownfn(a));
CREATE INDEX i2 ON t3(a) WHERE unknownfn(a);
EXPLAIN SELECT nofunc(1);
CREATE VIRTUAL TABLE v USING nomod;
CREATE VIRTUAL TABLE v2 USING nosuchmodule(1);
CREATE VIRTUAL TABLE vt USING json_each;
SELECT name FROM sqlite_master;
",
    );
}

#[test]
fn schema_virtual_table_without_its_module() {
    // A database written by a connection that had the module.
    check_on(
        "nomodule",
        Some(
            "CREATE TABLE t(a);
PRAGMA writable_schema = ON;
INSERT INTO sqlite_master VALUES('table', 'vx', 'vx', 0, 'CREATE VIRTUAL TABLE vx USING nosuch(a, b)');
",
        ),
        "
SELECT * FROM vx;
SELECT a FROM t, vx;
PRAGMA table_info(vx);
INSERT INTO vx VALUES(1, 2);
DROP VIEW vx;
DROP TABLE vx;
SELECT count(*) FROM sqlite_master;
",
    );
}

#[test]
fn failed_alter_in_a_transaction_keeps_its_schema() {
    // The schema the ALTER's OP_ParseSchema loaded stands after the
    // statement rollback (a prepare-time check sees column b) until a
    // statement's schema-cookie check resets it (`SELECT a`: prepared
    // against it, then reprepared). (The shell sizes a SELECT's output
    // from the first prepare, so `SELECT *` would print the stale column
    // count.)
    check(
        "stale",
        "
CREATE TABLE t(a);
INSERT INTO t VALUES(NULL);
BEGIN;
ALTER TABLE t ADD COLUMN b CHECK(b > 0) DEFAULT 0;
ALTER TABLE t ADD COLUMN b;
SELECT a FROM t;
PRAGMA table_info(t);
ALTER TABLE t ADD COLUMN b;
PRAGMA table_info(t);
COMMIT;
PRAGMA table_info(t);
BEGIN;
ALTER TABLE t ADD COLUMN c CHECK(c > 0) DEFAULT 0;
ROLLBACK;
ALTER TABLE t ADD COLUMN c;
PRAGMA table_info(t);
",
    );
}

/// The VM compiles `sql` (on a 2 MiB thread): it may fail with SQLite's
/// error or the native-stack one, but never hand the statement to the
/// legacy executor.
fn vm_takes(setup: &str, sql: String) {
    let setup = setup.to_string();
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let mut c = Connection::open_memory().unwrap();
            c.execute_batch(&setup).unwrap();
            if let Err(Error::Unsupported(m)) = c.vm_compile_error(&sql) {
                panic!("declined ({m}): {}", &sql[..sql.len().min(80)]);
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn deep_expressions_stay_on_the_vm() {
    let setup = "CREATE TABLE t(a, b); INSERT INTO t VALUES(1, 2);";
    let plus = vec!["1"; 1000].join("+");
    vm_takes(setup, format!("SELECT {plus}"));
    vm_takes(
        setup,
        format!("SELECT {}", vec!["a"; 1000].join("+")) + " FROM t",
    );
    vm_takes(
        setup,
        format!("SELECT a FROM t WHERE {}", vec!["a"; 1000].join("+")),
    );
    vm_takes(setup, format!("SELECT {}1", "- ".repeat(999)));
    vm_takes(setup, format!("SELECT {}1", "NOT ".repeat(999)));
    vm_takes(setup, format!("SELECT {}", vec!["1"; 1000].join(" AND ")));
    vm_takes(setup, format!("SELECT {}1", "1 BETWEEN 0 AND ".repeat(999)));
    vm_takes(
        setup,
        format!("SELECT 'a'{}", " COLLATE nocase".repeat(999)),
    );
    vm_takes(
        setup,
        format!("SELECT {}1{}", "1+(".repeat(831), ")".repeat(831)),
    );
    vm_takes(setup, vec!["SELECT 1"; 500].join(" UNION ALL "));
    vm_takes(setup, format!("INSERT INTO t VALUES({plus}, 1)"));
    vm_takes(setup, format!("UPDATE t SET a = {plus}"));
}

// --- the connection's registered virtual-table modules and aggregates ---

/// The rows of a [`MemModule`] table.
type MemRows = std::rc::Rc<std::cell::RefCell<Vec<(i64, Vec<Value>)>>>;

#[derive(Clone, Default)]
struct MemModule {
    rows: MemRows,
}

struct MemCursor {
    rows: Vec<(i64, Vec<Value>)>,
    pos: usize,
}

struct MemRow(i64, Vec<Value>);

impl VTabRow for MemRow {
    fn column(&self, i: usize) -> Value {
        self.1.get(i).cloned().unwrap_or(Value::Null)
    }
    fn rowid(&self) -> i64 {
        self.0
    }
}

impl VTabCursor for MemCursor {
    type Row = MemRow;
    fn next(&mut self) -> Result<Option<MemRow>> {
        let r = self.rows.get(self.pos).cloned();
        self.pos += 1;
        Ok(r.map(|(id, v)| MemRow(id, v)))
    }
}

impl VTabModule for MemModule {
    type Cursor = MemCursor;
    fn connect(&self, _args: &[&str]) -> Result<VTabSchema> {
        Ok(VTabSchema::typed([("k", "TEXT"), ("v", "INTEGER")]))
    }
    fn open(&self, _args: &[&str], _plan: &IndexPlan) -> Result<MemCursor> {
        Ok(MemCursor {
            rows: self.rows.borrow().clone(),
            pos: 0,
        })
    }
    fn update(
        &self,
        _args: &[&str],
        change: VTabChange,
        _store: &mut dyn VTabStore,
    ) -> Result<i64> {
        let mut rows = self.rows.borrow_mut();
        match change {
            VTabChange::Insert { rowid, values } => {
                let id = rowid.unwrap_or_else(|| rows.iter().map(|r| r.0).max().unwrap_or(0) + 1);
                rows.push((id, values.to_vec()));
                Ok(id)
            }
            VTabChange::Delete { rowid } => {
                rows.retain(|r| r.0 != rowid);
                Ok(rowid)
            }
            VTabChange::Update {
                rowid,
                new_rowid,
                values,
            } => {
                for r in rows.iter_mut() {
                    if r.0 == rowid {
                        *r = (new_rowid, values.to_vec());
                    }
                }
                Ok(new_rowid)
            }
        }
    }
}

struct Product(i64);

impl AggregateFunction for Product {
    fn step(&mut self, args: &[Value]) -> Result<()> {
        if let Some(Value::Integer(i)) = args.first() {
            self.0 *= i;
        }
        Ok(())
    }
    fn finalize(&mut self) -> Result<Value> {
        Ok(Value::Integer(self.0))
    }
}

/// Run `sql` after checking that the VM compiles it.
fn on_vm(c: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    if let Err(Error::Unsupported(m)) = c.vm_compile_error(sql) {
        panic!("declined ({m}): {sql}");
    }
    if sql.trim_start().to_ascii_uppercase().starts_with("SELECT") {
        c.query(sql).unwrap().rows
    } else {
        c.execute(sql).unwrap();
        Vec::new()
    }
}

#[test]
fn registered_modules_and_aggregates_run_on_the_vm() {
    let mut c = Connection::open_memory().unwrap();
    c.register_module("mem", MemModule::default()).unwrap();
    c.register_aggregate_function("product", || Box::new(Product(1)));
    on_vm(&mut c, "CREATE VIRTUAL TABLE m USING mem()");
    on_vm(&mut c, "INSERT INTO m VALUES('a', 2), ('b', 3)");
    on_vm(&mut c, "INSERT INTO m(rowid, k, v) VALUES(10, 'c', 7)");
    on_vm(&mut c, "UPDATE m SET v = v + 1 WHERE k = 'a'");
    on_vm(&mut c, "DELETE FROM m WHERE k = 'b'");
    assert_eq!(
        on_vm(&mut c, "SELECT rowid, k, v FROM m ORDER BY k"),
        [
            vec![
                Value::Integer(1),
                Value::Text("a".into()),
                Value::Integer(3)
            ],
            vec![
                Value::Integer(10),
                Value::Text("c".into()),
                Value::Integer(7)
            ],
        ]
    );
    assert_eq!(
        on_vm(&mut c, "SELECT product(v) FROM m"),
        [vec![Value::Integer(21)]]
    );
    assert_eq!(
        on_vm(&mut c, "SELECT product(v) OVER (ORDER BY k) FROM m"),
        [vec![Value::Integer(3)], vec![Value::Integer(21)]]
    );
    assert_eq!(
        on_vm(&mut c, "SELECT name, type FROM pragma_table_info('m')"),
        [
            vec![Value::Text("k".into()), Value::Text("TEXT".into())],
            vec![Value::Text("v".into()), Value::Text("INTEGER".into())],
        ]
    );
    // The built-in `series` module, with its constraint push-down.
    on_vm(&mut c, "CREATE VIRTUAL TABLE s USING series(1, 10)");
    assert_eq!(
        on_vm(
            &mut c,
            "SELECT sum(value) FROM s WHERE value BETWEEN 3 AND 5"
        ),
        [vec![Value::Integer(12)]]
    );
    on_vm(&mut c, "DROP TABLE s");
    on_vm(&mut c, "DROP TABLE m");
    // A schema virtual table whose module this connection lacks.
    let e = c
        .query("SELECT * FROM sqlite_master WHERE name = 'm'")
        .unwrap();
    assert!(e.rows.is_empty());
}
