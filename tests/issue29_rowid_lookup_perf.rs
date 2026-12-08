//! Issue #29: a rowid / INTEGER PRIMARY KEY point lookup with a bound
//! parameter seeks (O(log n)) on both engines instead of scanning the table.
//! Checked by timing: a batch of point lookups must cost far less than a
//! single full scan of the same table (a scan-per-lookup would cost ~50x).
#![cfg(feature = "std")]

use graphitesql::exec::eval::Params;
use graphitesql::{Connection, Value};
use std::time::Instant;

#[test]
fn bound_point_lookups_seek() {
    const N: i64 = 20_000;
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch("CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c INT); BEGIN;")
        .unwrap();
    for i in 1..=N {
        c.execute(&format!("INSERT INTO t VALUES({i}, 'row{i}', {})", i % 100))
            .unwrap();
    }
    c.execute("COMMIT").unwrap();
    let p = |v: i64| Params {
        positional: vec![Value::Integer(v)],
        named: vec![(":x".into(), Value::Integer(v))],
    };
    for vdbe in [true, false] {
        c.set_use_vdbe(vdbe);
        let t0 = Instant::now();
        let r = c.query("SELECT count(*) FROM t WHERE c + 0 = -1").unwrap();
        assert_eq!(r.rows[0][0], Value::Integer(0));
        let scan = t0.elapsed();
        for sql in [
            "SELECT * FROM t WHERE rowid = ?",
            "SELECT * FROM t WHERE a = ?",
            "SELECT b FROM t WHERE a = ?1",
            "SELECT * FROM t WHERE a = :x",
        ] {
            let t0 = Instant::now();
            for k in 0..50 {
                let v = (k * 397) % N + 1;
                let r = c.query_params(sql, &p(v)).unwrap();
                assert_eq!(r.rows.len(), 1, "{sql}");
            }
            let lookups = t0.elapsed();
            assert!(
                lookups < scan,
                "{sql} (vdbe={vdbe}): 50 lookups took {lookups:?}, one scan {scan:?}"
            );
        }
    }
}
