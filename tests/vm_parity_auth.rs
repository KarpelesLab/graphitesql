//! VM-auth parity: on the SQLite-port VM the code generator itself makes the
//! authorizer callbacks (auth.c), at the points SQLite's does. For every
//! statement of the corpus the callback sequence — action, arguments,
//! database and trigger/view context, in order — must equal what the real
//! `sqlite3` 3.55.0 shell prints under `.auth on`, and the statement must
//! succeed or fail as it does there.
//!
//! The `SQLITE_DENY` / `SQLITE_IGNORE` answers (which the shell cannot give)
//! are checked against SQLite's documented and C-code behavior below.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::cell::RefCell;
use std::io::Write;
use std::process::{Command, Stdio};
use std::rc::Rc;

const ACTIONS: [&str; 34] = [
    "",
    "CREATE_INDEX",
    "CREATE_TABLE",
    "CREATE_TEMP_INDEX",
    "CREATE_TEMP_TABLE",
    "CREATE_TEMP_TRIGGER",
    "CREATE_TEMP_VIEW",
    "CREATE_TRIGGER",
    "CREATE_VIEW",
    "DELETE",
    "DROP_INDEX",
    "DROP_TABLE",
    "DROP_TEMP_INDEX",
    "DROP_TEMP_TABLE",
    "DROP_TEMP_TRIGGER",
    "DROP_TEMP_VIEW",
    "DROP_TRIGGER",
    "DROP_VIEW",
    "INSERT",
    "PRAGMA",
    "READ",
    "SELECT",
    "TRANSACTION",
    "UPDATE",
    "ATTACH",
    "DETACH",
    "ALTER_TABLE",
    "REINDEX",
    "ANALYZE",
    "CREATE_VTABLE",
    "DROP_VTABLE",
    "FUNCTION",
    "SAVEPOINT",
    "RECURSIVE",
];

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

/// What one statement did: its authorizer calls, then `ERROR` if it failed.
type Outcome = Vec<String>;

/// The oracle's outcome of each of `stmts`, run after `setup` with the
/// shell's authorizer on.
fn oracle(setup: &[&str], stmts: &[&str]) -> Vec<Outcome> {
    let mut script = String::new();
    for s in setup {
        script.push_str(s);
        script.push('\n');
    }
    script.push_str(".auth on\n");
    for s in stmts {
        script.push_str(".print ---\n");
        script.push_str(s);
        script.push('\n');
    }
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("stdbuf -oL sqlite3 :memory: 2>&1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    // (stderr is not buffered like stdout: an error message may come
    // before the statement's callbacks; it goes last.)
    let mut res: Vec<(Outcome, bool)> = Vec::new();
    for l in text.lines() {
        if l == "---" {
            res.push((Vec::new(), false));
            continue;
        }
        let Some((cur, err)) = res.last_mut() else {
            assert!(!l.contains("error"), "setup failed: {l}");
            continue;
        };
        if let Some(a) = l.strip_prefix("authorizer: ") {
            cur.push(a.trim_end_matches(" -> OK").to_string());
        } else if l.contains("rror near line ") {
            *err = true;
        }
    }
    let res: Vec<Outcome> = res
        .into_iter()
        .map(|(mut o, err)| {
            if err {
                o.push("ERROR".into());
            }
            o
        })
        .collect();
    assert_eq!(res.len(), stmts.len(), "oracle output:\n{text}");
    res
}

fn returns_rows(sql: &str) -> bool {
    let up = sql.trim_start().to_ascii_uppercase();
    let w = up
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("");
    match w {
        "SELECT" | "VALUES" | "EXPLAIN" => true,
        "PRAGMA" => !sql.contains('='),
        "WITH" => !["DELETE", "INSERT", "UPDATE", "REPLACE"]
            .iter()
            .any(|k| up.contains(k)),
        _ => false,
    }
}

/// graphitesql's outcome of each of `stmts`, on the VM.
fn ours(setup: &[&str], stmts: &[&str]) -> Vec<Outcome> {
    let mut c = Connection::open_memory().unwrap();
    for s in setup {
        let r = if returns_rows(s) {
            c.query(s).map(|_| ())
        } else {
            c.execute(s).map(|_| ())
        };
        r.unwrap_or_else(|e| panic!("setup {s}: {e}"));
    }
    let log: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let l = log.clone();
    c.set_authorizer(move |op, a1, a2, a3, a4| {
        let q = |s: Option<&str>| match s {
            Some(s) => format!("'{s}'"),
            None => "NULL".into(),
        };
        l.borrow_mut().push(format!(
            "{} {} {} {} {}",
            ACTIONS[op as usize],
            q(a1),
            q(a2),
            q(a3),
            q(a4)
        ));
        0
    });
    let mut res = Vec::new();
    for s in stmts {
        log.borrow_mut().clear();
        let r = if returns_rows(s) {
            c.query(s).map(|_| ())
        } else {
            c.execute(s).map(|_| ())
        };
        let mut o = log.borrow().clone();
        if r.is_err() {
            o.push("ERROR".into());
        }
        res.push(o);
    }
    res
}

/// Compare the oracle's and graphitesql's outcomes of `stmts`.
fn check(setup: &[&str], stmts: &[&str]) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let want = oracle(setup, stmts);
    let got = ours(setup, stmts);
    let mut bad = Vec::new();
    for ((s, w), g) in stmts.iter().zip(&want).zip(&got) {
        if w != g {
            bad.push(format!("{s}\n  want: {w:#?}\n  got:  {g:#?}"));
        }
    }
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE t(a INTEGER PRIMARY KEY, b, c);",
    "CREATE TABLE u(x, y);",
    "CREATE INDEX ub ON u(y);",
    "CREATE VIEW v AS SELECT a, b FROM t WHERE c > 0;",
    "CREATE VIEW vu AS SELECT x FROM u UNION SELECT b FROM t;",
    "CREATE TABLE p(id INTEGER PRIMARY KEY, name TEXT UNIQUE);",
    "CREATE TABLE ch(id INTEGER PRIMARY KEY, pid REFERENCES p(id), note DEFAULT 'X');",
    "CREATE TABLE log(m);",
    "CREATE TRIGGER tr_ins AFTER INSERT ON u BEGIN INSERT INTO log VALUES(new.x); END;",
    "CREATE TRIGGER tr_upd AFTER UPDATE OF y ON u WHEN new.y > 0 BEGIN UPDATE log SET m = old.x WHERE m = new.y; END;",
    "CREATE TRIGGER tr_del BEFORE DELETE ON u BEGIN DELETE FROM log WHERE m = old.x; SELECT count(*) FROM t; END;",
];

#[test]
fn selects() {
    check(
        SCHEMA,
        &[
            "SELECT 1;",
            "SELECT * FROM t;",
            "SELECT a, b FROM t WHERE c = 1 ORDER BY b;",
            "SELECT count(*) FROM t;",
            "SELECT t.* FROM t, u;",
            "SELECT * FROM v;",
            "SELECT * FROM vu;",
            "SELECT b FROM v WHERE a IN (SELECT x FROM u UNION SELECT 1);",
            "SELECT (SELECT max(y) FROM u WHERE x = t.a), abs(b) FROM t;",
            "SELECT x FROM u EXCEPT SELECT a FROM t INTERSECT SELECT 2;",
            "SELECT * FROM (SELECT a, b FROM t) AS s WHERE s.a > 1;",
            "SELECT * FROM (SELECT a FROM t LIMIT 2) AS s, u WHERE s.a = u.x;",
            "WITH w AS (SELECT b FROM t) SELECT * FROM w;",
            "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n < 5) SELECT n FROM c;",
            "SELECT x, count(*) FROM u GROUP BY x HAVING count(*) > 1;",
            "SELECT * FROM t LEFT JOIN u ON u.x = t.a;",
            "SELECT * FROM t JOIN u USING (rowid);",
            "SELECT rowid, oid, _rowid_ FROM u;",
            "SELECT EXISTS (SELECT 1 FROM u WHERE x = 1);",
            "SELECT * FROM t WHERE b IN (1, 2, 3);",
            "SELECT * FROM t NATURAL JOIN t AS t2;",
            "SELECT * FROM json_each('[1,2]');",
            "SELECT sum(a) OVER (ORDER BY b) FROM t;",
            "SELECT DISTINCT b FROM t ORDER BY 1;",
            "VALUES (1, 2), (3, 4);",
            "SELECT * FROM main.t;",
            "SELECT nosuch FROM t;",
            "SELECT * FROM sqlite_schema;",
            "SELECT * FROM t WHERE a = 1 AND b = (SELECT 1);",
            "SELECT max(a), min(a) FROM t;",
        ],
    );
}

#[test]
fn dml() {
    check(
        SCHEMA,
        &[
            "INSERT INTO t VALUES(1, 2, 3);",
            "INSERT INTO t(b) VALUES(abs(-2));",
            "INSERT INTO u SELECT a, b FROM t;",
            "INSERT INTO log SELECT * FROM log;",
            "INSERT INTO u DEFAULT VALUES;",
            "INSERT INTO ch(pid) VALUES(1);",
            "INSERT INTO p VALUES(1, 'a') ON CONFLICT(name) DO UPDATE SET id = excluded.id + 1;",
            "INSERT INTO t VALUES(2, 3, 4) RETURNING a, b * 2;",
            "REPLACE INTO p VALUES(1, 'b');",
            "UPDATE t SET b = c + 1 WHERE a = 1;",
            "UPDATE t SET b = 1, c = 2;",
            "UPDATE u SET y = 3 WHERE x = 1;",
            "UPDATE u SET x = 2;",
            "UPDATE t SET b = u.y FROM u WHERE u.x = t.a;",
            "UPDATE t SET (b, c) = (SELECT x, y FROM u LIMIT 1);",
            "DELETE FROM log;",
            "DELETE FROM t WHERE a > (SELECT count(*) FROM u);",
            "DELETE FROM u WHERE x = 1;",
            "DELETE FROM p;",
            "WITH w AS (SELECT 1 AS k) DELETE FROM t WHERE a IN (SELECT k FROM w);",
        ],
    );
}

#[test]
fn foreign_keys() {
    let mut setup = SCHEMA.to_vec();
    setup.push("PRAGMA foreign_keys = ON;");
    check(
        &setup,
        &[
            "INSERT INTO p VALUES(5, 'q');",
            "INSERT INTO ch(pid) VALUES(5);",
            "DELETE FROM p WHERE id = 5;",
            "UPDATE p SET id = 7;",
        ],
    );
}

#[test]
fn ddl() {
    check(
        SCHEMA,
        &[
            "CREATE TABLE n1(a, b DEFAULT 1 CHECK (b > 0));",
            "CREATE TEMP TABLE tt(a);",
            "CREATE INDEX n1a ON n1(a, b);",
            "CREATE INDEX n1e ON n1(lower(a)) WHERE b > 0;",
            "CREATE VIEW nv AS SELECT * FROM n1;",
            "CREATE TEMP VIEW tv AS SELECT * FROM u;",
            "CREATE TRIGGER ntr AFTER INSERT ON n1 BEGIN SELECT 1; END;",
            "CREATE TEMP TRIGGER ttr AFTER INSERT ON u BEGIN SELECT 1; END;",
            "CREATE TABLE n2 AS SELECT a, b FROM t;",
            "DROP TRIGGER ntr;",
            "DROP TRIGGER ttr;",
            "DROP VIEW nv;",
            "DROP VIEW tv;",
            "DROP INDEX n1a;",
            "DROP TABLE n1;",
            "DROP TABLE tt;",
            "DROP TABLE IF EXISTS nosuch;",
            "ALTER TABLE n2 RENAME TO n3;",
            "ALTER TABLE n3 ADD COLUMN z;",
            "ALTER TABLE n3 RENAME COLUMN z TO w;",
            "ALTER TABLE n3 DROP COLUMN w;",
            "REINDEX ub;",
            "REINDEX u;",
            "ANALYZE u;",
            "CREATE VIRTUAL TABLE vt USING json_each;",
        ],
    );
}

#[test]
fn control() {
    check(
        SCHEMA,
        &[
            "BEGIN;",
            "SAVEPOINT s1;",
            "RELEASE s1;",
            "SAVEPOINT s2;",
            "ROLLBACK TO s2;",
            "COMMIT;",
            "BEGIN IMMEDIATE;",
            "ROLLBACK;",
            "PRAGMA user_version;",
            "PRAGMA user_version = 3;",
            "PRAGMA main.user_version;",
            "PRAGMA table_info(t);",
            "PRAGMA foreign_keys;",
            "PRAGMA integrity_check;",
            "ATTACH ':memory:' AS aux;",
            "CREATE TABLE aux.at(q);",
            "INSERT INTO aux.at VALUES(1);",
            "SELECT * FROM aux.at;",
            "SELECT q FROM at;",
            "PRAGMA aux.user_version;",
            "DETACH aux;",
        ],
    );
}

#[test]
fn temp_and_attached() {
    check(
        &[
            "CREATE TABLE t(a, b);",
            "CREATE TEMP TABLE tt(a, b);",
            "ATTACH ':memory:' AS aux;",
            "CREATE TABLE aux.t(a, b);",
            "CREATE TABLE aux.only(z);",
        ],
        &[
            "SELECT * FROM t;",
            "SELECT * FROM tt;",
            "SELECT * FROM aux.t;",
            "SELECT z FROM only;",
            "SELECT a FROM t, aux.t;",
            "SELECT t.a FROM main.t, aux.only;",
            "INSERT INTO aux.t VALUES(1, 2);",
            "UPDATE aux.t SET a = b;",
            "DELETE FROM tt WHERE a = 1;",
            "CREATE TEMP TRIGGER x AFTER INSERT ON main.t BEGIN SELECT new.a; END;",
            "INSERT INTO t VALUES(1, 2);",
        ],
    );
}

/// Views and triggers: the authorizer callback sequence stays byte-equal.
#[test]
fn views_and_triggers() {
    check(
        &[
            "CREATE TABLE t(a, b);",
            "CREATE TABLE au(x);",
            "CREATE VIEW v1 AS SELECT a + 1 AS a1, b FROM t;",
            "CREATE VIEW v2 AS SELECT a1 FROM v1 WHERE b IS NOT NULL;",
            "CREATE TRIGGER tv INSTEAD OF INSERT ON v1 BEGIN INSERT INTO t VALUES(new.a1, new.b); END;",
            "CREATE TRIGGER ta AFTER INSERT ON t BEGIN INSERT INTO au SELECT new.a WHERE new.b IN (SELECT x FROM au); END;",
        ],
        &[
            "SELECT * FROM v2;",
            "SELECT count(*) FROM v1;",
            "INSERT INTO t VALUES(3, 4);",
            "SELECT a1 FROM v1 UNION ALL SELECT a1 FROM v2;",
        ],
    );
}

/// `SQLITE_IGNORE` and `SQLITE_DENY` answers (auth.c / the code generators).
#[test]
fn deny_and_ignore() {
    let mut c = Connection::open_memory().unwrap();
    for s in [
        "CREATE TABLE t(a, b);",
        "INSERT INTO t VALUES(1, 2), (3, 4);",
        "CREATE TABLE secret(k);",
        "INSERT INTO secret VALUES('x');",
    ] {
        c.execute(s).unwrap();
    }
    let rule: Rc<RefCell<(i32, &'static str, i32)>> = Rc::new(RefCell::new((0, "", 0)));
    let r = rule.clone();
    c.set_authorizer(move |op, a1, a2, _db, _ctx| {
        let (code, name, ans) = *r.borrow();
        if op == code && (a1 == Some(name) || a2 == Some(name)) {
            ans
        } else {
            0
        }
    });
    let set = |code, name, ans| *rule.borrow_mut() = (code, name, ans);
    let rows = |c: &Connection, sql: &str| c.query(sql).map(|r| r.rows);
    // A read answered IGNORE is NULL.
    set(20, "b", 2);
    assert_eq!(
        rows(&c, "SELECT a, b FROM t ORDER BY a").unwrap(),
        vec![
            vec![Value::Integer(1), Value::Null],
            vec![Value::Integer(3), Value::Null]
        ]
    );
    // A read denied: "access to tbl.col is prohibited".
    set(20, "k", 1);
    let e = rows(&c, "SELECT k FROM secret").unwrap_err().to_string();
    assert!(e.contains("access to secret.k is prohibited"), "{e}");
    // A function denied.
    set(31, "abs", 1);
    let e = rows(&c, "SELECT abs(a) FROM t").unwrap_err().to_string();
    assert!(e.contains("not authorized to use function: abs"), "{e}");
    // An INSERT ignored: a silent no-op.
    set(18, "t", 2);
    c.execute("INSERT INTO t VALUES(5, 6)").unwrap();
    // A per-column UPDATE ignored: that column keeps its value.
    set(23, "b", 2);
    c.execute("UPDATE t SET a = a + 10, b = 0").unwrap();
    set(0, "", 0);
    assert_eq!(
        rows(&c, "SELECT a, b FROM t ORDER BY a").unwrap(),
        vec![
            vec![Value::Integer(11), Value::Integer(2)],
            vec![Value::Integer(13), Value::Integer(4)]
        ]
    );
    // DELETE ignored: rows are still deleted (only the truncate
    // optimization is off).
    set(9, "secret", 2);
    c.execute("DELETE FROM secret").unwrap();
    set(0, "", 0);
    assert_eq!(
        rows(&c, "SELECT count(*) FROM secret").unwrap()[0][0],
        Value::Integer(0)
    );
    // DROP TABLE ignored: a silent no-op.
    set(11, "secret", 2);
    c.execute("DROP TABLE secret").unwrap();
    set(0, "", 0);
    assert!(rows(&c, "SELECT * FROM secret").is_ok());
    // A statement denied: "not authorized".
    set(2, "n", 1);
    let e = c.execute("CREATE TABLE n(x)").unwrap_err().to_string();
    assert!(e.ends_with("not authorized"), "{e}");
    // An invalid answer: "authorizer malfunction".
    set(18, "t", 7);
    let e = c
        .execute("INSERT INTO t VALUES(1, 1)")
        .unwrap_err()
        .to_string();
    assert!(e.contains("authorizer malfunction"), "{e}");
    set(20, "a", 7);
    let e = rows(&c, "SELECT a FROM t").unwrap_err().to_string();
    assert!(e.contains("authorizer malfunction"), "{e}");
    // PRAGMA / TRANSACTION ignored: no-ops.
    set(19, "user_version", 2);
    c.execute("PRAGMA user_version = 9").unwrap();
    set(0, "", 0);
    assert_eq!(
        rows(&c, "PRAGMA user_version").unwrap()[0][0],
        Value::Integer(0)
    );
}

// ---------------------------------------------------------------------------
// Re-checked residuals: results and error messages on the VM against the
// oracle (no authorizer).

/// The oracle's output of each statement of `script` (one per line): its
/// rows (`|`-separated) and, if it failed, `ERR <message>`.
fn oracle_rows(script: &[&str]) -> Vec<Vec<String>> {
    let mut text = String::new();
    for s in script {
        text.push_str(".print ---\n");
        text.push_str(s);
        text.push('\n');
    }
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("stdbuf -oL sqlite3 :memory: 2>&1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let mut res: Vec<Vec<String>> = Vec::new();
    for l in String::from_utf8_lossy(&out.stdout).lines() {
        if l == "---" {
            res.push(Vec::new());
        } else if let Some(i) = l.find("rror near line ") {
            let msg = &l[i..];
            let msg = &msg[msg.find(": ").unwrap() + 2..];
            res.last_mut().unwrap().push(format!("ERR {msg}"));
        } else if !l.starts_with("  ") {
            res.last_mut().unwrap().push(l.to_string());
        }
    }
    assert_eq!(res.len(), script.len());
    res
}

fn render(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => r.to_string(),
        Value::Text(t) => t.to_string(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

/// Run `script` on the VM and the oracle; outputs must agree (an error
/// message is compared on its SQLite text).
fn check_rows(script: &[&str]) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let want = oracle_rows(script);
    let mut c = Connection::open_memory().unwrap();
    let mut bad = Vec::new();
    for (s, w) in script.iter().zip(&want) {
        let r = if returns_rows(s) {
            c.query(s).map(|q| {
                q.rows
                    .iter()
                    .map(|r| r.iter().map(render).collect::<Vec<_>>().join("|"))
                    .collect::<Vec<_>>()
            })
        } else {
            c.execute_batch(s).map(|_| Vec::new())
        };
        let ok = match (&r, w.last()) {
            (Err(e), Some(m)) if m.starts_with("ERR ") => e.to_string().ends_with(&m[4..]),
            (Ok(rows), _) => rows == w,
            _ => false,
        };
        if !ok {
            bad.push(format!("{s}\n  want: {w:?}\n  got:  {r:?}"));
        }
    }
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// ALTER TABLE renames in trigger bodies: a qualified `t.old` in a
/// NATURAL / USING `UPDATE ... FROM`, and triggers broken only through a
/// subquery in UPDATE / DELETE / VALUES / WHEN.
#[test]
fn alter_rename_trigger_residuals() {
    check_rows(&[
        "CREATE TABLE t(a, old); CREATE TABLE u(a, x); CREATE TABLE log(v);",
        "CREATE TRIGGER tr AFTER INSERT ON log BEGIN UPDATE u SET x = t.old FROM t NATURAL JOIN u AS u2; END;",
        "CREATE TRIGGER tr2 AFTER INSERT ON log BEGIN UPDATE u SET x = t.old FROM t JOIN log USING (a); END;",
        "ALTER TABLE t RENAME COLUMN old TO new;",
        "SELECT name, sql FROM sqlite_master WHERE type='trigger' ORDER BY name;",
        "ALTER TABLE t RENAME TO t2;",
        "DROP TRIGGER tr2;",
        "ALTER TABLE t RENAME COLUMN old TO new;",
        "ALTER TABLE t RENAME TO t2;",
        "SELECT name, sql FROM sqlite_master WHERE type='trigger' ORDER BY name;",
        "CREATE TABLE p(a, b); CREATE TABLE q(x);",
        "CREATE TRIGGER t1 AFTER INSERT ON log BEGIN UPDATE q SET x = (SELECT b FROM p); END;",
        "ALTER TABLE p RENAME COLUMN b TO c;",
        "SELECT sql FROM sqlite_master WHERE name='t1';",
        "ALTER TABLE p DROP COLUMN c;",
        "CREATE TRIGGER t2 AFTER INSERT ON log BEGIN DELETE FROM q WHERE x IN (SELECT a FROM p); END;",
        "ALTER TABLE p RENAME COLUMN a TO z;",
        "SELECT sql FROM sqlite_master WHERE name='t2';",
        "CREATE TABLE w(p, q);",
        "CREATE TRIGGER t3 AFTER INSERT ON log BEGIN INSERT INTO q VALUES((SELECT q FROM w)); END;",
        "CREATE TRIGGER t4 AFTER INSERT ON log WHEN (SELECT q FROM w) BEGIN SELECT 1; END;",
        "ALTER TABLE w RENAME COLUMN q TO r;",
        "ALTER TABLE w RENAME TO w2;",
        "SELECT name, sql FROM sqlite_master WHERE name IN ('t3','t4') ORDER BY name;",
        "CREATE TABLE k(m);",
        "CREATE TRIGGER t5 AFTER INSERT ON log BEGIN INSERT INTO q VALUES((SELECT nosuch FROM k)); END;",
        "ALTER TABLE k RENAME TO k2;",
        "ALTER TABLE k RENAME COLUMN m TO m2;",
        "DROP TRIGGER t5;",
        "CREATE TRIGGER t6 AFTER INSERT ON log WHEN (SELECT nosuch FROM k) BEGIN SELECT 1; END;",
        "ALTER TABLE k RENAME COLUMN m TO m2;",
        "DROP TRIGGER t6;",
        "CREATE TRIGGER t7 AFTER INSERT ON log BEGIN UPDATE q SET x = 1 WHERE x = (SELECT nosuch FROM k); END;",
        "ALTER TABLE q RENAME TO q2;",
        "DROP TRIGGER t7;",
        "CREATE TRIGGER t8 AFTER INSERT ON log BEGIN DELETE FROM q WHERE x = (SELECT m FROM k); END;",
        "ALTER TABLE k DROP COLUMN m;",
        "ALTER TABLE k ADD COLUMN n;",
        "ALTER TABLE k DROP COLUMN m;",
        "SELECT name FROM sqlite_master ORDER BY 1;",
    ]);
}

/// On doubly-malformed input the "no such column" error comes before the
/// row-arity one, except where SQLite checks the arity first.
#[test]
fn arity_versus_no_such_column() {
    check_rows(&[
        "CREATE TABLE t(a, b); CREATE TABLE s(x, y);",
        "INSERT INTO t VALUES(nope, 1, 2);",
        "INSERT INTO t(a, zz) VALUES(1, 2, 3);",
        "INSERT INTO t(a, b) VALUES(nope, 2, 3);",
        "INSERT INTO t SELECT nope, 1, 2 FROM s;",
        "INSERT INTO t VALUES(1), (nope, 2, 3);",
        "UPDATE t SET (a, b) = (nope, 1, 2);",
        "UPDATE t SET (a, b) = (SELECT nope, 1, 2);",
        "SELECT * FROM t WHERE (a, b) = (nope, 1, 2);",
        "SELECT * FROM t WHERE (a, b) IN (SELECT nope, 1, 2 FROM s);",
        "VALUES(1, 2), (nope);",
        "SELECT nope, 1 UNION SELECT 1;",
        "SELECT 1 UNION SELECT nope, 1;",
    ]);
}

/// Writes to an attached database: unqualified names elsewhere in the
/// statement are looked up TEMP, main, then the attached databases — not in
/// the written database first.
#[test]
fn cross_database_writes_bind_unqualified_names() {
    check_rows(&[
        "CREATE TABLE t(a, b, c); CREATE TABLE s(x); INSERT INTO s VALUES('main-s');",
        "ATTACH ':memory:' AS aux;",
        "CREATE TABLE aux.t(a, b, c); CREATE TABLE aux.s(x); INSERT INTO aux.s VALUES('aux-s');",
        "INSERT INTO aux.t SELECT x, 1, 2 FROM s;",
        "UPDATE aux.t SET b = (SELECT x FROM s) WHERE a IN (SELECT x FROM s);",
        "DELETE FROM aux.t WHERE a NOT IN (SELECT x FROM s);",
        "INSERT INTO aux.t SELECT x, 3, 4 FROM aux.s;",
        "UPDATE aux.t SET c = t.a FROM t WHERE 0;",
        "INSERT INTO t VALUES('m', 0, 0);",
        "UPDATE aux.t AS q SET c = t.a FROM t;",
        "SELECT 'aux', * FROM aux.t;",
        "SELECT 'main', * FROM main.t;",
        "CREATE TABLE aux.u(a, b, c); INSERT INTO aux.u VALUES(1,1,1),(2,2,2);",
        "UPDATE aux.u SET c = t.a FROM t;",
        "SELECT * FROM aux.u;",
        "CREATE TEMP TABLE s(x); INSERT INTO temp.s VALUES('temp-s');",
        "INSERT INTO aux.t SELECT x, 5, 6 FROM s;",
        "SELECT 'aux', * FROM aux.t;",
    ]);
}

/// A DELETE ... RETURNING on a virtual table fails ("DELETE RETURNING is
/// not available on virtual tables") only after the authorizer's DELETE
/// callback and the resolution of the WHERE clause's root node (the walk
/// stops at the first node once the parse has an error: a function's
/// FUNCTION callback and its first argument, a column's READ).
const VTAB_RETURNING: &[&str] = &[
    "DELETE FROM f WHERE x MATCH 'hello' RETURNING x;",
    "DELETE FROM f RETURNING *;",
    "DELETE FROM f WHERE rowid IN (SELECT a FROM t) RETURNING rowid;",
    "DELETE FROM f WHERE x = abs(b) RETURNING rowid;",
    "DELETE FROM f WHERE nosuchcol = 1 RETURNING rowid;",
    "DELETE FROM f WHERE nosuchfn(x) RETURNING rowid;",
    "DELETE FROM f WHERE nosuchfn(nosuchcol) RETURNING rowid;",
    "DELETE FROM f WHERE abs(abs(x)) RETURNING rowid;",
    "DELETE FROM f WHERE f.x RETURNING rowid;",
    "DELETE FROM f WHERE substr(x, 1, 2) RETURNING rowid;",
    "DELETE FROM main.f WHERE 1 RETURNING rowid;",
    "DELETE FROM r WHERE id = 1 RETURNING id, a;",
    "DELETE FROM r WHERE a RETURNING id;",
    "UPDATE f SET x = 'a' WHERE rowid = 1 RETURNING x;",
];

const VTAB_SCHEMA: &[&str] = &[
    "CREATE VIRTUAL TABLE f USING fts5(x);",
    "CREATE VIRTUAL TABLE r USING rtree(id, a, b);",
    "CREATE TABLE t(a, b);",
    "INSERT INTO f VALUES('hello');",
];

#[test]
fn virtual_table_returning() {
    check(VTAB_SCHEMA, VTAB_RETURNING);
}

/// The message each of those statements fails with is SQLite's: the last
/// error raised (`no such function` / `no such column` from the WHERE
/// clause's root replace the RETURNING one).
#[test]
fn virtual_table_returning_messages() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let mut script = String::new();
    for s in VTAB_SCHEMA.iter().chain(VTAB_RETURNING) {
        script.push_str(s);
        script.push('\n');
    }
    let run = |bin: &str| {
        let mut child = Command::new(bin)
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
            .write_all(script.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let want = run("sqlite3");
    assert!(want.contains("no such function: nosuchfn"), "{want}");
    assert_eq!(want, run(env!("CARGO_BIN_EXE_graphitesql")));
}

/// A denied DELETE of a virtual table with RETURNING reports the denial
/// (the last error), as SQLite does.
#[test]
fn virtual_table_returning_denied() {
    let mut c = Connection::open_memory().unwrap();
    for s in VTAB_SCHEMA {
        c.execute(s).unwrap();
    }
    c.set_authorizer(|op, a1, _, _, _| if op == 9 && a1 == Some("f") { 1 } else { 0 });
    let e = c.execute("DELETE FROM f RETURNING x").unwrap_err();
    assert_eq!(e.message(), "not authorized");
    let e = c.execute("DELETE FROM r RETURNING id").unwrap_err();
    assert_eq!(
        e.message(),
        "DELETE RETURNING is not available on virtual tables"
    );
}
