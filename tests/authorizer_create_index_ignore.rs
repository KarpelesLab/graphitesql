//! `SQLITE_IGNORE` from the authorizer while CREATE INDEX resolves its
//! terms: the ignored column read or function call becomes NULL in the
//! index SQLite builds (`pExpr->op = TK_NULL`), the arguments of an ignored
//! call are not resolved, and the stored SQL is the statement's — so
//! `PRAGMA integrity_check` (here run by the `sqlite3` 3.55 oracle on the
//! file graphitesql wrote) reports the rows the index lacks. The expected
//! output is the oracle's on the file the C library writes for the same
//! program (`sqlite3_set_authorizer` + `sqlite3_exec`), and the expected
//! authorizer calls are the C library's.

#![cfg(feature = "std")]

use graphitesql::Connection;
use graphitesql::exec::auth_action as act;
use std::cell::RefCell;
use std::process::Command;
use std::rc::Rc;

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

#[test]
fn ignored_reads_and_functions_build_null_index_terms() {
    let dir = std::env::temp_dir().join(format!("gsql-auth-ci-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.db");
    let path = path.to_str().unwrap();
    let log = Rc::new(RefCell::new(Vec::new()));
    {
        let mut c = Connection::create(path).unwrap();
        c.execute_batch("CREATE TABLE t(a,b,c); INSERT INTO t VALUES(1,2,3),(4,-5,6);")
            .unwrap();
        let l = Rc::clone(&log);
        c.set_authorizer(move |action, a1, a2, _, _| {
            if action == act::READ && a2 == Some("b") {
                l.borrow_mut().push(format!("READ {}.b", a1.unwrap_or("")));
                return 2;
            }
            if action == act::FUNCTION && a2 == Some("abs") {
                l.borrow_mut().push(String::from("FUNCTION abs"));
                return 2;
            }
            0
        });
        for sql in [
            "CREATE INDEX i1 ON t(b)",
            "CREATE INDEX i2 ON t(a, b+1)",
            "CREATE INDEX i3 ON t(a) WHERE b>0",
            "CREATE INDEX i4 ON t(abs(a))",
            "CREATE INDEX i5 ON t(c) WHERE abs(b)>0",
        ] {
            c.execute(sql).unwrap();
        }
    }
    assert_eq!(
        *log.borrow(),
        [
            "READ t.b",
            "READ t.b",
            "READ t.b",
            "FUNCTION abs",
            "FUNCTION abs"
        ]
    );
    if !sqlite3_355() {
        eprintln!("sqlite3 3.55+ not available; skipping the oracle check");
        return;
    }
    let out = Command::new("sqlite3")
        .arg(path)
        .arg(
            "SELECT name, sql FROM sqlite_schema; PRAGMA integrity_check;
             SELECT b FROM t INDEXED BY i1 WHERE b IS NULL;
             SELECT count(*) FROM t INDEXED BY i3 WHERE b>0;",
        )
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "t|CREATE TABLE t(a,b,c)
i1|CREATE INDEX i1 ON t(b)
i2|CREATE INDEX i2 ON t(a, b+1)
i3|CREATE INDEX i3 ON t(a) WHERE b>0
i4|CREATE INDEX i4 ON t(abs(a))
i5|CREATE INDEX i5 ON t(c) WHERE abs(b)>0
row 1 missing from index i5
row 1 missing from index i4
row 1 missing from index i3
row 1 missing from index i2
row 1 missing from index i1
row 2 missing from index i5
row 2 missing from index i4
row 2 missing from index i2
row 2 missing from index i1
wrong # of entries in index i5
wrong # of entries in index i3


0
"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
