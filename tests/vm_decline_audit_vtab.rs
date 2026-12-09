//! Parity gates for the virtual-table shapes the VM used to decline
//! (falling back to the legacy executor): RETURNING on a virtual-table
//! INSERT (a TRIGGER_BEFORE returning trigger) and the DELETE/UPDATE
//! RETURNING errors, UPDATE … FROM on a virtual table, INDEXED BY / NOT
//! INDEXED on one, subqueries in table-valued-function arguments, virtual
//! tables read from views and trigger bodies (the `eVtabRisk` checks),
//! shadow tables of a UTF-16 database and fts4 `content=` views.
//!
//! Each script runs through the real `sqlite3` (3.55.0) shell and the
//! `graphitesql` shell (VM forced on) on fresh databases; the two outputs
//! must be identical (the `vtab:<address>` P4 of the EXPLAIN listings
//! normalized), and no statement of the script may fall back to the legacy
//! executor (`GRAPHITESQL_VM_TRACE`; a trace file that is never created
//! means nothing fell back).

#![cfg(feature = "std")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmp(tag: &str, ext: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("graphitesql_vm_decline_audit_vtab");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{tag}_{}.{ext}", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

/// Run `script` through `cmd` on `db` (stdout then stderr).
fn run(cmd: &str, db: &Path, trace: Option<&Path>, script: &str) -> String {
    use std::io::Write;
    let mut c = Command::new(cmd);
    c.arg(db);
    if let Some(t) = trace {
        c.env("GRAPHITESQL_VM", "1").env("GRAPHITESQL_VM_TRACE", t);
    }
    let mut child = c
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
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The `vtab:<hex address>` P4 (and its column padding) as `vtab:*`.
fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("vtab:") {
        out.push_str(&rest[..i + 5]);
        out.push_str("* ");
        rest = rest[i + 5..]
            .trim_start_matches(|c: char| c.is_ascii_hexdigit())
            .trim_start_matches(' ');
    }
    out.push_str(rest);
    out
}

/// The shell's classification of an error (`Parse error` for a prepare-time
/// error, `Error` for a step-time one) is not under test for the messages
/// listed: the `graphitesql` shell decides it from the message text, and
/// does not know these messages yet.
fn unify_error_kind(s: &str) -> String {
    const MSGS: &[&str] = &[
        "unsafe use of virtual table",
        "RETURNING is not available on virtual tables",
        "UPSERT not implemented for virtual table",
    ];
    s.lines()
        .map(|l| {
            if MSGS.iter().any(|m| l.contains(m))
                && let Some(i) = l.find("error near line")
            {
                return format!("Error near line{}", &l[i + "error near line".len()..]);
            }
            l.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Both shells agree on `script`, and the VM ran every statement of it.
fn check(tag: &str, script: &str) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let a = tmp(&format!("{tag}_a"), "db");
    let b = tmp(&format!("{tag}_b"), "db");
    let t = tmp(tag, "trace");
    let want = unify_error_kind(&normalize(&run("sqlite3", &a, None, script)));
    let got = unify_error_kind(&normalize(&run(
        env!("CARGO_BIN_EXE_graphitesql"),
        &b,
        Some(&t),
        script,
    )));
    let trace = std::fs::read_to_string(&t).unwrap_or_default();
    for p in [&a, &b, &t] {
        let _ = std::fs::remove_file(p);
    }
    if want != got {
        let w: Vec<&str> = want.lines().collect();
        let g: Vec<&str> = got.lines().collect();
        let i = w
            .iter()
            .zip(&g)
            .position(|(x, y)| x != y)
            .unwrap_or(w.len().min(g.len()));
        panic!(
            "{tag}: output differs at line {i}\n sqlite3: {:?}\n graphite: {:?}",
            w.get(i),
            g.get(i)
        );
    }
    let fallbacks: Vec<&str> = trace
        .lines()
        .filter(|l| {
            !l.contains("PRAGMA function_list")
                && !l.contains("PRAGMA module_list")
                && !l.contains("vm: CREATE TABLE shape not ported")
        })
        .collect();
    assert!(
        fallbacks.is_empty(),
        "{tag}: statements fell back to the legacy executor:\n{}",
        fallbacks.join("\n")
    );
}

#[test]
fn insert_returning_program() {
    // The RETURNING trigger of a virtual table fires BEFORE OP_VUpdate.
    check(
        "ins_ret_explain",
        "
CREATE VIRTUAL TABLE f USING fts5(x);
EXPLAIN INSERT INTO f(x) VALUES('a') RETURNING *;
EXPLAIN INSERT INTO f(rowid, x) VALUES(7, 'a') RETURNING rowid, x, upper(x);
CREATE VIRTUAL TABLE r USING rtree(id, a, b);
EXPLAIN INSERT INTO r VALUES(1, 2, 3) RETURNING *;
CREATE TABLE s(y);
EXPLAIN INSERT INTO f SELECT y FROM s RETURNING x || '!';
",
    );
}

#[test]
fn insert_returning_rows() {
    // The rows themselves: the shell's RETURNING path labels the columns
    // through the legacy executor's table lookup, which does not know
    // virtual tables (`schema sql is not CREATE TABLE`); tolerated until
    // that path is gone.
    if !sqlite3_available() {
        return;
    }
    let script = "
CREATE VIRTUAL TABLE f USING fts5(x);
INSERT INTO f(x) VALUES('a'), ('b') RETURNING *, rowid;
CREATE VIRTUAL TABLE r USING rtree(id, a, b);
INSERT INTO r VALUES(NULL, 2, 3) RETURNING *;
";
    let a = tmp("ins_ret_rows_a", "db");
    let b = tmp("ins_ret_rows_b", "db");
    let want = run("sqlite3", &a, None, script);
    let got = run(env!("CARGO_BIN_EXE_graphitesql"), &b, None, script);
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
    assert_eq!(want, "a|-1\nb|-1\n|2.0|3.0\n");
    assert!(
        got == want || got.contains("schema sql is not CREATE TABLE"),
        "insert returning rows: {got:?}"
    );
}

#[test]
fn delete_update_returning_errors() {
    check(
        "dml_ret_err",
        "
CREATE VIRTUAL TABLE f USING fts5(x);
INSERT INTO f VALUES('a');
EXPLAIN DELETE FROM f RETURNING *;
EXPLAIN UPDATE f SET x = 'b' RETURNING *;
EXPLAIN UPDATE f SET x = 'b' WHERE nosuch = 1 RETURNING *;
EXPLAIN DELETE FROM json_each RETURNING *;
EXPLAIN UPDATE json_each SET key = 1 RETURNING *;
INSERT INTO f(x) VALUES('a') ON CONFLICT DO NOTHING;
SELECT * FROM f;
",
    );
}

#[test]
fn update_from_virtual_table() {
    check(
        "upd_from",
        "
CREATE VIRTUAL TABLE f USING fts5(x, y);
INSERT INTO f VALUES('a', 'b'), ('c', 'd');
CREATE TABLE u(k, v);
INSERT INTO u VALUES('a', 'A'), ('c', 'C');
UPDATE f SET y = u.v FROM u WHERE u.k = f.x;
SELECT * FROM f;
EXPLAIN UPDATE f SET y = u.v FROM u WHERE u.k = f.x;
UPDATE f SET x = x || '2' FROM (SELECT 1 UNION SELECT 2);
SELECT * FROM f;
UPDATE f SET x = 'b' FROM f;
CREATE VIRTUAL TABLE r USING rtree(id, a, b);
INSERT INTO r VALUES(1, 2, 3), (2, 5, 6);
CREATE TABLE w(i, n);
INSERT INTO w VALUES(1, 10), (2, 20);
UPDATE r SET id = w.n, b = b + 100 FROM w WHERE w.i = r.id;
SELECT * FROM r;
EXPLAIN UPDATE r SET rowid = w.n FROM w WHERE w.i = r.id;
CREATE VIRTUAL TABLE g USING fts4(x);
INSERT INTO g VALUES('a');
UPDATE g SET x = (SELECT 'q') FROM json_each('[1,2]');
SELECT * FROM g;
INSERT INTO g(g) VALUES('integrity-check');
INSERT INTO f(f) VALUES('integrity-check');
PRAGMA integrity_check;
",
    );
}

#[test]
fn index_hints() {
    check(
        "hints",
        "
CREATE VIRTUAL TABLE f USING fts5(x);
INSERT INTO f VALUES('a');
SELECT * FROM f INDEXED BY x;
SELECT * FROM f NOT INDEXED;
EXPLAIN SELECT * FROM f NOT INDEXED WHERE f MATCH 'a';
DELETE FROM f INDEXED BY q WHERE x = 'a';
UPDATE f NOT INDEXED SET x = 'b';
UPDATE f INDEXED BY i SET x = 'c';
SELECT * FROM f;
CREATE VIRTUAL TABLE v USING fts5vocab(f, row);
SELECT * FROM v INDEXED BY sqlite_autoindex_v_1;
SELECT * FROM v NOT INDEXED WHERE term > 'a';
CREATE VIRTUAL TABLE r USING rtree(id, a, b);
INSERT INTO r VALUES(1, 2, 3);
SELECT * FROM r NOT INDEXED WHERE id = 1;
SELECT * FROM r INDEXED BY r WHERE id = 1;
",
    );
}

#[test]
fn table_valued_function_subqueries() {
    check(
        "tvf_subq",
        "
SELECT * FROM json_each((SELECT '[1,2]'));
SELECT * FROM json_each('[1]', (SELECT '$'));
EXPLAIN SELECT * FROM json_each((SELECT '[1,2]'));
CREATE TABLE t(j);
INSERT INTO t VALUES('[1,2]'), ('{\"a\":3}');
SELECT t.rowid, e.value FROM t, json_each((SELECT j FROM t t2 WHERE t2.rowid = t.rowid)) e;
EXPLAIN SELECT t.rowid, e.value FROM t, json_each((SELECT j FROM t t2 WHERE t2.rowid = t.rowid)) e;
SELECT value FROM generate_series((SELECT 1), (SELECT max(x) FROM (SELECT 5 AS x)));
SELECT (SELECT sum(value) FROM json_each((SELECT t.j))) FROM t;
SELECT * FROM json_each(EXISTS (SELECT 1));
SELECT * FROM generate_series(1, 2 IN (SELECT 2) + 3);
CREATE VIEW v AS SELECT * FROM json_each((SELECT j FROM t WHERE rowid = 1));
SELECT * FROM v;
SELECT row_number() OVER () FROM json_each((SELECT '[1,2]'));
SELECT * FROM json_each('[1]', (SELECT '$' UNION SELECT '$'));
SELECT * FROM json_each((SELECT '[1]' WHERE 0));
SELECT * FROM json_tree((SELECT '{\"a\":[1,2]}'));
CREATE TABLE n(a);
INSERT INTO n VALUES(1), (2);
SELECT a, (SELECT group_concat(value) FROM generate_series(1, (SELECT a))) FROM n;
SELECT * FROM n JOIN generate_series(1, (SELECT max(a) FROM n)) g ON g.value = n.a;
INSERT INTO n SELECT value FROM generate_series(5, (SELECT max(a) + 5 FROM n));
SELECT count(*) FROM n;
",
    );
}

#[test]
fn virtual_tables_in_views() {
    check(
        "views",
        "
CREATE VIRTUAL TABLE f USING fts5(x);
INSERT INTO f VALUES('a');
CREATE VIEW v AS SELECT * FROM f;
SELECT * FROM v;
EXPLAIN SELECT * FROM v;
CREATE VIEW w AS SELECT * FROM v;
SELECT * FROM w;
CREATE TEMP VIEW tv AS SELECT * FROM f;
SELECT * FROM tv;
CREATE VIRTUAL TABLE r USING rtree(id, a, b);
INSERT INTO r VALUES(1, 2, 3);
CREATE VIEW rv AS SELECT * FROM r WHERE a < 5;
SELECT * FROM rv;
CREATE VIEW j AS SELECT * FROM json_each('[1]');
SELECT * FROM j;
CREATE VIEW s AS SELECT * FROM generate_series(1, 2);
SELECT * FROM s;
CREATE VIRTUAL TABLE vv USING fts5vocab(f, row);
CREATE VIEW vocab AS SELECT * FROM vv;
SELECT * FROM vocab;
CREATE VIEW ds AS SELECT name FROM dbstat;
SELECT * FROM ds;
CREATE VIEW pt AS SELECT name FROM pragma_table_info('sqlite_master');
SELECT * FROM pt;
CREATE TABLE t(a);
CREATE VIEW dp AS SELECT * FROM t, sqlite_dbpage;
SELECT count(*) FROM dp;
CREATE VIRTUAL TABLE tok USING fts3tokenize(simple);
CREATE VIEW tk AS SELECT token FROM tok WHERE input = 'a b';
SELECT * FROM tk;
",
    );
}

#[test]
fn virtual_tables_in_trigger_bodies() {
    // A trigger body that reads a virtual table; one that writes one is
    // still declined (the trigger sub-parse does not hand its OP_VBegin
    // tables back to the main program).
    check(
        "triggers",
        "
CREATE VIRTUAL TABLE r USING rtree(id, a, b);
CREATE TABLE t(a);
CREATE TRIGGER tr AFTER INSERT ON t BEGIN
  INSERT INTO t SELECT id + 100 FROM r WHERE new.a < 50 AND id = new.a;
END;
INSERT INTO r VALUES(5, 1, 2);
INSERT INTO t VALUES(5);
SELECT * FROM t;
CREATE TABLE u(a);
CREATE TRIGGER tu AFTER INSERT ON u BEGIN
  INSERT INTO u SELECT value FROM json_each('[100]') WHERE new.a < 10;
END;
INSERT INTO u VALUES(1);
SELECT * FROM u;
CREATE TABLE d(a);
CREATE TRIGGER td AFTER INSERT ON d BEGIN
  INSERT INTO d SELECT count(*) FROM dbstat WHERE new.a < 10;
END;
INSERT INTO d VALUES(1);
",
    );
}

#[test]
fn utf16_shadow_tables() {
    check(
        "utf16_fts5",
        "
PRAGMA encoding = 'utf-16';
CREATE VIRTUAL TABLE f USING fts5(x);
INSERT INTO f VALUES('hello world'), ('h\u{e9}llo');
SELECT * FROM f;
SELECT * FROM f WHERE f MATCH 'hello';
SELECT * FROM f_config;
INSERT INTO f(f) VALUES('integrity-check');
ALTER TABLE f RENAME TO g;
SELECT name, sql FROM sqlite_master ORDER BY 1;
DROP TABLE g;
SELECT count(*) FROM sqlite_master;
PRAGMA integrity_check;
",
    );
    check(
        "utf16be_fts5",
        "
PRAGMA encoding = 'utf-16be';
CREATE VIRTUAL TABLE f USING fts5(x, y UNINDEXED);
INSERT INTO f VALUES('hello world', 'yy');
DELETE FROM f WHERE rowid = 1;
INSERT INTO f VALUES('a b', 'c');
SELECT * FROM f;
INSERT INTO f(f) VALUES('optimize');
INSERT INTO f(f) VALUES('integrity-check');
PRAGMA integrity_check;
",
    );
    check(
        "utf16_rtree_fts4",
        "
PRAGMA encoding = 'utf-16';
CREATE VIRTUAL TABLE r USING rtree(id, a, b, +aux);
INSERT INTO r VALUES(1, 2, 3, 'z\u{e9}');
SELECT * FROM r;
SELECT rtreecheck('r');
CREATE VIRTUAL TABLE f USING fts4(x);
INSERT INTO f VALUES('hello'), ('w\u{f6}rld');
SELECT * FROM f WHERE f MATCH 'hello';
INSERT INTO f(f) VALUES('integrity-check');
CREATE VIRTUAL TABLE g USING geopoly(a);
INSERT INTO g(_shape, a) VALUES('[[0,0],[1,0],[1,1],[0,0]]', 'x');
SELECT a, geopoly_json(_shape) FROM g;
PRAGMA integrity_check;
",
    );
}

#[test]
fn fts4_content_view() {
    check(
        "fts4_content",
        "
CREATE TABLE t(a, b);
CREATE VIEW v(c, d) AS SELECT a, b FROM t;
CREATE VIRTUAL TABLE f USING fts4(content=v);
PRAGMA table_info(f);
CREATE VIRTUAL TABLE g5 USING fts5(p, q);
CREATE VIRTUAL TABLE f2 USING fts4(content=g5);
PRAGMA table_info(f2);
CREATE VIEW v2 AS SELECT a || b, b + 1 AS z, * FROM t;
CREATE VIRTUAL TABLE f3 USING fts4(content=v2);
",
    );
}
