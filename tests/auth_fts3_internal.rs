//! The authorizer calls of FTS3/FTS4's internal statements, differential
//! against the sqlite3 shell (`.auth on` prints every call): the module's
//! cached statements (`fts3SqlStmt`), the content-row lookup, the
//! full-scan and rebuild SELECTs, the shadow-table DDL of xCreate /
//! xDestroy / xRename, the special INSERT commands, a schema change and
//! `.auth off` / `.auth on` (which expire the cached statements), a
//! transaction whose COMMIT flushes the pending terms.
//!
//! The literal expectation of `literal_create_insert_match` is sqlite3
//! 3.55.0's output, so the test means something without the oracle.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn shell(bin: &str, script: &str) -> String {
    let mut child = Command::new(bin)
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run shell");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

const SCRIPTS: &[(&str, &str)] = &[
    (
        "a_fts3",
        r#".auth on
CREATE VIRTUAL TABLE t3 USING fts3(x, y);
INSERT INTO t3 VALUES('alpha beta', 'gamma');
INSERT INTO t3(docid, x, y) VALUES(10, 'beta delta', 'x');
SELECT docid, * FROM t3 WHERE t3 MATCH 'beta' ORDER BY docid;
SELECT offsets(t3), matchinfo(t3) IS NOT NULL FROM t3 WHERE t3 MATCH 'alpha';
SELECT * FROM t3 WHERE docid BETWEEN 1 AND 5;
SELECT * FROM t3 WHERE rowid = 10;
UPDATE t3 SET y = 'zz' WHERE docid = 10;
DELETE FROM t3 WHERE docid = 1;
DROP TABLE t3;
"#,
    ),
    (
        "b_options",
        r#"CREATE TABLE src(a, b);
INSERT INTO src VALUES('one two', 'three'), ('four', 'five six');
.auth on
CREATE VIRTUAL TABLE c USING fts4(content=src, a, b);
INSERT INTO c(c) VALUES('rebuild');
SELECT rowid, * FROM c WHERE c MATCH 'two';
SELECT * FROM c;
CREATE VIRTUAL TABLE n USING fts4(a, matchinfo=fts3, prefix='2,3', order=DESC);
INSERT INTO n VALUES('hello there'), ('help me');
SELECT * FROM n WHERE n MATCH 'hel*';
SELECT * FROM n WHERE n MATCH 'he*';
CREATE VIRTUAL TABLE l USING fts4(a, languageid=lid);
INSERT INTO l(a, lid) VALUES('foo bar', 0), ('foo baz', 1);
SELECT a FROM l WHERE l MATCH 'foo' AND lid=1;
DROP TABLE c; DROP TABLE n; DROP TABLE l;
"#,
    ),
    (
        "c_special",
        r#"CREATE VIRTUAL TABLE s USING fts4(a);
INSERT INTO s VALUES('a b c'); INSERT INTO s VALUES('b c d'); INSERT INTO s VALUES('c d e');
.auth on
INSERT INTO s(s) VALUES('integrity-check');
INSERT INTO s(s) VALUES('merge=2,2');
INSERT INTO s(s) VALUES('automerge=4');
INSERT INTO s VALUES('x y'); INSERT INTO s VALUES('y z');
INSERT INTO s(s) VALUES('optimize');
INSERT INTO s(s) VALUES('rebuild');
SELECT * FROM s WHERE s MATCH 'c';
"#,
    ),
    (
        "d_schema",
        r#".auth on
CREATE VIRTUAL TABLE f USING fts4(a);
INSERT INTO f VALUES('one');
CREATE TABLE other(z);
INSERT INTO f VALUES('two');
SELECT * FROM f WHERE f MATCH 'two';
.auth off
INSERT INTO f VALUES('three');
.auth on
INSERT INTO f VALUES('four');
SELECT * FROM f WHERE f MATCH 'four';
BEGIN;
INSERT INTO f VALUES('five');
INSERT INTO f VALUES('six');
SELECT count(*) FROM f WHERE f MATCH 'six';
DELETE FROM f WHERE rowid = 2;
COMMIT;
ALTER TABLE f RENAME TO g;
INSERT INTO g VALUES('seven');
SELECT * FROM g WHERE g MATCH 'seven';
DROP TABLE g;
"#,
    ),
    (
        // `SELECT optimize(t)` is authorized once (it runs on the write
        // path, which prepares it).
        "d2_optimize",
        r#"CREATE VIRTUAL TABLE t USING fts4(a);
INSERT INTO t VALUES('x y');
.auth on
SELECT optimize(t) FROM t;
SELECT optimize(t) FROM t;
INSERT INTO t VALUES('z');
SELECT optimize(t) FROM t WHERE rowid=1;
"#,
    ),
    (
        "e_contentcols",
        r#"CREATE TABLE src(a, b);
INSERT INTO src VALUES('one two', 'three');
.auth on
CREATE VIRTUAL TABLE c USING fts4(content=src);
INSERT INTO c(c) VALUES('rebuild');
SELECT * FROM c WHERE c MATCH 'one';
INSERT INTO c(docid, a, b) VALUES(2, 'seven', 'eight');
DELETE FROM c WHERE docid = 2;
"#,
    ),
    (
        "f_attach",
        r#"ATTACH ':memory:' AS aux;
.auth on
CREATE VIRTUAL TABLE aux.x USING fts4(a);
INSERT INTO aux.x VALUES('hello aux');
SELECT * FROM aux.x WHERE x MATCH 'hello';
SELECT snippet(x), matchinfo(x, 'pcnalx') IS NOT NULL FROM aux.x WHERE x MATCH 'aux';
DROP TABLE aux.x;
"#,
    ),
    (
        "g_multi",
        r#".auth on
CREATE VIRTUAL TABLE m USING fts4(a, b);
BEGIN;
INSERT INTO m VALUES('a b c', 'd e');
INSERT INTO m VALUES('b c d', 'e f');
INSERT INTO m VALUES('c d e', 'f g');
COMMIT;
INSERT INTO m VALUES('x', 'y'); INSERT INTO m VALUES('x z', 'y'); INSERT INTO m VALUES('q', 'x'); INSERT INTO m VALUES('x x', 'w');
INSERT INTO m VALUES('x', 'y'); INSERT INTO m VALUES('x z', 'y'); INSERT INTO m VALUES('q', 'x'); INSERT INTO m VALUES('x x', 'w');
INSERT INTO m VALUES('x', 'y'); INSERT INTO m VALUES('x z', 'y'); INSERT INTO m VALUES('q', 'x'); INSERT INTO m VALUES('x x', 'w');
INSERT INTO m VALUES('x', 'y'); INSERT INTO m VALUES('x z', 'y'); INSERT INTO m VALUES('q', 'x'); INSERT INTO m VALUES('x x', 'w');
SELECT count(*) FROM m WHERE m MATCH 'x OR c NEAR d';
SELECT rowid FROM m WHERE m MATCH 'b:e' ORDER BY rowid DESC;
SELECT rowid FROM m WHERE rowid > 3 AND m MATCH 'x' LIMIT 2;
UPDATE m SET rowid = 100 WHERE rowid = 1;
INSERT OR REPLACE INTO m(rowid, a, b) VALUES(2, 'r', 's');
INSERT INTO m(m) VALUES('integrity-check');
"#,
    ),
];

#[test]
fn matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not found: oracle half skipped");
        return;
    }
    for (name, script) in SCRIPTS {
        let got = shell(env!("CARGO_BIN_EXE_graphitesql"), script);
        let want = shell("sqlite3", script);
        for (i, (g, w)) in got.lines().zip(want.lines()).enumerate() {
            assert_eq!(g, w, "{name}: line {}", i + 1);
        }
        assert_eq!(got, want, "{name}");
    }
}

const LITERAL: &[&str] = &[
    "authorizer: CREATE_VTABLE 'f' 'fts4' 'main' NULL -> OK",
    "authorizer: CREATE_TABLE 'f_content' NULL 'main' NULL -> OK",
    "authorizer: CREATE_TABLE 'f_segments' NULL 'main' NULL -> OK",
    "authorizer: CREATE_TABLE 'f_segdir' NULL 'main' NULL -> OK",
    "authorizer: CREATE_INDEX 'sqlite_autoindex_f_segdir_1' 'f_segdir' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'level' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'idx' 'main' NULL -> OK",
    "authorizer: CREATE_TABLE 'f_docsize' NULL 'main' NULL -> OK",
    "authorizer: CREATE_TABLE 'f_stat' NULL 'main' NULL -> OK",
    "authorizer: PRAGMA 'page_size' NULL 'main' NULL -> OK",
    "authorizer: INSERT 'f' NULL 'main' NULL -> OK",
    "authorizer: DELETE 'f_segdir' NULL 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'level' 'main' NULL -> OK",
    "authorizer: INSERT 'f_content' NULL 'main' NULL -> OK",
    "authorizer: INSERT 'f_docsize' NULL 'main' NULL -> OK",
    "authorizer: SELECT NULL NULL NULL NULL -> OK",
    "authorizer: READ 'f_stat' 'value' 'main' NULL -> OK",
    "authorizer: READ 'f_stat' 'id' 'main' NULL -> OK",
    "authorizer: INSERT 'f_stat' NULL 'main' NULL -> OK",
    "authorizer: SELECT NULL NULL NULL NULL -> OK",
    "authorizer: FUNCTION NULL 'max' NULL NULL -> OK",
    "authorizer: READ 'f_segdir' 'idx' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'level' 'main' NULL -> OK",
    "authorizer: SELECT NULL NULL NULL NULL -> OK",
    "authorizer: SELECT NULL NULL NULL NULL -> OK",
    "authorizer: FUNCTION NULL 'max' NULL NULL -> OK",
    "authorizer: READ 'f_segdir' 'idx' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'level' 'main' NULL -> OK",
    "authorizer: SELECT NULL NULL NULL NULL -> OK",
    "authorizer: SELECT NULL NULL NULL NULL -> OK",
    "authorizer: FUNCTION NULL 'coalesce' NULL NULL -> OK",
    "authorizer: FUNCTION NULL 'max' NULL NULL -> OK",
    "authorizer: READ 'f_segments' 'blockid' 'main' NULL -> OK",
    "authorizer: SELECT NULL NULL NULL NULL -> OK",
    "authorizer: READ 'f_segments' '' 'main' NULL -> OK",
    "authorizer: INSERT 'f_segdir' NULL 'main' NULL -> OK",
    "authorizer: SELECT NULL NULL NULL NULL -> OK",
    "authorizer: READ 'f_segdir' 'level' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'idx' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'end_block' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'level' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'level' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'idx' 'main' NULL -> OK",
    "authorizer: SELECT NULL NULL NULL NULL -> OK",
    "authorizer: READ 'f' 'a' 'main' NULL -> OK",
    "authorizer: FUNCTION NULL 'match' NULL NULL -> OK",
    "authorizer: READ 'f' 'f' 'main' NULL -> OK",
    "authorizer: SELECT NULL NULL NULL NULL -> OK",
    "authorizer: READ 'f_segdir' 'idx' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'start_block' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'leaves_end_block' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'end_block' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'root' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'level' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'level' 'main' NULL -> OK",
    "authorizer: READ 'f_segdir' 'idx' 'main' NULL -> OK",
    "authorizer: SELECT NULL NULL NULL NULL -> OK",
    "authorizer: READ 'f_content' 'docid' 'main' NULL -> OK",
    "authorizer: READ 'f_content' 'c0a' 'main' NULL -> OK",
    "authorizer: READ 'f_content' 'docid' 'main' NULL -> OK",
    "x y",
];

#[test]
fn literal_create_insert_match() {
    let got = shell(
        env!("CARGO_BIN_EXE_graphitesql"),
        ".auth on\nCREATE VIRTUAL TABLE f USING fts4(a);\n\
         INSERT INTO f VALUES('x y');\nSELECT * FROM f WHERE f MATCH 'x';\n",
    );
    let got: Vec<&str> = got
        .lines()
        .filter(|l| !l.contains("sqlite_master"))
        .collect();
    assert_eq!(got, LITERAL);
}

/// The outcome of `sql` on `c`: its rows (`|`-joined), or the message of
/// its error.
fn outcome(c: &mut graphitesql::Connection, sql: &str) -> String {
    let r = if sql.starts_with("SELECT") && !sql.contains("optimize(") {
        c.query(sql)
    } else if sql.starts_with("ALTER") {
        c.execute(sql).map(|_| graphitesql::QueryResult::default())
    } else {
        c.execute_returning(sql, &graphitesql::Params::default())
    };
    match r {
        Ok(r) => r
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|v| match v {
                        graphitesql::Value::Text(t) => t.to_string(),
                        v => format!("{v:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect::<Vec<_>>()
            .join(","),
        Err(graphitesql::Error::Error(m) | graphitesql::Error::ErrorAt(m, _)) => m,
        Err(e) => e.to_string(),
    }
}

/// A denied internal statement fails fts3's operation with its result code
/// alone, as in SQLite 3.55 (tests/capi/api_diff.c checks the same against
/// the library); a failed commit drops the pending terms.
#[test]
fn denied_internal_statement_fails_the_operation() {
    let run = |deny: (i32, &'static str), sqls: &[&str]| -> Vec<String> {
        let mut c = graphitesql::Connection::open_memory().unwrap();
        c.execute("CREATE VIRTUAL TABLE f USING fts4(a)").unwrap();
        c.execute("INSERT INTO f VALUES('x y')").unwrap();
        c.execute("INSERT INTO f VALUES('y z')").unwrap();
        c.set_authorizer(move |code, a1, a2, _db, _ctx| {
            i32::from(code == deny.0 && (a1 == Some(deny.1) || a2 == Some(deny.1)))
        });
        sqls.iter().map(|s| outcome(&mut c, s)).collect()
    };
    assert_eq!(
        run(
            (20, "f_segdir"),
            &[
                "SELECT * FROM f WHERE f MATCH 'y'",
                "INSERT INTO f VALUES('w')",
                "SELECT * FROM f",
                "SELECT optimize(f) FROM f LIMIT 1",
                "INSERT INTO f(f) VALUES('rebuild')",
                "ALTER TABLE f RENAME TO g",
                "SELECT count(*) FROM g",
            ]
        ),
        [
            "authorization denied",
            "authorization denied",
            "x y,y z",
            "authorization denied",
            "authorization denied",
            "",
            "Integer(2)"
        ]
    );
    // A refused function is the SQLITE_ERROR of its prepare.
    assert_eq!(
        run(
            (31, "max"),
            &[
                "INSERT INTO f VALUES('w')",
                "SELECT * FROM f WHERE f MATCH 'y'"
            ]
        ),
        ["SQL logic error", "x y,y z"]
    );
    assert_eq!(
        run((26, "f_segdir"), &["ALTER TABLE f RENAME TO g"]),
        ["authorization denied"]
    );
    assert_eq!(
        run((32, "fts3"), &["SELECT optimize(f) FROM f LIMIT 1"]),
        ["authorization denied"]
    );
}

/// The shell output of `script`, the same as the `sqlite3` shell's.
fn check(script: &str) -> String {
    let got = shell(env!("CARGO_BIN_EXE_graphitesql"), script);
    if sqlite3_available() {
        let want = shell("sqlite3", script);
        for (i, (g, w)) in got.lines().zip(want.lines()).enumerate() {
            assert_eq!(g, w, "line {}", i + 1);
        }
        assert_eq!(got, want);
    }
    got
}

/// The table connects again (after a rename, a failed DDL statement) when
/// the next statement is prepared: xConnect's `PRAGMA page_size` is
/// prepared among the outer statement's authorizer calls; a failed
/// statement of the table leaves it connected.
#[test]
fn connect_time_statements() {
    check(
        r#"CREATE VIRTUAL TABLE f USING fts4(a, b);
INSERT INTO f VALUES('x y','z');
.auth on
ALTER TABLE f RENAME TO g;
SELECT '--- after rename';
SELECT * FROM g WHERE g MATCH 'x';
SELECT * FROM g WHERE g MATCH 'x';
INSERT INTO g VALUES('p q','r');
SELECT '--- failed DDL';
CREATE VIRTUAL TABLE h USING nosuchmod(a);
INSERT INTO g VALUES('s t','u');
SELECT '--- failed statement';
INSERT INTO g(g) VALUES('nosuchcmd');
SELECT * FROM g WHERE g MATCH 'x';
INSERT INTO g(docid, a) VALUES(1, 'dup');
SELECT count(*) FROM g;
"#,
    );
}
