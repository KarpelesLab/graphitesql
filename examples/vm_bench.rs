//! Micro-benchmarks of the VDBE run-time (`crate::vm`) against the legacy
//! executor: point query by rowid, point query through an index, full scan,
//! bulk INSERT, UPDATE and DELETE by rowid, each run with the VM forced on
//! and off over the same data.
//!
//! ```text
//! cargo run --release --example vm_bench -- [--rows N] [--vm-only] [--only NAME,..]
//! ```
//!
//! Every statement is reported with whether it really compiles on the VM
//! (`vm`) or falls back to the legacy engine (`legacy`), so a VM number is
//! only meaningful on a `vm` line. Compare against SQLite with the companion C
//! harness `examples/vm_bench_sqlite.c` (same statements and row counts, run
//! through `sqlite3_prepare_v2` once + `sqlite3_reset`, plus a
//! prepare-per-execution point query), built against the amalgamation that
//! `scripts/speedtest-compare.sh` caches:
//!
//! ```text
//! A=~/.cache/graphitesql-oracle/sqlite-amalgamation-3550000
//! cc -O2 -I$A examples/vm_bench_sqlite.c $A/sqlite3.c -lm -lpthread -o vm_bench_sqlite
//! ./vm_bench_sqlite 20000
//! ```

use std::time::Instant;

use graphitesql::exec::eval::Params;
use graphitesql::{Connection, Value};

struct Bench {
    rows: i64,
    /// `--vm-only`: skip the legacy runs (for profiling the VM).
    vm_only: bool,
    only: Option<Vec<String>>,
}

fn setup(vm: bool, rows: i64) -> Connection {
    let mut db = Connection::open_memory().expect("open");
    db.set_use_vm(vm);
    db.execute("CREATE TABLE t(a INTEGER PRIMARY KEY, b INTEGER, c TEXT)")
        .unwrap();
    db.execute("CREATE INDEX tb ON t(b)").unwrap();
    db.execute("BEGIN").unwrap();
    let mut p = Params::default();
    for i in 1..=rows {
        p.positional = vec![
            Value::Integer(i),
            Value::Integer((i * 7919) % rows),
            Value::Text(format!("row number {i}").as_str().into()),
        ];
        db.execute_params("INSERT INTO t VALUES(?1, ?2, ?3)", &p)
            .unwrap();
    }
    db.execute("COMMIT").unwrap();
    db
}

fn time<F: FnMut()>(mut f: F) -> f64 {
    let t = Instant::now();
    f();
    t.elapsed().as_secs_f64()
}

impl Bench {
    fn wanted(&self, name: &str) -> bool {
        self.only
            .as_ref()
            .is_none_or(|o| o.iter().any(|n| n == name))
    }

    fn report(&self, name: &str, sql: &str, iters: i64, f: &dyn Fn(bool) -> f64) {
        if !self.wanted(name) {
            return;
        }
        let mut probe = setup(true, 1);
        probe
            .execute("CREATE TABLE u(a INTEGER PRIMARY KEY, b INTEGER, c TEXT)")
            .unwrap();
        let on = if probe.vm_compiles(sql) {
            "vm"
        } else {
            "legacy"
        };
        let t_vm = f(true);
        let t_legacy = if self.vm_only { f64::NAN } else { f(false) };
        println!(
            "{name:<14} {on:<6} vm {:>9.0} ns/op   legacy {:>9.0} ns/op   ratio {:.2}",
            t_vm * 1e9 / iters as f64,
            t_legacy * 1e9 / iters as f64,
            t_vm / t_legacy
        );
    }
}

fn main() {
    let mut b = Bench {
        rows: 20_000,
        vm_only: false,
        only: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--rows" => b.rows = args.next().and_then(|s| s.parse().ok()).expect("--rows N"),
            "--vm-only" => b.vm_only = true,
            "--only" => {
                b.only = Some(
                    args.next()
                        .expect("--only NAME,..")
                        .split(',')
                        .map(String::from)
                        .collect(),
                )
            }
            _ => panic!("unknown option {a}"),
        }
    }
    let rows = b.rows;

    let sql = "SELECT b, c FROM t WHERE a=?1";
    b.report("point_rowid", sql, rows * 10, &|vm| {
        let db = setup(vm, rows);
        let mut p = Params::default();
        time(|| {
            for i in 1..=rows * 10 {
                p.positional = vec![Value::Integer((i * 13) % rows + 1)];
                let r = db.query_params(sql, &p).unwrap();
                assert_eq!(r.rows.len(), 1);
            }
        })
    });

    let sql = "SELECT a FROM t WHERE b=?1";
    b.report("point_index", sql, rows, &|vm| {
        let db = setup(vm, rows);
        let mut p = Params::default();
        time(|| {
            for i in 0..rows {
                p.positional = vec![Value::Integer(i)];
                db.query_params(sql, &p).unwrap();
            }
        })
    });

    let sql = "SELECT count(*), sum(b), max(length(c)) FROM t";
    b.report("scan_agg", sql, rows * 20, &|vm| {
        let db = setup(vm, rows);
        time(|| {
            for _ in 0..20 {
                db.query(sql).unwrap();
            }
        })
    });

    let sql = "SELECT a, b, c FROM t";
    b.report("scan_rows", sql, rows * 10, &|vm| {
        let db = setup(vm, rows);
        time(|| {
            for _ in 0..10 {
                let r = db.query(sql).unwrap();
                assert_eq!(r.rows.len() as i64, rows);
            }
        })
    });

    let sql = "INSERT INTO u VALUES(?1, ?2, ?3)";
    b.report("insert", sql, rows, &|vm| {
        let mut db = setup(vm, 1);
        db.execute("CREATE TABLE u(a INTEGER PRIMARY KEY, b INTEGER, c TEXT)")
            .unwrap();
        let mut p = Params::default();
        time(|| {
            db.execute("BEGIN").unwrap();
            for i in 1..=rows {
                p.positional = vec![
                    Value::Integer(i),
                    Value::Integer(i * 3),
                    Value::Text("some text value".into()),
                ];
                db.execute_params(sql, &p).unwrap();
            }
            db.execute("COMMIT").unwrap();
        })
    });

    let sql = "UPDATE t SET b=b+1 WHERE a=?1";
    b.report("update_rowid", sql, rows, &|vm| {
        let mut db = setup(vm, rows);
        let mut p = Params::default();
        time(|| {
            db.execute("BEGIN").unwrap();
            for i in 1..=rows {
                p.positional = vec![Value::Integer(i)];
                db.execute_params(sql, &p).unwrap();
            }
            db.execute("COMMIT").unwrap();
        })
    });

    let sql = "DELETE FROM t WHERE a=?1";
    b.report("delete_rowid", sql, rows, &|vm| {
        let mut db = setup(vm, rows);
        let mut p = Params::default();
        time(|| {
            db.execute("BEGIN").unwrap();
            for i in 1..=rows {
                p.positional = vec![Value::Integer(i)];
                db.execute_params(sql, &p).unwrap();
            }
            db.execute("COMMIT").unwrap();
        })
    });
}
