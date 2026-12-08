//! Micro-benchmarks for query-planner shapes (join order, seeks driven by
//! bound parameters, correlated subqueries, ORDER BY / GROUP BY).
//!
//! `cargo run --release --example planner_bench -- [rows]` (default 20000).

use graphitesql::exec::eval::Params;
use graphitesql::{Connection, Value};
use std::time::Instant;

fn main() {
    let n: i64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
    let mut db = Connection::open_memory().unwrap();
    db.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b INT, c TEXT)")
        .unwrap();
    db.execute("CREATE TABLE u(id INTEGER PRIMARY KEY, t_a INT, v INT)")
        .unwrap();
    db.execute("BEGIN").unwrap();
    for i in 1..=n {
        db.execute(&format!(
            "INSERT INTO t VALUES({i},{},{},'c{}')",
            i,
            (i * 7919) % n,
            i % 100
        ))
        .unwrap();
        db.execute(&format!(
            "INSERT INTO u VALUES({i},{},{})",
            (i * 31) % n,
            i % 13
        ))
        .unwrap();
    }
    db.execute("COMMIT").unwrap();
    db.execute("CREATE INDEX t_a ON t(a)").unwrap();
    db.execute("CREATE INDEX t_b ON t(b)").unwrap();
    db.execute("CREATE INDEX u_ta ON u(t_a)").unwrap();

    let p = Params {
        positional: vec![Value::Integer(n / 2)],
        named: Vec::new(),
    };
    let cases: &[(&str, &str, bool)] = &[
        (
            "join u->t, WHERE u.id=? (bound)",
            "SELECT t.c FROM u JOIN t ON t.a=u.t_a WHERE u.id=?1",
            true,
        ),
        (
            "join u->t, WHERE u.id=literal",
            "SELECT t.c FROM u JOIN t ON t.a=u.t_a WHERE u.id=10000",
            false,
        ),
        (
            "join t,u order, WHERE u.id=? (bound)",
            "SELECT t.c FROM t JOIN u ON t.a=u.t_a WHERE u.id=?1",
            true,
        ),
        (
            "correlated count(*)",
            "SELECT count((SELECT count(*) FROM u WHERE u.t_a=t.a)) FROM t",
            false,
        ),
        (
            "ORDER BY b LIMIT 10",
            "SELECT id, b FROM t ORDER BY b LIMIT 10",
            false,
        ),
        (
            "ORDER BY c LIMIT 10 (no index)",
            "SELECT id, c FROM t ORDER BY c LIMIT 10",
            false,
        ),
        (
            "join + GROUP BY",
            "SELECT u.v, count(*) FROM u JOIN t ON t.a=u.t_a GROUP BY u.v",
            false,
        ),
        ("WHERE 0", "SELECT * FROM t WHERE 0", false),
    ];
    for vdbe in [false, true] {
        db.set_use_vdbe(vdbe);
        // `PLANNER_BENCH_FILTER=<substring>` runs only the matching cases
        // (with `PLANNER_BENCH_REPS` repetitions), e.g. under a profiler.
        let filter = std::env::var("PLANNER_BENCH_FILTER").unwrap_or_default();
        let reps: usize = std::env::var("PLANNER_BENCH_REPS")
            .ok()
            .and_then(|r| r.parse().ok())
            .unwrap_or(5);
        for (name, sql, bound) in cases {
            if !name.contains(filter.as_str()) {
                continue;
            }
            let run = || {
                if *bound {
                    db.query_params(sql, &p).unwrap()
                } else {
                    db.query(sql).unwrap()
                }
            };
            run();
            let t0 = Instant::now();
            let mut rows = 0;
            for _ in 0..reps {
                rows = run().rows.len();
            }
            let dt = t0.elapsed().as_secs_f64() / reps as f64;
            println!(
                "{:<5} {:<40} {:>10.3} ms  ({rows} rows)",
                if vdbe { "vdbe" } else { "tree" },
                name,
                dt * 1e3
            );
        }
    }
}
