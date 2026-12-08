//! Parity gate for the VM run-time (`src/vm/vdbe` cursors and storage, the
//! prepared-program cache of `src/exec/vm_route.rs`): positioned b-tree
//! inserts and deletes (`sqlite3BtreeInsert` with the cursor's seek result,
//! `sqlite3BtreeDelete` with `BTREE_SAVEPOSITION`), in-place cell overwrites,
//! deletes during a scan, and re-running cached programs across schema
//! changes — each checked against the real `sqlite3` (3.55.0): same rows,
//! same table contents, and a database that passes `PRAGMA integrity_check`.
//!
//! * `explain_matches_sqlite` — the write programs this file exercises list
//!   byte-identical `EXPLAIN` rows.
//! * `random_dml_matches_sqlite` — a deterministic random workload of
//!   ascending and random-key inserts, growing/shrinking updates (with
//!   overflow pages), point and range deletes, run on the VM and by the
//!   oracle; contents compared at checkpoints, plus integrity_check.
//! * `cached_programs_follow_schema_changes` — the same statement texts run
//!   before and after DDL on this and on a second connection.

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
        "graphite-vm-runtime-{}-{tag}.db",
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

/// Run `sql` (one or more statements) with the oracle in quote mode.
fn oracle_run(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".mode quote")
        .arg(db)
        .arg(sql)
        .output()
        .unwrap();
    if !out.status.success() || !out.stderr.is_empty() {
        return format!("error: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let s = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    if s.is_empty() { "ok".into() } else { s }
}

/// Run a long script with the oracle, feeding it on stdin.
fn oracle_script(db: &Path, sql: &str) -> String {
    use std::io::Write;
    let mut child = Command::new("sqlite3")
        .arg(db)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(sql.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    if !out.status.success() || !out.stderr.is_empty() {
        return format!("error: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let s = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    if s.is_empty() { "ok".into() } else { s }
}

fn rows_text(r: &graphitesql::QueryResult) -> String {
    let s = r
        .rows
        .iter()
        .map(|row| row.iter().map(quote).collect::<Vec<_>>().join(","))
        .collect::<Vec<_>>()
        .join("\n");
    if s.is_empty() { "ok".into() } else { s }
}

fn graphite_query(conn: &Connection, sql: &str) -> String {
    match conn.query(sql) {
        Ok(r) => rows_text(&r),
        Err(e) => format!("error: {e}"),
    }
}

/// The schema of the workload.
const SCHEMA: &str = "\
create table t(a integer primary key, b int, c text);
create index tb on t(b);
create table s(k integer primary key, v blob);
";

/// The write programs of this file must list SQLite's exact bytecode.
const CORPUS: &[&str] = &[
    "insert into t values(?1, ?2, ?3)",
    "insert into t(b, c) values(?1, ?2)",
    "insert into s values(?1, ?2)",
    "update s set v = ?2 where k = ?1",
    "update t set c = ?2 where a = ?1",
    "update t set b = b + 1 where a = ?1",
    "delete from t where a = ?1",
    "delete from s where k = ?1",
    "delete from s where k > ?1 and k < ?2",
    "delete from t where a > 100",
    "select a, b, c from t where a = ?1",
    "select k, v from s where k >= ?1",
];

fn explain_oracle(db: &Path, sql: &str) -> String {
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

fn explain_graphite(db: &Path, sql: &str) -> String {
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
    r.rows
        .iter()
        .map(|row| row.iter().map(field).collect::<Vec<_>>().join("|"))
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
    assert!(
        Command::new("sqlite3")
            .arg(&db)
            .arg(SCHEMA)
            .status()
            .unwrap()
            .success()
    );
    let mut failures = Vec::new();
    for sql in CORPUS {
        let (want, got) = (explain_oracle(&db, sql), explain_graphite(&db, sql));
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

/// xorshift64*: a deterministic workload without dependencies.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: i64) -> i64 {
        (self.next() % n.max(1) as u64) as i64
    }
}

/// A blob literal of `n` bytes derived from `seed`.
fn blob(seed: i64, n: usize) -> String {
    let mut s = String::with_capacity(3 + 2 * n);
    s.push_str("x'");
    for i in 0..n {
        s.push_str(&format!(
            "{:02x}",
            (seed as usize).wrapping_mul(31).wrapping_add(i) & 0xff
        ));
    }
    s.push('\'');
    s
}

/// The workload: `(sql, is_checkpoint)`.
fn workload(seed: u64, n: usize) -> Vec<String> {
    let mut r = Rng(seed);
    let mut v = Vec::new();
    let mut next_a = 1i64;
    for step in 0..n {
        let sql = match r.below(16) {
            // Ascending appends (the OP_NewRowid + positioned append path).
            0..=3 => {
                let b = r.below(500);
                format!(
                    "insert into t(b, c) values({b}, 'row {step} {}')",
                    "x".repeat(r.below(40) as usize)
                )
            }
            // Explicit keys, some replacing existing rows.
            4 | 5 => {
                next_a += 1 + r.below(3);
                let a = if r.below(4) == 0 {
                    r.below(next_a + 1) + 1
                } else {
                    next_a + 1000
                };
                format!(
                    "insert or replace into t values({a}, {}, 'k{a}')",
                    r.below(500)
                )
            }
            // Random-key blobs, small to overflowing (the overwrite paths).
            6..=8 => {
                let k = r.below(400);
                let len = match r.below(6) {
                    0 => 5000 + r.below(3000) as usize,
                    1 => 900 + r.below(400) as usize,
                    _ => r.below(120) as usize,
                };
                format!(
                    "insert or replace into s values({k}, {})",
                    blob(k + step as i64, len)
                )
            }
            9 => {
                let k = r.below(400);
                let len = r.below(3) as usize * 700 + r.below(50) as usize;
                format!("update s set v = {} where k = {k}", blob(k * 7, len))
            }
            10 => format!(
                "update t set c = 'u{step}' || c where a = {}",
                r.below(next_a + 1) + 1
            ),
            11 => format!(
                "update t set b = b + 1 where a = {}",
                r.below(next_a + 1) + 1
            ),
            12 => format!("delete from t where a = {}", r.below(next_a + 1) + 1),
            13 => format!("delete from s where k = {}", r.below(400)),
            14 => {
                let lo = r.below(400);
                format!("delete from s where k > {lo} and k < {}", lo + r.below(12))
            }
            _ => {
                let lo = r.below(next_a + 1);
                format!("delete from t where a > {lo} and a < {}", lo + r.below(8))
            }
        };
        v.push(sql);
    }
    v
}

const DUMP: &[&str] = &[
    "select a, b, c from t order by a",
    "select k, hex(v) from s order by k",
    "select count(*), sum(b) from t",
];

fn dump_graphite(conn: &Connection) -> String {
    DUMP.iter()
        .map(|q| graphite_query(conn, q))
        .collect::<Vec<_>>()
        .join("\n")
}

fn dump_oracle(db: &Path) -> String {
    DUMP.iter()
        .map(|q| oracle_run(db, q))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn random_dml_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let (odb, vdb) = (tmpdb("rand-oracle"), tmpdb("rand-vm"));
    assert_eq!(oracle_run(&odb, SCHEMA), "ok");
    let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
    vm.set_use_vm(true);
    // A small page size makes the trees deep and the overwrite and delete
    // paths cross pages often.
    vm.execute("pragma page_size = 512").unwrap();
    assert_eq!(oracle_run(&odb, "pragma page_size"), "4096");
    for ddl in SCHEMA.split(';').filter(|s| !s.trim().is_empty()) {
        vm.execute(ddl).unwrap();
    }
    let script = workload(0x9e37_79b9_7f4a_7c15, 3000);
    let mut failures = Vec::new();
    let mut on_vm = 0;
    let mut batch = String::new();
    for (i, sql) in script.iter().enumerate() {
        if vm.vm_compiles(sql) {
            on_vm += 1;
        }
        if let Err(e) = vm.execute(sql) {
            failures.push(format!("--- {sql}\nvm error: {e}"));
            break;
        }
        batch.push_str(sql);
        batch.push_str(";\n");
        // `RT_EVERY=1` checks after every statement (to pin down a failure).
        if (i + 1) % 500 == 0 || i + 1 == script.len() || std::env::var("RT_EVERY").is_ok() {
            let r = oracle_script(&odb, &batch);
            assert_eq!(r, "ok", "oracle failed on its batch");
            batch.clear();
            let (g, o) = (dump_graphite(&vm), dump_oracle(&odb));
            if g != o {
                failures.push(format!("--- contents differ after statement {i}: {sql}"));
                break;
            }
            let ic = oracle_run(&vdb, "pragma integrity_check");
            if ic != "'ok'" {
                failures.push(format!(
                    "--- after statement {i}: {sql}\nintegrity_check: {ic}"
                ));
                break;
            }
        }
    }
    drop(vm);
    for p in [&odb, &vdb] {
        let _ = std::fs::remove_file(p);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    // Most statements must really have run on the VM.
    assert!(
        on_vm * 10 >= script.len() * 6,
        "only {on_vm} of {} statements compiled on the VM",
        script.len()
    );
    eprintln!("{on_vm} of {} statements ran on the VM", script.len());
}

#[test]
fn scan_with_deletes_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let (odb, vdb) = (tmpdb("scan-oracle"), tmpdb("scan-vm"));
    let mut fill = String::from(SCHEMA);
    for i in 1..=2000 {
        fill.push_str(&format!(
            "insert into t values({i}, {}, '{}');\n",
            (i * 37) % 101,
            "y".repeat((i % 50) as usize)
        ));
    }
    assert_eq!(oracle_script(&odb, &fill), "ok");
    let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
    vm.set_use_vm(true);
    vm.execute("pragma page_size = 1024").unwrap();
    vm.execute_batch(&fill).unwrap();
    let steps = [
        "delete from t where b > 50",
        "update t set c = c || 'zz' where a > 1500",
        "delete from t where a > 100 and a < 900",
        "update t set c = '' where b < 20",
        "delete from t where b = 7",
        "insert into t(b, c) values(1, 'tail')",
        "delete from t where a >= 1000",
        "delete from t",
        "insert into t(b, c) values(2, 'fresh')",
    ];
    let mut failures = Vec::new();
    for sql in steps {
        if !vm.vm_compiles(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
        }
        vm.execute(sql).unwrap();
        assert_eq!(oracle_run(&odb, sql), "ok");
        if dump_graphite(&vm) != dump_oracle(&odb) {
            failures.push(format!("--- contents differ after {sql}"));
            break;
        }
        let ic = oracle_run(&vdb, "pragma integrity_check");
        if ic != "'ok'" {
            failures.push(format!("--- after {sql}\nintegrity_check: {ic}"));
            break;
        }
    }
    drop(vm);
    for p in [&odb, &vdb] {
        let _ = std::fs::remove_file(p);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn cached_programs_follow_schema_changes() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let vdb = tmpdb("cache-vm");
    let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
    vm.set_use_vm(true);
    vm.execute_batch(SCHEMA).unwrap();
    let ins = "insert into t values(?1, ?2, ?3)";
    let sel = "select a, b, c from t where a = ?1";
    let mut p = graphitesql::exec::eval::Params::default();
    assert!(vm.vm_compiles(ins) && vm.vm_compiles(sel));
    for i in 1..=50i64 {
        p.positional = vec![
            Value::Integer(i),
            Value::Integer(i * 2),
            Value::Text("v".into()),
        ];
        vm.execute_params(ins, &p).unwrap();
    }
    p.positional = vec![Value::Integer(7)];
    assert_eq!(rows_text(&vm.query_params(sel, &p).unwrap()), "7,14,'v'");
    // DDL on this connection: the cached programs are dropped and rebuilt.
    vm.execute("create index tc on t(c, b)").unwrap();
    vm.execute("drop index tb").unwrap();
    for i in 51..=60i64 {
        p.positional = vec![
            Value::Integer(i),
            Value::Integer(i * 2),
            Value::Text("w".into()),
        ];
        vm.execute_params(ins, &p).unwrap();
    }
    p.positional = vec![Value::Integer(55)];
    assert_eq!(rows_text(&vm.query_params(sel, &p).unwrap()), "55,110,'w'");
    // DDL from another connection (a schema-cookie change seen at run time).
    {
        let mut other = Connection::open(vdb.to_str().unwrap()).unwrap();
        other.execute("drop index tc").unwrap();
        other.execute("create table extra(z)").unwrap();
        other.execute("create index tb2 on t(b)").unwrap();
    }
    for i in 61..=70i64 {
        p.positional = vec![
            Value::Integer(i),
            Value::Integer(i * 2),
            Value::Text("x".into()),
        ];
        vm.execute_params(ins, &p).unwrap();
    }
    p.positional = vec![Value::Integer(66)];
    assert_eq!(rows_text(&vm.query_params(sel, &p).unwrap()), "66,132,'x'");
    assert_eq!(
        graphite_query(&vm, "select count(*), sum(b) from t"),
        oracle_run(&vdb, "select count(*), sum(b) from t")
    );
    drop(vm);
    assert_eq!(oracle_run(&vdb, "pragma integrity_check"), "'ok'");
    assert_eq!(
        oracle_run(&vdb, "select count(*) from t indexed by tb2 where b > 0"),
        "70"
    );
    let _ = std::fs::remove_file(&vdb);
}
