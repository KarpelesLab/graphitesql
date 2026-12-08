//! Parity gate for the SQLite-port VM (`src/vm`): `EXPLAIN` of every statement
//! in the corpus must be byte-identical to the real `sqlite3` (3.55.0) engine
//! listing — same opcodes, operands, P4 rendering and comments.
//!
//! The oracle runs with `.explain off` in list mode, which prints the raw
//! eight-column `EXPLAIN` rows (`addr|opcode|p1|p2|p3|p4|p5|comment`, NULL as
//! an empty field). Graphite opens the same database file, so root pages and
//! the schema cookie agree.
//!
//! Statements the VM does not compile yet are not in the corpus: the corpus
//! is the list of shapes that run on the VM.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

/// The schema every corpus statement runs against.
const SCHEMA: &str = "\
create table t(a integer primary key, b, c text);
create index tb on t(b);
create table u(x int, y real, z);
create table w(p text not null, q int unique, r blob, s numeric default 7);
create index wpq on w(p, q);
";

/// The statements whose bytecode must match.
const CORPUS: &[&str] = &[
    // constant SELECTs
    "select 1",
    "select 1+2, -5, null, x'01', 'a'||'b'",
    "select 1.5, -2.5, 1e3, 0x10, 99999999999999999999",
    "select -9223372036854775808, 9223372036854775807, 2147483648, -2147483648",
    "select true, false, not 1, ~5, +3, -(1+2)",
    "select 1 < 2, 1 = 2, 1 is 2, 1 is not null, null is null",
    "select ?, :a, ?5, ?",
    "select case when 1 then 'a' else 'b' end",
    "select case 3 when 1 then 'a' when 3 then 'c' end",
    "select cast(1 as text), 'x' collate nocase",
    "select 1 and 0, 1 or 0, 2 between 1 and 3",
    // full scans
    "select * from u",
    "select x from u where y > 2.5 and z = 'q'",
    "select x, z from u where x = 3",
    "select z from u where 5 < x",
    "select * from w",
    "select s from w",
    "select x from u where x is null",
    "select x from u where y is not null",
    "select x from u where not (x = 1)",
    "select x from u where 1",
    "select x from u where 0",
    "select x from u where x > y",
    // rowid seeks / ranges
    "select b,c from t where a=5",
    "select * from t where a > 5",
    "select * from t where a >= 5 and a < 10",
    "select c from t where a <= 7",
    "select c from t where rowid = 3",
    "select a from t where a = ?",
    // index seeks / ranges
    "select c from t where b = 7",
    "select a from t where b = 7",
    "select a,c from t where b>3 and b<10",
    "select c from t where b >= 'x'",
    "select b from t",
    "select r from w where p = 'k'",
    "select r from w where p = 'k' and q = 3",
    "select r from w where q = 3",
    "select q from w where p > 'a'",
    "select r from w where p = 'k' and q > 2",
    "select x from u where x is null and 1 is not null",
    // INSERT
    "insert into t values(1,2,'x')",
    "insert into t values(null,2,'x')",
    "insert into t(b,c) values(5,'q')",
    "insert into t(c,a) values('q', ?)",
    "insert into u values(1,2,'x')",
    "insert into u(z) values(3)",
    "insert into u default values",
    "insert into w values('a', 1, x'00', 3)",
    "insert into w(p) values('a')",
    "insert into w(q, p) values(2, 'b')",
    // DELETE
    "delete from t where a = 5",
    "delete from u where x > 3",
    "delete from t",
    "delete from u",
    "delete from w where q = 4",
    "delete from w where p = 'z'",
    "delete from t where b > 1 and c < 'm'",
    "delete from t where a > 10",
    // UPDATE
    "update t set c='y' where a=5",
    "update u set x = x + 1 where z = 'q'",
    "update t set b = 9 where c = 'z'",
    // Not yet: "update w set q = q + 1 where p = 'a'" (two-pass UPDATE with
    // an ephemeral rowid table; the VM declines and the legacy engine runs it).
    "update w set r = null",
    "update w set p = 'n' where q = 1",
    "update t set c = b where b > 3",
];

fn tmpdb(tag: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-explain-{}-{tag}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&p);
    p
}

fn oracle(db: &std::path::Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".explain off")
        .arg("-list")
        .arg(db)
        .arg(format!("EXPLAIN {sql}"))
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

fn graphite(db: &std::path::Path, sql: &str) -> String {
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let r = match conn.query(&format!("EXPLAIN {sql}")) {
        Ok(r) => r,
        Err(e) => return format!("error: {e}"),
    };
    let field = |v: &Value| match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => r.to_string(),
        Value::Text(t) => String::from_utf8_lossy(t.as_bytes()).into_owned(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    };
    // The CLI shows control characters as `^X`.
    let caret = |s: String| {
        s.chars()
            .flat_map(|c| {
                if (c as u32) < 0x20 && c != '\n' && c != '\t' {
                    vec!['^', char::from(c as u8 + 0x40)]
                } else {
                    vec![c]
                }
            })
            .collect::<String>()
    };
    r.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| caret(field(v)))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn explain_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb("corpus");
    let st = Command::new("sqlite3")
        .arg(&db)
        .arg(SCHEMA)
        .status()
        .unwrap();
    assert!(st.success());
    let mut failures = Vec::new();
    for sql in CORPUS {
        let want = oracle(&db, sql);
        let got = graphite(&db, sql);
        if want != got {
            failures.push(format!(
                "--- {sql}\n=== sqlite3:\n{want}\n=== graphite:\n{got}\n"
            ));
        }
    }
    let _ = std::fs::remove_file(&db);
    assert!(
        failures.is_empty(),
        "{} of {} statements differ:\n{}",
        failures.len(),
        CORPUS.len(),
        failures.join("\n")
    );
}
