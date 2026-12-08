//! Issue #29: SQLite only calls a user function while executing, with the real
//! arguments — never a preparatory "probe" call (e.g. with NULLs). Expected
//! call sequences match SQLite's (checked with a logging function).
use graphitesql::exec::eval::Params;
use graphitesql::{Connection, Value};
use std::cell::RefCell;
use std::rc::Rc;

fn logged(c: &mut Connection) -> Rc<RefCell<Vec<Vec<Value>>>> {
    let log = Rc::new(RefCell::new(Vec::new()));
    let l = log.clone();
    c.register_function("f", move |args| {
        l.borrow_mut().push(args.to_vec());
        Ok(args.first().cloned().unwrap_or(Value::Null))
    });
    log
}

#[test]
fn user_function_sees_only_real_calls() {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(1),(2);")
        .unwrap();
    let log = logged(&mut c);
    let i = |n| Value::Integer(n);
    let cases: Vec<(&str, Vec<Vec<Value>>)> = vec![
        ("SELECT f(a) FROM t", vec![vec![i(1)], vec![i(2)]]),
        (
            "SELECT a FROM t WHERE f(a) = 2",
            vec![vec![i(1)], vec![i(2)]],
        ),
        ("SELECT f(7)", vec![vec![i(7)]]),
        ("SELECT a FROM t WHERE 0 AND f(a)", vec![]),
        ("SELECT f(a) FROM t WHERE a > 5", vec![]),
        (
            "SELECT count(*) FROM t GROUP BY f(a)",
            vec![vec![i(1)], vec![i(2)]],
        ),
        // Result columns are computed in scan order, before the sort.
        (
            "SELECT f(a) FROM t ORDER BY a DESC",
            vec![vec![i(1)], vec![i(2)]],
        ),
        // A user function is not deterministic: constant calls run per row.
        (
            "SELECT f(1) + f(2) FROM t",
            vec![vec![i(1)], vec![i(2)], vec![i(1)], vec![i(2)]],
        ),
    ];
    for vdbe in [false, true] {
        c.set_use_vdbe(vdbe);
        for (sql, want) in &cases {
            log.borrow_mut().clear();
            c.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert_eq!(&*log.borrow(), want, "{sql} (vdbe={vdbe})");
        }
    }
    for (sql, want) in [
        ("INSERT INTO t VALUES(f(3))", vec![vec![i(3)]]),
        ("UPDATE t SET a = f(a) WHERE a = 3", vec![vec![i(3)]]),
        (
            "DELETE FROM t WHERE f(a) = 99",
            vec![vec![i(1)], vec![i(2)], vec![i(3)]],
        ),
    ] {
        log.borrow_mut().clear();
        c.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(*log.borrow(), want, "{sql}");
    }
    log.borrow_mut().clear();
    let p = Params {
        positional: vec![i(5)],
        ..Default::default()
    };
    c.query_params("SELECT f(?)", &p).unwrap();
    assert_eq!(*log.borrow(), vec![vec![i(5)]]);
    // An unknown function is still reported without running anything.
    let e = c.query("SELECT nosuch(a) FROM t").unwrap_err();
    assert!(e.to_string().contains("no such function: nosuch"), "{e}");
}
