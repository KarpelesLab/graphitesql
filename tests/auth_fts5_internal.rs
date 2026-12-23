//! The authorizer calls FTS5's internal statements make (the statements
//! the C module prepares on its shadow tables, each the first time and
//! again when it expired), differential against the `sqlite3` shell's
//! `.auth on` output. Without a 3.55 `sqlite3` only the literal checks run.

#![cfg(all(feature = "std", feature = "fts5"))]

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

#[test]
fn create_insert_select() {
    let got = check(
        r#".auth on
CREATE VIRTUAL TABLE f USING fts5(a, b);
SELECT '--- ins';
INSERT INTO f VALUES('x y','z');
SELECT '--- drop';
DROP TABLE f;
"#,
    );
    assert!(
        got.contains("authorizer: INSERT 'f_idx' NULL 'main' NULL -> OK")
            || got.contains("_idx' 'pgno'"),
        "{got}"
    );
}

#[test]
fn dml_after_create() {
    let got = check(
        r#"CREATE VIRTUAL TABLE f USING fts5(a, b);
.auth on
INSERT INTO f VALUES('hello world', 'x');
SELECT '---';
INSERT INTO f VALUES('second', 'y');
SELECT '--- select';
SELECT * FROM f WHERE f MATCH 'hello';
SELECT '--- delete';
DELETE FROM f WHERE rowid=1;
SELECT '--- update';
UPDATE f SET a='zz' WHERE rowid=2;
"#,
    );
    assert!(
        got.contains("authorizer: INSERT 'f_idx' NULL 'main' NULL -> OK")
            || got.contains("_idx' 'pgno'"),
        "{got}"
    );
}

#[test]
fn queries_commands() {
    let got = check(
        r#"CREATE VIRTUAL TABLE f USING fts5(a, b);
INSERT INTO f VALUES('hello world','x');
INSERT INTO f VALUES('second','y');
.auth on
SELECT '--- scan';
SELECT * FROM f;
SELECT * FROM f ORDER BY rowid DESC;
SELECT * FROM f WHERE rowid=2;
SELECT '--- match twice';
SELECT * FROM f WHERE f MATCH 'hello';
SELECT * FROM f WHERE f MATCH 'second';
SELECT '--- rank';
SELECT * FROM f WHERE f MATCH 'hello' ORDER BY rank;
SELECT highlight(f, 0, '[', ']'), bm25(f) FROM f WHERE f MATCH 'hello';
SELECT '--- txn';
BEGIN;
INSERT INTO f VALUES('third','z');
INSERT INTO f VALUES('fourth','w');
DELETE FROM f WHERE rowid=1;
COMMIT;
SELECT '--- schema change';
CREATE TABLE zz(a);
INSERT INTO f VALUES('fifth','v');
SELECT * FROM f WHERE f MATCH 'fifth';
SELECT '--- auth toggle';
.auth off
.auth on
SELECT * FROM f WHERE f MATCH 'fifth';
UPDATE f SET b='q' WHERE rowid=2;
SELECT '--- commands';
INSERT INTO f(f) VALUES('optimize');
INSERT INTO f(f) VALUES('integrity-check');
INSERT INTO f(f, rank) VALUES('rank', 'bm25(10.0, 5.0)');
INSERT INTO f(f) VALUES('rebuild');
INSERT INTO f(f, rank) VALUES('merge', 5);
INSERT INTO f(f, rank) VALUES('secure-delete', 1);
DELETE FROM f WHERE rowid=2;
SELECT '--- rename';
DROP TABLE zz;
ALTER TABLE f RENAME TO g;
"#,
    );
    assert!(
        got.contains("authorizer: INSERT 'f_idx' NULL 'main' NULL -> OK")
            || got.contains("_idx' 'pgno'"),
        "{got}"
    );
}

#[test]
fn content_options() {
    let got = check(
        r#"CREATE TABLE src(id INTEGER PRIMARY KEY, x, y);
INSERT INTO src VALUES(1,'a b','c'),(2,'d e','f');
.auth on
CREATE VIRTUAL TABLE e USING fts5(x, y, content='src', content_rowid='id');
INSERT INTO e(e) VALUES('rebuild');
SELECT * FROM e WHERE e MATCH 'a';
SELECT * FROM e;
INSERT INTO e(rowid, x, y) VALUES(3, 'g h', 'i');
INSERT INTO e(e, rowid, x, y) VALUES('delete', 3, 'g h', 'i');
SELECT '--- contentless';
CREATE VIRTUAL TABLE n USING fts5(x, content='', contentless_delete=1);
INSERT INTO n(rowid, x) VALUES(1, 'p q');
INSERT INTO n(rowid, x) VALUES(2, 'r s');
SELECT rowid FROM n WHERE n MATCH 'p';
DELETE FROM n WHERE rowid=1;
SELECT '--- columnsize=0, detail';
CREATE VIRTUAL TABLE c USING fts5(x, columnsize=0, detail=column, prefix='2');
INSERT INTO c VALUES('alpha beta');
SELECT * FROM c WHERE c MATCH 'al*';
SELECT * FROM c WHERE c MATCH 'alpha' ORDER BY rank;
DELETE FROM c;
INSERT INTO c(c) VALUES('delete-all');
SELECT '--- attach';
ATTACH ':memory:' AS aux;
CREATE VIRTUAL TABLE aux.t USING fts5(x);
INSERT INTO aux.t VALUES('one two');
SELECT * FROM aux.t WHERE t MATCH 'one';
DROP TABLE aux.t;
"#,
    );
    assert!(
        got.contains("authorizer: INSERT 'f_idx' NULL 'main' NULL -> OK")
            || got.contains("_idx' 'pgno'"),
        "{got}"
    );
}

/// A literal check that holds without the oracle: the first INSERT after
/// `.auth on` prepares the module's statements (sqlite3 3.55.0 output).
#[test]
fn first_insert_literal() {
    let got = shell(
        env!("CARGO_BIN_EXE_graphitesql"),
        "CREATE VIRTUAL TABLE f USING fts5(a, b);\n.auth on\nINSERT INTO f VALUES('hello world', 'x');\n",
    );
    assert_eq!(
        got,
        "authorizer: INSERT 'f' NULL 'main' NULL -> OK\n\
         authorizer: PRAGMA 'data_version' NULL 'main' NULL -> OK\n\
         authorizer: INSERT 'f_content' NULL 'main' NULL -> OK\n\
         authorizer: INSERT 'f_docsize' NULL 'main' NULL -> OK\n\
         authorizer: INSERT 'f_data' NULL 'main' NULL -> OK\n\
         authorizer: SELECT NULL NULL NULL NULL -> OK\n\
         authorizer: READ 'f_config' 'k' 'main' NULL -> OK\n\
         authorizer: READ 'f_config' 'v' 'main' NULL -> OK\n\
         authorizer: INSERT 'f_idx' NULL 'main' NULL -> OK\n"
    );
}

/// The outcome of `sql` on `c`: its rows (`|`-joined), or the message of
/// its error.
fn outcome(c: &mut graphitesql::Connection, sql: &str) -> String {
    let r = if sql.starts_with("SELECT") {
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

/// A denied internal statement fails the module's operation, with the
/// message SQLite 3.55 reports (tests/capi/api_diff.c checks the same
/// against the library).
#[test]
fn denied_internal_statement_fails_the_operation() {
    let run = |deny: (i32, &'static str), sqls: &[&str]| -> Vec<String> {
        let mut c = graphitesql::Connection::open_memory().unwrap();
        c.execute("CREATE VIRTUAL TABLE f USING fts5(a)").unwrap();
        c.execute("INSERT INTO f VALUES('x y')").unwrap();
        c.execute("INSERT INTO f VALUES('y z')").unwrap();
        c.set_authorizer(move |code, a1, a2, _db, _ctx| {
            i32::from(code == deny.0 && (a1 == Some(deny.1) || a2 == Some(deny.1)))
        });
        sqls.iter().map(|s| outcome(&mut c, s)).collect()
    };
    // READ of the content table: the cursor's lookup (xFilter / xColumn /
    // xUpdate keep the prepare's message).
    assert_eq!(
        run(
            (20, "f_content"),
            &[
                "SELECT * FROM f WHERE f MATCH 'y'",
                "INSERT INTO f VALUES('w')",
                "DELETE FROM f WHERE rowid=1",
            ]
        ),
        [
            "access to f_content.id is prohibited",
            "",
            "access to f_content.id is prohibited"
        ]
    );
    // An INSERT into the content table: the code alone.
    assert_eq!(
        run(
            (18, "f_content"),
            &["INSERT INTO f VALUES('w')", "SELECT count(*) FROM f"]
        ),
        ["authorization denied", "Integer(2)"]
    );
    // A DELETE from it keeps the message.
    assert_eq!(
        run((9, "f_content"), &["DELETE FROM f WHERE rowid=1"]),
        ["not authorized"]
    );
    // The index's statements and the data_version pragma: the code alone.
    assert_eq!(
        run((20, "f_idx"), &["SELECT * FROM f WHERE f MATCH 'y'"]),
        ["authorization denied"]
    );
    assert_eq!(
        run((19, "data_version"), &["SELECT * FROM f"]),
        ["authorization denied"]
    );
    // The %_docsize lookup of bm25 runs in the nested rank query.
    assert_eq!(
        run(
            (20, "f_docsize"),
            &[
                "SELECT * FROM f WHERE f MATCH 'y' ORDER BY rank",
                "DELETE FROM f WHERE rowid=1"
            ]
        ),
        [
            "authorization denied",
            "access to f_docsize.id is prohibited"
        ]
    );
}

/// The table connects again (after a rename, a failed DDL statement) when
/// the next statement is prepared: xConnect's `sqlite3Fts5ConfigLoad`
/// prepares its statement among the outer statement's authorizer calls;
/// a failed statement of the table leaves it connected.
#[test]
fn connect_time_statements() {
    check(
        r#"CREATE VIRTUAL TABLE f USING fts5(a, b);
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
INSERT INTO g(rowid, a) VALUES(1, 'dup');
SELECT count(*) FROM g;
"#,
    );
}
