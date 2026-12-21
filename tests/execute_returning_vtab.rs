//! `Connection::execute_returning` of an INSERT / UPDATE / DELETE …
//! RETURNING on a virtual table returns the rows the `sqlite3` CLI prints
//! for the same statements.

#![cfg(feature = "std")]

use graphitesql::{Connection, Params, Value};
use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_355() -> bool {
    let Ok(out) = Command::new("sqlite3").arg("--version").output() else {
        return false;
    };
    let v = String::from_utf8_lossy(&out.stdout);
    let mut it = v
        .split_whitespace()
        .next()
        .unwrap_or("")
        .split('.')
        .map(|p| p.parse::<u32>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0)) >= (3, 55)
}

fn render(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => format!("{r:?}"),
        Value::Text(t) => t.to_string(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

/// Run `stmts` through `execute_returning`, rendering the rows (and an
/// error as the shell prints a statement's).
fn run_gsql(setup: &[&str], stmts: &[&str]) -> String {
    let mut c = Connection::open_memory().unwrap();
    for s in setup {
        c.execute(s).unwrap();
    }
    let mut got = String::new();
    for s in stmts {
        match c.execute_returning(s, &Params::default()) {
            Ok(r) => {
                for row in &r.rows {
                    let cells: Vec<String> = row.iter().map(render).collect();
                    got.push_str(&cells.join("|"));
                    got.push('\n');
                }
            }
            Err(e) => {
                let m = e.to_string();
                let m = m.strip_prefix("error: ").unwrap_or(&m).to_string();
                got.push_str(&format!("error: {m}\n"));
            }
        }
    }
    got
}

fn run_sqlite3(setup: &[&str], stmts: &[&str]) -> String {
    let mut got = String::new();
    // One shell per statement: the CLI stops a command-line script at
    // its first error.
    let script: String = setup.iter().map(|s| format!("{s};\n")).collect();
    let mut done: Vec<&str> = Vec::new();
    for s in stmts {
        let mut sc = script.clone();
        for d in &done {
            sc.push_str(&format!("{d};\n"));
        }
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
            .write_all(format!("{sc}.print ---\n{s};\n").as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let tail = stdout.split_once("---\n").map_or("", |x| x.1).to_string();
        got.push_str(&tail);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if let Some(m) = stderr.lines().next() {
            let m = m.rsplit_once(": ").map_or(m, |x| x.1);
            got.push_str(&format!("error: {m}\n"));
        } else {
            done.push(s);
        }
    }
    got
}

/// SQLite codes INSERT … RETURNING on a virtual table and rejects UPDATE /
/// DELETE … RETURNING on one ("… RETURNING is not available on virtual
/// tables").
#[test]
fn returning_on_virtual_tables() {
    let setup = [
        "CREATE VIRTUAL TABLE f USING fts5(a, b)",
        "INSERT INTO f(rowid, a, b) VALUES(10, 'x y', 'z')",
        "CREATE VIRTUAL TABLE r USING rtree(id, x0, x1)",
        "INSERT INTO r VALUES(1, 0, 5)",
        "CREATE VIRTUAL TABLE g USING fts4(a)",
        "CREATE VIRTUAL TABLE gs USING geopoly(a)",
    ];
    let stmts = [
        "INSERT INTO f(rowid, a, b) VALUES(11, 'p', 'q') RETURNING rowid, a, b",
        "INSERT INTO f(a, b) SELECT b, a FROM f RETURNING a, b",
        "UPDATE f SET b = b || '!' WHERE rowid = 10 RETURNING rowid, b",
        "DELETE FROM f WHERE rowid = 11 RETURNING a, b",
        "INSERT INTO r VALUES(2, 1, 3) RETURNING id, x0, x1",
        "INSERT INTO r(id, x0, x1) VALUES(3, 1, 2), (4, 2, 8) RETURNING *, id * 10",
        "UPDATE r SET x1 = 9 WHERE id = 1 RETURNING *",
        "DELETE FROM r WHERE id = 2 RETURNING id",
        "INSERT INTO g(docid, a) VALUES(5, 'hello world') RETURNING docid, a, rowid",
        "INSERT INTO g(a) VALUES('more') RETURNING a",
        "INSERT INTO gs(_shape, a) VALUES('[[0,0],[1,0],[1,1],[0,0]]', 'tri') RETURNING rowid, a",
    ];
    let got = run_gsql(&setup, &stmts);
    if !sqlite3_355() {
        eprintln!("sqlite3 3.55+ not available; skipping the oracle comparison");
        return;
    }
    assert_eq!(got, run_sqlite3(&setup, &stmts));
}
