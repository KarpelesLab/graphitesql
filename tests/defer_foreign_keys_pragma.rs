//! `PRAGMA defer_foreign_keys=ON` makes every foreign-key constraint behave as
//! `DEFERRABLE INITIALLY DEFERRED` for the current transaction: violations are
//! checked at COMMIT, not immediately, so a child row may be inserted before its
//! parent as long as the parent exists by commit time. SQLite resets the flag at
//! each COMMIT/ROLLBACK, so it must be re-enabled per transaction. graphite
//! previously ignored the pragma (always echoed 0, enforced immediately).
//!
//! Byte-verified against sqlite3 3.50.4.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};

fn setup() -> Connection {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE p(id INTEGER PRIMARY KEY);
         CREATE TABLE ch(x REFERENCES p);",
    )
    .unwrap();
    c
}

fn flag(c: &Connection) -> i64 {
    match &c.query("PRAGMA defer_foreign_keys").unwrap().rows[0][0] {
        Value::Integer(n) => *n,
        v => panic!("not integer: {v:?}"),
    }
}

#[test]
fn deferred_child_before_parent_commits() {
    let mut c = setup();
    c.execute_batch(
        "BEGIN;
         PRAGMA defer_foreign_keys=ON;
         INSERT INTO ch VALUES(1);
         INSERT INTO p VALUES(1);
         COMMIT;",
    )
    .unwrap();
    assert_eq!(
        c.query("SELECT x FROM ch").unwrap().rows[0][0],
        Value::Integer(1)
    );
}

#[test]
fn unrepaired_violation_faults_at_commit() {
    let mut c = setup();
    c.execute_batch("BEGIN; PRAGMA defer_foreign_keys=ON; INSERT INTO ch VALUES(1);")
        .unwrap();
    let e = c.execute("COMMIT").unwrap_err().to_string();
    assert!(e.contains("FOREIGN KEY constraint failed"), "got: {e}");
}

#[test]
fn flag_resets_after_commit_and_rollback() {
    let mut c = setup();
    assert_eq!(flag(&c), 0);
    c.execute_batch(
        "BEGIN; PRAGMA defer_foreign_keys=ON; INSERT INTO ch VALUES(1); INSERT INTO p VALUES(1); COMMIT;",
    )
    .unwrap();
    assert_eq!(flag(&c), 0, "cleared after COMMIT");

    c.execute_batch("BEGIN; PRAGMA defer_foreign_keys=ON; ROLLBACK;")
        .unwrap();
    assert_eq!(flag(&c), 0, "cleared after ROLLBACK");
}

#[test]
fn flag_does_not_leak_into_next_transaction() {
    let mut c = setup();
    c.execute_batch("BEGIN; PRAGMA defer_foreign_keys=ON; INSERT INTO ch VALUES(1); ROLLBACK;")
        .unwrap();
    // The next transaction has the default (immediate) enforcement again.
    let e = c
        .execute_batch("BEGIN; INSERT INTO ch VALUES(2);")
        .unwrap_err()
        .to_string();
    assert!(e.contains("FOREIGN KEY constraint failed"), "got: {e}");
}

#[test]
fn immediate_enforcement_without_the_pragma() {
    let mut c = setup();
    let e = c
        .execute_batch("BEGIN; INSERT INTO ch VALUES(1);")
        .unwrap_err()
        .to_string();
    assert!(e.contains("FOREIGN KEY constraint failed"), "got: {e}");
}

/// Run `stmts` (one per line) through the `sqlite3` CLI: the 1-based
/// indexes of the statements that failed and the final `SELECT`'s output.
/// `None` without a `sqlite3` binary.
fn sqlite3_outcome(stmts: &[&str], dump: &str) -> Option<(Vec<usize>, String)> {
    use std::io::Write;
    let mut script = stmts.join("\n");
    script.push('\n');
    script.push_str(dump);
    script.push('\n');
    let mut child = std::process::Command::new("sqlite3")
        .arg(":memory:")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    let failed = err
        .lines()
        .filter_map(|l| {
            l.split("near line ")
                .nth(1)?
                .split(':')
                .next()?
                .parse()
                .ok()
        })
        .collect();
    Some((failed, String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// `PRAGMA defer_foreign_keys = 0` zeroes the deferred-violation counters
/// (`db->nDeferredCons`, `db->nDeferredImmCons`): the violations standing
/// then no longer fail the COMMIT, while later ones still do. Differential
/// against the `sqlite3` CLI.
#[test]
fn clearing_defer_flag_forgives_standing_violations_like_sqlite() {
    let schema = [
        "PRAGMA foreign_keys=ON;",
        "CREATE TABLE p(a PRIMARY KEY);",
        "CREATE TABLE c(x REFERENCES p DEFERRABLE INITIALLY DEFERRED, y REFERENCES p);",
    ];
    let scripts: [&[&str]; 5] = [
        &[
            "BEGIN;",
            "INSERT INTO c VALUES(1, NULL);",
            "PRAGMA defer_foreign_keys=0;",
            "COMMIT;",
        ],
        &[
            "BEGIN;",
            "PRAGMA defer_foreign_keys=1;",
            "INSERT INTO c VALUES(NULL, 2);",
            "INSERT INTO c VALUES(3, 3);",
            "PRAGMA defer_foreign_keys=0;",
            "COMMIT;",
        ],
        &[
            "BEGIN;",
            "INSERT INTO c VALUES(4, NULL);",
            "PRAGMA defer_foreign_keys=0;",
            "INSERT INTO c VALUES(5, NULL);",
            "COMMIT;",
            "ROLLBACK;",
        ],
        &[
            "BEGIN;",
            "INSERT INTO c VALUES(6, NULL);",
            "PRAGMA defer_foreign_keys=0;",
            "INSERT INTO c VALUES(6, NULL);",
            "COMMIT;",
            "DELETE FROM c WHERE x = 6;",
            "COMMIT;",
        ],
        &[
            "SAVEPOINT s;",
            "INSERT INTO c VALUES(7, NULL);",
            "PRAGMA defer_foreign_keys=0;",
            "RELEASE s;",
            "BEGIN;",
            "INSERT INTO c VALUES(7, NULL);",
            "COMMIT;",
            "ROLLBACK;",
        ],
    ];
    let dump = "SELECT quote(x), quote(y) FROM c ORDER BY rowid;";
    for script in scripts {
        let stmts: Vec<&str> = schema.iter().chain(script.iter()).copied().collect();
        let mut c = Connection::open_memory().unwrap();
        let mut failed = Vec::new();
        for (i, s) in stmts.iter().enumerate() {
            if c.execute_batch(s).is_err() {
                failed.push(i + 1);
            }
        }
        let rows: String = c
            .query(dump)
            .unwrap()
            .rows
            .iter()
            .map(|r| {
                let f: Vec<String> = r
                    .iter()
                    .map(|v| match v {
                        Value::Text(t) => t.to_string(),
                        v => panic!("{v:?}"),
                    })
                    .collect();
                format!("{}\n", f.join("|"))
            })
            .collect();
        let Some(want) = sqlite3_outcome(&stmts, dump) else {
            eprintln!("sqlite3 not found: oracle half skipped");
            return;
        };
        assert_eq!((failed, rows), want, "{script:?}");
    }
}
