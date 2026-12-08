//! Deeply nested SQL of every shape, at SQLite's own limits and one past them,
//! run on a 2 MiB thread (the default for a spawned Rust thread) and compared
//! with the sqlite3 CLI.
//!
//! SQLite bounds a statement by expression height (`SQLITE_MAX_EXPR_DEPTH`,
//! 1000 — accumulated across nested subqueries while resolving), by its
//! parser stack (`Recursion limit`, 2500 entries) and by the number of
//! compound-select terms (500). graphite must reject exactly what SQLite
//! rejects, with the same message. Where SQLite accepts, graphite returns the
//! same value — or, when its native-stack budget runs out first (an
//! unoptimized build's frames are large), fails cleanly with
//! `Expression tree is too large (native stack limit reached)`. Never a
//! stack overflow.

#![cfg(feature = "std")]

use graphitesql::{Connection, Error, Value};
use std::io::Write;
use std::process::{Command, Stdio};

const SETUP: &str = "CREATE TABLE t(a,b);\nINSERT INTO t VALUES(1,2);\n";
const NATIVE: &str = "Expression tree is too large (native stack limit reached)";

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn rep(s: &str, n: usize) -> String {
    s.repeat(n)
}

fn join(item: &str, sep: &str, n: usize) -> String {
    vec![item; n].join(sep)
}

/// `(name, SQLite's largest accepted size, generator)`.
#[allow(clippy::type_complexity)]
fn shapes() -> Vec<(&'static str, usize, Box<dyn Fn(usize) -> String>)> {
    vec![
        (
            "plus",
            1000,
            Box::new(|n| format!("SELECT {};", join("1", "+", n))),
        ),
        (
            "paren",
            2493,
            Box::new(|n| format!("SELECT {}1{};", rep("(", n), rep(")", n))),
        ),
        (
            "neg",
            999,
            Box::new(|n| format!("SELECT {}1;", rep("- ", n))),
        ),
        (
            "not",
            999,
            Box::new(|n| format!("SELECT {}1;", rep("NOT ", n))),
        ),
        (
            "bitnot",
            999,
            Box::new(|n| format!("SELECT {}1;", rep("~", n))),
        ),
        (
            "subq",
            43,
            Box::new(|n| format!("SELECT {}1{};", rep("(SELECT ", n), rep(")", n))),
        ),
        (
            "subqfrom",
            415,
            Box::new(|n| {
                format!(
                    "SELECT * FROM {}t{};",
                    rep("(SELECT * FROM ", n),
                    rep(")", n)
                )
            }),
        ),
        (
            "abs",
            831,
            Box::new(|n| format!("SELECT {}1{};", rep("abs(", n), rep(")", n))),
        ),
        (
            "coalesce",
            498,
            Box::new(|n| format!("SELECT {}1{};", rep("coalesce(1,", n), rep(")", n))),
        ),
        (
            "case",
            498,
            Box::new(|n| format!("SELECT {}1{};", rep("CASE WHEN 1 THEN ", n), rep(" END", n))),
        ),
        (
            "caseelse",
            623,
            Box::new(|n| {
                format!(
                    "SELECT {}1{};",
                    rep("CASE 1 WHEN 2 THEN 3 ELSE ", n),
                    rep(" END", n)
                )
            }),
        ),
        (
            "and",
            1000,
            Box::new(|n| format!("SELECT {};", join("1", " AND ", n))),
        ),
        (
            "or",
            1000,
            Box::new(|n| format!("SELECT {};", join("1", " OR ", n))),
        ),
        (
            "concat",
            1000,
            Box::new(|n| format!("SELECT {};", join("'a'", " || ", n))),
        ),
        (
            "eq",
            1000,
            Box::new(|n| format!("SELECT {};", join("1", " = ", n))),
        ),
        (
            "in",
            499,
            Box::new(|n| format!("SELECT {}1{};", rep("1 IN (", n), rep(")", n))),
        ),
        (
            "insub",
            41,
            Box::new(|n| format!("SELECT 1 IN {}(1){};", rep("(SELECT 1 IN ", n), rep(")", n))),
        ),
        (
            "exists",
            43,
            Box::new(|n| format!("SELECT {}1{};", rep("EXISTS(SELECT ", n), rep(")", n))),
        ),
        (
            "parenplus",
            999,
            Box::new(|n| format!("SELECT {}1{};", rep("(", n), rep("+1)", n))),
        ),
        (
            "rplus",
            831,
            Box::new(|n| format!("SELECT {}1{};", rep("1+(", n), rep(")", n))),
        ),
        (
            "parenmix",
            831,
            Box::new(|n| format!("SELECT {}1{};", rep("(1+", n), rep(")", n))),
        ),
        (
            "cast",
            999,
            Box::new(|n| format!("SELECT {}1{};", rep("CAST(", n), rep(" AS INT)", n))),
        ),
        (
            "collate",
            999,
            Box::new(|n| format!("SELECT 'a'{};", rep(" COLLATE nocase", n))),
        ),
        (
            "between",
            999,
            Box::new(|n| format!("SELECT {}1;", rep("1 BETWEEN 0 AND ", n))),
        ),
        (
            "colplus",
            1000,
            Box::new(|n| format!("SELECT {} FROM t;", join("a", "+", n))),
        ),
        (
            "where",
            1000,
            Box::new(|n| format!("SELECT a FROM t WHERE {};", join("a", "+", n))),
        ),
        (
            "union",
            500,
            Box::new(|n| format!("{};", join("SELECT 1", " UNION ", n))),
        ),
        (
            "unionall",
            500,
            Box::new(|n| format!("{};", join("SELECT 1", " UNION ALL ", n))),
        ),
        (
            "subqplus",
            30,
            Box::new(|n| format!("SELECT {}1{};", rep("(SELECT 1+", n), rep(")", n))),
        ),
        (
            "insertplus",
            1000,
            Box::new(|n| {
                format!(
                    "INSERT INTO t VALUES({},1);\nSELECT a FROM t WHERE rowid=2;",
                    join("1", "+", n)
                )
            }),
        ),
        (
            "updplus",
            1000,
            Box::new(|n| format!("UPDATE t SET a={};\nSELECT a FROM t;", join("1", "+", n))),
        ),
        (
            "genplus",
            1000,
            Box::new(|n| {
                format!(
                    "CREATE TABLE g(x, y AS ({}));\nINSERT INTO g(x) VALUES(1);\nSELECT y FROM g;",
                    join("x", "+", n)
                )
            }),
        ),
        (
            "trig",
            999,
            Box::new(|n| {
                format!(
                    "CREATE TABLE u(x);\nCREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO u VALUES({});END;\nINSERT INTO t VALUES(1,1);\nSELECT * FROM u;",
                    join("new.a", "+", n)
                )
            }),
        ),
        (
            "isnull",
            5000,
            Box::new(|n| format!("SELECT 1{};", rep(" ISNULL", n))),
        ),
    ]
}

/// sqlite3's outcome: `Err(first error message)` or `Ok(last output line)`.
fn sqlite(script: &str) -> Result<String, String> {
    let mut child = Command::new("sqlite3")
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{SETUP}{script}\n").as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    if let Some(line) = err.lines().next() {
        let msg = line
            .split_once("near line ")
            .map_or(line, |(_, r)| r.split_once(": ").map_or(r, |(_, m)| m));
        return Err(msg.to_string());
    }
    let out = String::from_utf8_lossy(&o.stdout);
    Ok(out.lines().last().unwrap_or("").to_string())
}

fn message(e: &Error) -> String {
    match e {
        Error::Error(m) | Error::ErrorAt(m, _) | Error::Parse(m) | Error::ParseAt(m, _) => {
            m.clone()
        }
        other => other.to_string(),
    }
}

/// graphite's outcome, run on a fresh 2 MiB thread.
fn graphite(script: &str) -> Result<String, String> {
    let script = format!("{SETUP}{script}");
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let mut c = Connection::open_memory().unwrap();
            let mut last = String::new();
            for stmt in script.split(";\n").map(str::trim).filter(|s| !s.is_empty()) {
                let stmt = stmt.trim_end_matches(';');
                if stmt.starts_with("SELECT") {
                    let r = c.query(stmt).map_err(|e| message(&e))?;
                    if let Some(v) = r.rows.last().and_then(|row| row.first()) {
                        last = match v {
                            Value::Integer(i) => i.to_string(),
                            Value::Text(t) => t.to_string(),
                            Value::Null => String::new(),
                            other => format!("{other:?}"),
                        };
                    }
                } else {
                    c.execute(stmt).map_err(|e| message(&e))?;
                }
            }
            Ok(last)
        })
        .unwrap()
        .join()
        .expect("graphite thread panicked")
}

#[test]
fn deep_shapes_match_sqlite_limits() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    // Shapes whose one-past-the-limit form an optimized build rejects for its
    // native-stack budget while still parsing, before reaching SQLite's own
    // limit: each nesting level is a whole SELECT (`subqfrom`) or a function
    // call / CAST / IN / CASE frame chain of about 2 KiB.
    const PREEMPTED: &[&str] = &["subqfrom", "abs", "cast", "in", "caseelse"];
    let mut budget_errors = Vec::new();
    let mut preempted = Vec::new();
    for (name, limit, make) in shapes() {
        for n in [limit, limit + 1] {
            let script = make(n);
            let want = sqlite(&script);
            let got = graphite(&script);
            match (&want, &got) {
                (Ok(_), Err(m)) if m == NATIVE => budget_errors.push(format!("{name}({n})")),
                (Err(_), Err(m)) if m == NATIVE => preempted.push(name),
                _ => assert_eq!(got, want, "{name}({n})"),
            }
        }
    }
    // An unoptimized build's frames are several times larger, so it may run
    // out of budget on any shape before SQLite's (later) limit check fires.
    if !cfg!(debug_assertions) {
        for name in &preempted {
            assert!(
                PREEMPTED.contains(name),
                "{name}: native-stack budget reached instead of SQLite's error"
            );
        }
    }
    // Every shape at its limit succeeds in SQLite. Report which ran out of the
    // native-stack budget instead (expected for unoptimized builds and for
    // the heaviest shapes).
    eprintln!("native-stack budget reached for: {budget_errors:?}");
}
