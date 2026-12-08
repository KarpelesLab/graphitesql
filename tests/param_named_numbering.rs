//! Parameter numbering follows SQLite's `sqlite3ExprAssignVarNumber` in parse
//! (lexical) order: a bare `?` is one greater than the largest number so far,
//! `?N` raises that maximum, and a named parameter takes the next number on
//! its first appearance. graphite used to leave named parameters out of the
//! count, so `SELECT :a, ?` numbered the `?` as 1 (SQLite: 2) — binding by
//! index (the C API) then fed the wrong value, and the VM's `OP_Variable`
//! numbers differed from SQLite's. Numbering is fixed by the parser, so it is
//! independent of the order code generation visits the expressions in (the
//! SELECT codegen evaluates OFFSET before LIMIT, for instance).

#![cfg(feature = "std")]

use graphitesql::exec::eval::Params;
use graphitesql::{Connection, Value};
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn ints(v: &[i64]) -> Vec<Value> {
    v.iter().map(|i| Value::Integer(*i)).collect()
}

#[test]
fn named_parameters_take_part_in_numbering() {
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE t(a)").unwrap();
    c.execute("INSERT INTO t VALUES(1),(2),(3),(4),(5)")
        .unwrap();
    // (sql, positional, named, expected row)
    #[allow(clippy::type_complexity)]
    let cases: &[(&str, &[i64], &[(&str, i64)], &[i64])] = &[
        // `?` after `:a` is parameter 2.
        ("SELECT :a, ?", &[10, 20], &[(":a", 1)], &[1, 20]),
        // `:a` is 2 between two bare `?`s, which are 1 and 3.
        ("SELECT ?, :a, ?", &[10, 20, 30], &[(":a", 2)], &[10, 2, 30]),
        // A repeated name keeps its number.
        (
            "SELECT :a, ?, :a, ?",
            &[10, 20, 30],
            &[(":a", 1)],
            &[1, 20, 1, 30],
        ),
        // `?N` raises the maximum; the name follows it.
        (
            "SELECT ?2, :x, ?",
            &[10, 20, 30, 40],
            &[(":x", 3)],
            &[20, 3, 40],
        ),
    ];
    for vm in [false, true] {
        c.set_use_vm(vm);
        for (sql, pos, named, want) in cases {
            let params = Params {
                positional: ints(pos),
                named: named
                    .iter()
                    .map(|(k, v)| (k.to_string(), Value::Integer(*v)))
                    .collect(),
            };
            let got = c.query_params(sql, &params).unwrap().rows;
            assert_eq!(got, vec![ints(want)], "vm={vm}: {sql}");
        }
    }
}

/// `LIMIT ? OFFSET ?` numbers LIMIT first; the comma form `LIMIT ?, ?`
/// numbers the OFFSET (written first) as 1.
#[test]
fn limit_offset_parameters_in_lexical_order() {
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE t(a)").unwrap();
    c.execute("INSERT INTO t VALUES(1),(2),(3),(4),(5)")
        .unwrap();
    for vm in [false, true] {
        c.set_use_vm(vm);
        let p = Params {
            positional: ints(&[2, 1]),
            named: Vec::new(),
        };
        let r = c
            .query_params("SELECT a FROM t ORDER BY a LIMIT ? OFFSET ?", &p)
            .unwrap();
        assert_eq!(r.rows, vec![ints(&[2]), ints(&[3])], "vm={vm}");
        let r = c
            .query_params("SELECT a FROM t ORDER BY a LIMIT ?, ?", &p)
            .unwrap();
        assert_eq!(r.rows, vec![ints(&[3])], "vm={vm}");
    }
}

/// The VM's `OP_Variable` numbers match the oracle's `EXPLAIN`.
#[test]
fn vm_variable_numbers_match_sqlite() {
    if !sqlite3_available() {
        return;
    }
    let setup = "CREATE TABLE t(a, b);";
    let mut cc = Connection::open_memory().unwrap();
    cc.set_use_vm(true);
    cc.execute(setup).unwrap();
    for sql in [
        "SELECT :a, ?, :a, ?",
        "SELECT ?5, ?, :x",
        "SELECT a FROM t WHERE a = :x AND b = ?",
        "UPDATE t SET a = :v WHERE b = ?",
        "INSERT INTO t VALUES(:z, ?), (?, :z)",
        "DELETE FROM t WHERE a = ? AND b = :q",
    ] {
        assert!(cc.vm_compiles(sql), "{sql} should compile on the VM");
        let ours: Vec<String> = cc
            .query(&format!("EXPLAIN {sql}"))
            .unwrap()
            .rows
            .iter()
            .filter(|r| r[1] == Value::Text("Variable".into()))
            .map(|r| format!("{:?}", r[2]))
            .collect();
        let out = Command::new("sqlite3")
            .arg(":memory:")
            .arg(format!("{setup} EXPLAIN {sql};"))
            .output()
            .unwrap();
        let theirs: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                (f.get(1) == Some(&"Variable")).then(|| format!("Integer({})", f[2]))
            })
            .collect();
        assert!(!theirs.is_empty(), "{sql}");
        assert_eq!(ours, theirs, "{sql}");
    }
}
