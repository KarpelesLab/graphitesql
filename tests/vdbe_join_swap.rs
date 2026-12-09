//! B1b: a two-table inner join that the cost model reorders to drive from the
//! *second* table (seeking `from.first` by its cheaper rowid, or a unique index),
//! N-table reorders over ≤1-match inners, order-independent and order-sensitive
//! aggregates over a swapped join, and a driver walked via a *reordering*
//! covering index. Every query's rows (and row order) must equal `sqlite3`'s.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn render(rows: &[Vec<Value>]) -> String {
    rows.iter()
        .map(|r| {
            r.iter()
                .map(|v| match v {
                    Value::Null => String::new(),
                    Value::Integer(i) => i.to_string(),
                    Value::Text(t) => String::from(t.as_str()),
                    Value::Real(r) => r.to_string(),
                    Value::Blob(_) => "blob".into(),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// graphite's rows for `q` equal sqlite's, order included.
fn check(c: &Connection, setup: &str, q: &str) {
    let got = render(
        &c.query(q)
            .unwrap_or_else(|e| panic!("`{q}` failed: {e}"))
            .rows,
    );
    assert_eq!(got, sqlite(setup, q), "graphite vs sqlite for `{q}`");
}

fn sqlite(setup: &str, q: &str) -> String {
    let out = Command::new("sqlite3")
        .arg(":memory:")
        .arg(format!("{setup} {q};"))
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

/// A plain-scanned driver: the swapped join matches sqlite.
#[test]
fn rowid_swap_matches_sqlite() {
    if !sqlite3_available() {
        return;
    }
    // `t` is the rowid table (its PK `a` is the join key → the swap drives from `u`,
    // seeking `t` by rowid). `u` has no index, so it is scanned in rowid order.
    // `u.k=2` repeats to exercise the multi-driver-row case.
    const S: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY, x); \
                     INSERT INTO t VALUES(1,'t1'),(2,'t2'),(3,'t3'); \
                     CREATE TABLE u(k, v); \
                     INSERT INTO u VALUES(2,'q'),(1,'p'),(2,'r'),(9,'z');";
    let mut c = Connection::open_memory().unwrap();
    for stmt in S.split(';') {
        let s = stmt.trim();
        if !s.is_empty() {
            c.execute(s).unwrap();
        }
    }
    for q in [
        "SELECT t.x, u.v FROM t JOIN u ON t.a=u.k",
        "SELECT u.v, t.x FROM t JOIN u ON t.a=u.k",
        "SELECT t.x, u.v FROM t JOIN u ON t.a=u.k WHERE u.v>'p'",
        "SELECT DISTINCT t.x FROM t JOIN u ON t.a=u.k",
        "SELECT t.x, u.v FROM t JOIN u ON t.a=u.k LIMIT 2",
        // The comma form (equality promoted to an ON) swaps too.
        "SELECT t.x, u.v FROM t, u WHERE t.a=u.k",
    ] {
        check(&c, S, q);
    }
}

/// A single-column UNIQUE secondary index on the inner matches ≤1 row; a
/// non-unique index can multi-match (in index-key order). Both match sqlite.
#[test]
fn unique_and_nonunique_index_inner_swap_match_sqlite() {
    if !sqlite3_available() {
        return;
    }
    // `f.a` carries a single-column UNIQUE index; `s.k` is not seekable, so the cost
    // model drives from `s`, seeking `f` by the unique index.
    const SU: &str = "CREATE TABLE f(a UNIQUE, x); \
                      INSERT INTO f VALUES(3,'f3'),(1,'f1'),(2,'f2'); \
                      CREATE TABLE s(k, v); INSERT INTO s VALUES(2,'q'),(1,'p'),(2,'r'),(9,'z');";
    let mut c = Connection::open_memory().unwrap();
    for stmt in SU.split(';') {
        let s = stmt.trim();
        if !s.is_empty() {
            c.execute(s).unwrap();
        }
    }
    for q in [
        "SELECT f.x, s.v FROM f JOIN s ON f.a=s.k",
        "SELECT DISTINCT f.x FROM f JOIN s ON f.a=s.k",
        "SELECT f.x, s.v FROM f JOIN s ON f.a=s.k WHERE s.v>'p'",
    ] {
        check(&c, SU, q);
    }

    // A NON-unique index on the inner can match several rows (in index-key order).
    const SN: &str = "CREATE TABLE f(a, x); CREATE INDEX fa ON f(a); \
                      INSERT INTO f VALUES(1,'f1a'),(1,'f1b'),(2,'f2'); \
                      CREATE TABLE s(k, v); INSERT INTO s VALUES(2,'q'),(1,'p');";
    let mut c2 = Connection::open_memory().unwrap();
    for stmt in SN.split(';') {
        let s = stmt.trim();
        if !s.is_empty() {
            c2.execute(s).unwrap();
        }
    }
    check(&c2, SN, "SELECT f.x, s.v FROM f JOIN s ON f.a=s.k");
}

/// A *bare order-independent* aggregate (count/sum/min/max/avg/total) is invariant
/// to the join drive order; an order-sensitive aggregate (`group_concat`) must
/// fold in sqlite's drive order.
#[test]
fn aggregates_over_swap_match_sqlite() {
    if !sqlite3_available() {
        return;
    }
    const S: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY, b); \
                     INSERT INTO t VALUES(1,'t1'),(2,'t2'),(3,'t3'); \
                     CREATE TABLE u(k, v); \
                     INSERT INTO u VALUES(2,'q'),(1,'p'),(2,'r'),(9,'z'); \
                     CREATE TABLE w(m INTEGER PRIMARY KEY, n); \
                     INSERT INTO w VALUES(1,'A'),(2,'B'),(3,'C');";
    let mut c = Connection::open_memory().unwrap();
    for stmt in S.split(';') {
        let s = stmt.trim();
        if !s.is_empty() {
            c.execute(s).unwrap();
        }
    }
    for q in [
        "SELECT count(*) FROM t JOIN u ON t.a=u.k",
        "SELECT sum(t.a), max(u.v), min(u.v) FROM t JOIN u ON t.a=u.k",
        // Order-independent aggregate over a three-table join (N-table reorder).
        "SELECT count(*) FROM t JOIN u ON t.a=u.k JOIN w ON t.a=w.m",
    ] {
        check(&c, S, q);
    }
    // An order-sensitive aggregate over the swap-join.
    check(&c, S, "SELECT group_concat(u.v) FROM t JOIN u ON t.a=u.k");
}

/// An N-table (three-plus) cost-based reorder of a *plain projection*, with every
/// inner a ≤1-match seek (rowid / single-column unique), and with a non-unique
/// inner. Rows and order match sqlite.
#[test]
fn ntable_plain_projection_reorder_matches_sqlite() {
    if !sqlite3_available() {
        return;
    }
    // `big` is the fact table; `dim1`/`dim2` are rowid dimensions seeked by rowid —
    // every inner matches ≤1 row.
    const S: &str = "CREATE TABLE big(id INTEGER PRIMARY KEY, d1, d2, val); \
                     INSERT INTO big VALUES(1,2,3,'a'),(2,1,2,'b'),(3,3,1,'c'),(4,2,3,'d'); \
                     CREATE TABLE dim1(k INTEGER PRIMARY KEY, n1); \
                     INSERT INTO dim1 VALUES(1,'X'),(2,'Y'),(3,'Z'); \
                     CREATE TABLE dim2(m INTEGER PRIMARY KEY, n2); \
                     INSERT INTO dim2 VALUES(1,'P'),(2,'Q'),(3,'R');";
    let mut c = Connection::open_memory().unwrap();
    for stmt in S.split(';') {
        let s = stmt.trim();
        if !s.is_empty() {
            c.execute(s).unwrap();
        }
    }
    for q in [
        "SELECT big.val, dim1.n1, dim2.n2 FROM big JOIN dim1 ON big.d1=dim1.k \
         JOIN dim2 ON big.d2=dim2.m",
        "SELECT dim1.n1, big.val FROM dim1 JOIN big ON big.d1=dim1.k JOIN dim2 ON big.d2=dim2.m",
        "SELECT big.val FROM big JOIN dim1 ON big.d1=dim1.k JOIN dim2 ON big.d2=dim2.m \
         WHERE dim1.n1>'X'",
    ] {
        check(&c, S, q);
    }

    // A non-unique inner (`dim1.k` non-unique index) can multi-match.
    const SN: &str = "CREATE TABLE big(id INTEGER PRIMARY KEY, d1, d2, val); \
                      INSERT INTO big VALUES(1,1,3,'a'),(2,1,2,'b'); \
                      CREATE TABLE dim1(k, n1); CREATE INDEX d1k ON dim1(k); \
                      INSERT INTO dim1 VALUES(1,'X'),(1,'X2'); \
                      CREATE TABLE dim2(m INTEGER PRIMARY KEY, n2); \
                      INSERT INTO dim2 VALUES(2,'Q'),(3,'R');";
    let mut c2 = Connection::open_memory().unwrap();
    for stmt in SN.split(';') {
        let s = stmt.trim();
        if !s.is_empty() {
            c2.execute(s).unwrap();
        }
    }
    check(
        &c2,
        SN,
        "SELECT big.val, dim1.n1 FROM big JOIN dim1 ON big.d1=dim1.k JOIN dim2 ON big.d2=dim2.m",
    );
}

/// A driver walked via a reordering covering index: the rows come out in the
/// index-key scan order, exactly like sqlite.
#[test]
fn rowid_swap_with_reordering_driver_matches_sqlite() {
    if !sqlite3_available() {
        return;
    }
    // `v` is scanned via the covering index `iv` on `p` (p-order), not rowid order.
    const S: &str = "CREATE TABLE u(x INTEGER PRIMARY KEY, y); \
                     INSERT INTO u VALUES(3,30),(1,10),(2,20); \
                     CREATE TABLE v(p, q); CREATE INDEX iv ON v(p); \
                     INSERT INTO v VALUES(2,200),(1,100),(3,300);";
    let mut c = Connection::open_memory().unwrap();
    for stmt in S.split(';') {
        let s = stmt.trim();
        if !s.is_empty() {
            c.execute(s).unwrap();
        }
    }
    let q = "SELECT DISTINCT u.y FROM u JOIN v ON u.x=v.p";
    check(&c, S, q);
    let got = render(&c.query(q).unwrap().rows);
    assert_eq!(got, "10\n20\n30");
}
