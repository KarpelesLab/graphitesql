//! Sliding window frames (`ROWS`/`RANGE`/`GROUPS` whose start advances) are
//! computed incrementally with SQLite's `xInverse` semantics — checked against
//! sqlite3, including the quirks an inverse exposes (a `sum` stays REAL once a
//! real has passed through its frame; an integer overflow that leaves the frame
//! recovers the exact path).

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

fn render(result: &graphitesql::QueryResult) -> String {
    result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| match v {
                    Value::Null => String::new(),
                    Value::Integer(i) => i.to_string(),
                    Value::Text(s) => String::from(s.as_str()),
                    Value::Real(r) => graphitesql::exec::eval::format_real(*r),
                    Value::Blob(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn sliding_window_aggregates_match_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, g INT, k INT, v);\
        INSERT INTO t(g,k,v) VALUES (1,1,1.5),(1,2,2),(1,2,3),(1,4,NULL),(1,5,4),(1,7,'5'),\
        (2,1,9223372036854775807),(2,2,10),(2,3,-20),(2,3,7),(2,9,0.1),(2,10,0.2),(2,11,0.3),\
        (3,1,1),(3,1,2),(3,2,3),(3,5,'x'),(3,6,-9223372036854775808),(3,6,-1),(3,8,4);";
    let mut g = Connection::open_memory().unwrap();
    for s in setup.split(';') {
        if !s.trim().is_empty() {
            g.execute(s).unwrap();
        }
    }
    let frames = [
        "ROWS BETWEEN 1 PRECEDING AND CURRENT ROW",
        "ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING",
        "ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING",
        "ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING",
        "ROWS BETWEEN 1 FOLLOWING AND 1 FOLLOWING",
        "ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING",
        "ROWS BETWEEN 1 PRECEDING AND 2 PRECEDING",
        "RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING",
        "RANGE BETWEEN 2 PRECEDING AND 1 PRECEDING",
        "RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING",
        "GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW",
        "GROUPS BETWEEN CURRENT ROW AND 1 FOLLOWING",
        "ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW",
    ];
    // One window function per query: SQLite shares its "skip the rows in no
    // frame" counter across every function of one `ROWS <n> FOLLOWING` window,
    // so with several functions only the first skips them, and a `FILTER`ed-out
    // row does not consume the count (the next passing row is skipped instead)
    // — quirks not modelled, so FILTER is not combined with those frames.
    let funcs = [
        "sum(v)",
        "total(v)",
        "avg(v)",
        "count(v)",
        "count(*)",
        "min(v)",
        "max(v)",
        "sum(v) FILTER (WHERE id % 2 = 0)",
        "count(*) FILTER (WHERE id % 3 <> 0)",
    ];
    let mut queries = Vec::new();
    for f in frames {
        for func in funcs {
            if func.contains("FILTER") && f.starts_with("ROWS BETWEEN 1 FOLLOWING") {
                continue;
            }
            queries.push(format!(
                "SELECT id, {func} OVER (PARTITION BY g ORDER BY k {f}) FROM t ORDER BY id"
            ));
        }
    }
    let script: String = setup.to_string();
    for q in &queries {
        let o = Command::new("sqlite3")
            .arg(":memory:")
            .arg(format!("{script}{q};"))
            .output()
            .unwrap();
        // An erroring query (integer overflow) must error in both engines.
        let want_err = !o.status.success();
        let want = String::from_utf8_lossy(&o.stdout).trim_end().to_string();
        match g.query(q) {
            Ok(r) => {
                assert!(!want_err, "sqlite3 errored but graphitesql did not: {q}");
                assert_eq!(render(&r), want, "diverged: {q}");
            }
            Err(e) => assert!(
                want_err,
                "graphitesql errored ({e}) but sqlite3 did not: {q}"
            ),
        }
    }
}
