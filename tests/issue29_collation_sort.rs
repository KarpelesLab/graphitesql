//! Issue #29: an `ORDER BY` under a user collation makes exactly SQLite's
//! comparisons, in SQLite's order and argument order — the in-memory sorter
//! (`vdbeSorterSort`: a merge sort over a prepend-built linked list with 64
//! power-of-two slots), GROUP BY (sort, then compare neighbours) and
//! min()/max(). Expected sequences were recorded from SQLite with a logging
//! collation. Not covered (SQLite runs these through an ephemeral b-tree whose
//! comparison sequence is not reproduced): ORDER BY … LIMIT, a plain DISTINCT,
//! compound SELECTs, count(DISTINCT) and in-aggregate ORDER BY.
#![cfg(feature = "std")]

use graphitesql::Connection;
use std::sync::Mutex;

static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
// The collation registry is process-global: serialize the tests in this file.
static SERIAL: Mutex<()> = Mutex::new(());

fn conn(data: &[&str]) -> Connection {
    let mut c = Connection::open_memory().unwrap();
    c.register_collation("logc", |a, b| {
        LOG.lock().unwrap().push(format!("{a}:{b}"));
        a.cmp(b)
    });
    c.execute_batch("CREATE TABLE t(x TEXT); CREATE TABLE u(x TEXT COLLATE logc);")
        .unwrap();
    for d in data {
        c.execute(&format!("INSERT INTO t VALUES('{d}')")).unwrap();
        c.execute(&format!("INSERT INTO u VALUES('{d}')")).unwrap();
    }
    c
}

fn run(c: &Connection, sql: &str) -> String {
    LOG.lock().unwrap().clear();
    c.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    LOG.lock().unwrap().join(" ")
}

#[test]
fn order_by_matches_sqlite_sorter() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let cases: &[(&[&str], &str, &str)] = &[
        (
            &["d", "b", "e", "a", "c"],
            "SELECT x FROM t ORDER BY x COLLATE logc",
            "a:c b:e b:a b:c e:c d:a d:b d:c d:e",
        ),
        (
            &["d", "b", "e", "a", "c"],
            "SELECT x FROM t ORDER BY x COLLATE logc DESC",
            "a:c b:e e:c b:c b:a d:e d:c",
        ),
        (
            &["d", "b", "e", "a", "c"],
            "SELECT x FROM u ORDER BY x",
            "a:c b:e b:a b:c e:c d:a d:b d:c d:e",
        ),
        (
            &["c", "a", "b", "a", "c", "b", "d"],
            "SELECT x FROM t ORDER BY x COLLATE logc",
            "b:d a:c a:b c:b c:d a:b c:a c:b a:a b:a b:b c:b c:c",
        ),
        (
            &["c", "a", "b", "a", "c", "b", "d"],
            "SELECT x FROM t ORDER BY x COLLATE logc DESC",
            "b:d a:c c:d c:b a:b a:b c:b c:d c:c b:c b:b a:b a:a",
        ),
        (
            &["c", "a", "b", "a", "c", "b", "d"],
            "SELECT x FROM u ORDER BY x",
            "b:d a:c a:b c:b c:d a:b c:a c:b a:a b:a b:b c:b c:c",
        ),
        (
            &["d", "b", "e", "a", "c"],
            "SELECT x, count(*) FROM u GROUP BY x",
            "a:c b:e b:a b:c e:c d:a d:b d:c d:e a:b b:c c:d d:e",
        ),
        (
            &["c", "a", "b", "a", "c", "b", "d"],
            "SELECT x, count(*) FROM u GROUP BY x",
            "b:d a:c a:b c:b c:d a:b c:a c:b a:a b:a b:b c:b c:c a:a a:b b:b b:c c:c c:d",
        ),
        // ORDER BY = GROUP BY: one sort, in the ORDER BY's direction.
        (
            &["c", "a", "b", "a", "c", "b", "d"],
            "SELECT x, count(*) FROM u GROUP BY x ORDER BY x DESC",
            "b:d a:c c:d c:b a:b a:b c:b c:d c:c b:c b:b a:b a:a d:c c:c c:b b:b b:a a:a",
        ),
        // DISTINCT + matching ORDER BY runs as a GROUP BY.
        (
            &["d", "b", "e", "a", "c"],
            "SELECT DISTINCT x FROM u ORDER BY x",
            "a:c b:e b:a b:c e:c d:a d:b d:c d:e a:b b:c c:d d:e",
        ),
        // min/max compare (best so far, new value).
        (
            &["c", "a", "b", "a", "c", "b", "d"],
            "SELECT min(x) FROM u",
            "c:a a:b a:a a:c a:b a:d",
        ),
        (
            &["c", "a", "b", "a", "c", "b", "d"],
            "SELECT max(x) FROM u",
            "c:a c:b c:a c:c c:b c:d",
        ),
        (
            &["c", "a", "b", "a", "c", "b", "d"],
            "SELECT x FROM u WHERE x = 'c'",
            "c:c a:c b:c a:c c:c b:c d:c",
        ),
    ];
    for (data, sql, want) in cases {
        let c = conn(data);
        for vdbe in [false, true] {
            c.set_use_vdbe(vdbe);
            assert_eq!(run(&c, sql), *want, "{sql} over {data:?} (vdbe={vdbe})");
        }
    }
}
