//! SQLite 3.55 `PRAGMA integrity_check` / `quick_check` findings, compared with
//! the sqlite3 CLI on a database the oracle itself corrupts (via
//! `writable_schema`):
//!
//! * a WITHOUT ROWID table whose rows are out of PRIMARY KEY order (its key
//!   collation is switched from NOCASE to BINARY) reports `row not in PRIMARY
//!   KEY order for <t>` — new in 3.55, and from `quick_check` too;
//! * a partial index holding surplus entries (its predicate is narrowed)
//!   reports `wrong # of entries in index <i>` from `integrity_check` only;
//! * a table-name argument restricts the check to that table, and the column
//!   is named after the pragma.
//!
//! Skipped when sqlite3 is not installed.

#![cfg(feature = "std")]

use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn stdout(bin: &str, db: &str, sql: &str) -> String {
    let o = Command::new(bin).arg(db).arg(sql).output().unwrap();
    String::from_utf8_lossy(&o.stdout).trim_end().to_string()
}

#[test]
fn integrity_findings_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let dir = std::env::temp_dir().join(format!("gsql-ic355-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("c.db");
    let db = db.to_str().unwrap();
    let _ = std::fs::remove_file(db);
    stdout(
        "sqlite3",
        db,
        "CREATE TABLE w(k TEXT COLLATE NOCASE PRIMARY KEY, v) WITHOUT ROWID; \
         INSERT INTO w VALUES('a',1),('B',2),('c',3),('D',4); \
         CREATE TABLE p(x, y); CREATE INDEX px ON p(x) WHERE y>0; \
         INSERT INTO p VALUES(1,1),(2,-1),(3,1),(4,5);",
    );
    // The CLI runs in defensive mode by default; lift it to rewrite the schema.
    let mut child = Command::new("sqlite3")
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            b".dbconfig defensive off\nPRAGMA writable_schema=ON;\n\
              UPDATE sqlite_schema SET sql='CREATE TABLE w(k TEXT PRIMARY KEY, v) WITHOUT ROWID' WHERE name='w';\n\
              UPDATE sqlite_schema SET sql='CREATE INDEX px ON p(x) WHERE y>1' WHERE name='px';\n",
        )
        .unwrap();
    child.wait().unwrap();

    let g = env!("CARGO_BIN_EXE_graphitesql");
    for q in [
        "PRAGMA integrity_check",
        "PRAGMA quick_check",
        "PRAGMA integrity_check(w)",
        "PRAGMA quick_check('w')",
        "PRAGMA integrity_check(p)",
        "PRAGMA quick_check(p)",
        "PRAGMA integrity_check(1)",
    ] {
        assert_eq!(stdout("sqlite3", db, q), stdout(g, db, q), "for {q}");
    }
    // The result column is named after the pragma.
    let c = graphitesql::Connection::open(db).unwrap();
    for name in ["integrity_check", "quick_check"] {
        let r = c.query(&format!("PRAGMA {name}(p)")).unwrap();
        assert_eq!(r.columns, [name]);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
