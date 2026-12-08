//! A database whose header text-encoding field is still 0 must open.
//!
//! sqlite3 leaves the encoding field (offset 56) at 0 until the first schema
//! write, so a file whose only write was a header pragma such as
//! `PRAGMA user_version=N` has encoding 0. `sqlite3InitOne` treats 0 as UTF-8;
//! graphitesql used to reject such files as corrupt ("invalid text encoding 0").

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn sqlite3(db: &std::path::Path, sql: &str) -> String {
    let out = Command::new("sqlite3").arg(db).arg(sql).output().unwrap();
    assert!(out.status.success(), "sqlite3 failed: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn opens_a_file_whose_only_write_was_a_header_pragma() {
    if !sqlite3_available() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("gsql_enc0_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("enc0.db");
    let _ = std::fs::remove_file(&db);
    sqlite3(&db, "PRAGMA user_version=7; PRAGMA application_id=42;");
    let bytes = std::fs::read(&db).unwrap();
    assert_eq!(
        &bytes[56..60],
        &[0, 0, 0, 0],
        "sqlite3 left the encoding unset"
    );

    {
        let mut c = Connection::open(db.to_str().unwrap()).unwrap();
        let r = c.query("PRAGMA user_version").unwrap();
        assert_eq!(r.rows[0][0], Value::Integer(7));
        let r = c.query("PRAGMA encoding").unwrap();
        assert_eq!(r.rows[0][0], Value::Text("UTF-8".into()));
        c.execute("CREATE TABLE t(a, b)").unwrap();
        c.execute("INSERT INTO t VALUES (1, 'x'), (2, 'y')")
            .unwrap();
    }

    assert_eq!(sqlite3(&db, "PRAGMA integrity_check"), "ok\n");
    assert_eq!(sqlite3(&db, "SELECT a, b FROM t ORDER BY a"), "1|x\n2|y\n");
    assert_eq!(
        sqlite3(&db, "PRAGMA user_version; PRAGMA application_id;"),
        "7\n42\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
