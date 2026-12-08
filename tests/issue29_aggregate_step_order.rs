//! Issue #29: SQLite steps every aggregate of a row before moving to the next
//! row (row-major), then finalizes them in column order. Expected sequences
//! were recorded from SQLite with a logging aggregate.
use graphitesql::exec::AggregateFunction;
use graphitesql::{Connection, Result, Value};
use std::cell::RefCell;
use std::rc::Rc;

type Log = Rc<RefCell<Vec<String>>>;

struct S {
    n: i64,
    log: Log,
}

impl AggregateFunction for S {
    fn step(&mut self, args: &[Value]) -> Result<()> {
        let a: Vec<String> = args
            .iter()
            .map(|v| match v {
                Value::Integer(i) => i.to_string(),
                other => format!("{other:?}"),
            })
            .collect();
        self.log.borrow_mut().push(format!("step({})", a.join(",")));
        self.n += 1;
        Ok(())
    }
    fn finalize(&mut self) -> Result<Value> {
        self.log.borrow_mut().push("final".into());
        Ok(Value::Integer(self.n))
    }
}

fn setup() -> (Connection, Log) {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch("CREATE TABLE t(a,b,g); INSERT INTO t VALUES(1,10,1),(2,20,2),(3,30,1);")
        .unwrap();
    let log: Log = Rc::default();
    let l = log.clone();
    c.register_aggregate_function("s", move || {
        Box::new(S {
            n: 0,
            log: l.clone(),
        })
    });
    (c, log)
}

const CASES: &[(&str, &str)] = &[
    (
        "SELECT s(a), s(b) FROM t",
        "step(1) step(10) step(2) step(20) step(3) step(30) final final",
    ),
    (
        "SELECT s(a), count(*), s(b) FROM t",
        "step(1) step(10) step(2) step(20) step(3) step(30) final final",
    ),
    (
        "SELECT g, s(a), s(b) FROM t GROUP BY g",
        "step(1) step(10) step(3) step(30) final final step(2) step(20) final final",
    ),
    (
        "SELECT s(DISTINCT g), s(a) FROM t",
        "step(1) step(1) step(2) step(2) step(3) final final",
    ),
    (
        "SELECT s(a) FILTER (WHERE a > 1), s(b) FROM t",
        "step(10) step(2) step(20) step(3) step(30) final final",
    ),
    ("SELECT s(a), s(a) FROM t", "step(1) step(2) step(3) final"),
    (
        "SELECT s(a) FROM t HAVING s(b) > 0",
        "step(1) step(10) step(2) step(20) step(3) step(30) final final",
    ),
    (
        "SELECT s(a) FROM t ORDER BY s(b)",
        "step(1) step(10) step(2) step(20) step(3) step(30) final final",
    ),
    (
        "SELECT g, s(a) FROM t GROUP BY g ORDER BY s(b)",
        "step(1) step(10) step(3) step(30) final final step(2) step(20) final final",
    ),
    (
        "SELECT s(a, b), s(b) FROM t WHERE a <> 2",
        "step(1,10) step(10) step(3,30) step(30) final final",
    ),
];

#[test]
fn user_aggregates_step_row_major() {
    let (c, log) = setup();
    for vdbe in [false, true] {
        c.set_use_vdbe(vdbe);
        for (sql, want) in CASES {
            log.borrow_mut().clear();
            c.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert_eq!(log.borrow().join(" "), *want, "{sql} (vdbe={vdbe})");
        }
    }
}
