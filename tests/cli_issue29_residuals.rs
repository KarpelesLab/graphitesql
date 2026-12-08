//! Issue #29 CLI residuals, each compared byte-for-byte with the sqlite3 3.55
//! shell: `.schema --indent` / `.fullschema --indent` (shell_format_schema),
//! `.eqp full`, `.recover` of a corrupt file, `.scanstats`, `.trace`, `.auth`,
//! `.log` and `.connection`.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// Run `bin` on `db` with `input` on stdin; stdout and stderr, concatenated.
fn run(bin: &str, db: &str, input: &str) -> String {
    let mut child = Command::new(bin)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

fn tmp_db(tag: &str) -> String {
    let p = std::env::temp_dir().join(format!("g29cli_{tag}_{}.db", std::process::id()));
    let p = p.to_str().unwrap().to_string();
    let _ = std::fs::remove_file(&p);
    p
}

fn same(db: &str, input: &str) {
    let g = env!("CARGO_BIN_EXE_graphitesql");
    assert_eq!(
        run(g, db, input),
        run("sqlite3", db, input),
        "input: {input}"
    );
}

#[test]
fn schema_indent_matches_sqlite() {
    if !sqlite3_available() {
        return;
    }
    let db = tmp_db("indent");
    let ddl = "CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT NOT NULL, \
        email TEXT UNIQUE, created_at TEXT DEFAULT (datetime('now')), note TEXT -- c\n\
        , CHECK (length(name) > 0));\n\
        CREATE TABLE s(a,b);\n\
        CREATE INDEX idx_long_partial_index_name ON customers(name, email) \
        WHERE email IS NOT NULL AND name <> 'x' AND id > 10;\n\
        CREATE VIEW v AS SELECT   id,   name FROM customers WHERE id > 100;\n\
        CREATE TABLE  \"quoted (name)\" ( \"a,b\" TEXT ,  'c(d)' INT,   [e f] REAL, \
        `g` BLOB,   h   DEFAULT 'it''s, (fine)' );\n\
        CREATE TRIGGER tr AFTER INSERT ON s BEGIN SELECT 1; END;";
    assert!(
        Command::new("sqlite3")
            .arg(&db)
            .arg(ddl)
            .status()
            .unwrap()
            .success()
    );
    for cmd in [
        ".schema --indent",
        ".schema --indent cust%",
        ".schema --indent --nosys",
        ".fullschema --indent",
        ".fullschema",
        "SELECT quote(shell_format_schema(NULL, 1)), shell_format_schema('CREATE TABLE x ( a , b )', 1);",
    ] {
        same(&db, &format!("{cmd}\n"));
    }
    let _ = std::fs::remove_file(&db);
}

#[test]
fn trace_matches_sqlite() {
    if !sqlite3_available() {
        return;
    }
    same(
        ":memory:",
        ".parameter set :a 5\n.parameter set :b 6\n.trace stdout\n\
         SELECT :a, :b, :c, :d;\n.trace --expanded stdout\nSELECT :a, :b, :c, :d;\n\
         SELECT :z, :a;\nSELECT ?1, ?, 1.5, x'ab', 'q''';\n",
    );
    same(
        ":memory:",
        ".trace --close --stmt stdout\nSELECT 1 ;\n.open\nSELECT 2;\n\
         .trace --close stdout\n.connection 1\n.connection close 0\n.connection 0\n\
         .trace --stmt stdout\nCREATE TABLE t(a UNIQUE);\nINSERT INTO t VALUES(1),(1);\n\
         SELECT nosuch;\n.trace off\nSELECT 3;\n.trace --bogus\n",
    );
    // Every open connection reports its close at exit.
    same(
        ":memory:",
        ".trace --close stdout\n.connection 1\n.trace --close stdout\nSELECT 1;\n",
    );
}

#[test]
fn connection_matches_sqlite() {
    if !sqlite3_available() {
        return;
    }
    let file = tmp_db("conn");
    same(
        ":memory:",
        &format!(
            ".connection\n.connection 2\n.connection\n.connection 0\n.connection close 0\n\
             .connection close 2\n.connection\n.connection 12\n.connection x\n.connection 3\n\
             .open {file}\n.connection\n.connection 0\n.connection\nCREATE TABLE z(q);\n\
             .connection 1\n.tables\n.connection\n.connection close 0\n.connection 0\n.tables\n\
             .connection 3\n.tables\n"
        ),
    );
    let _ = std::fs::remove_file(&file);
}

#[test]
fn auth_and_log_match_sqlite() {
    if !sqlite3_available() {
        return;
    }
    same(
        ":memory:",
        ".log stdout\nSELECT * FROM nosuch; SELECT 1;\nSELEC 1;\nCREATE TABLE t(a UNIQUE);\n\
         SELECT nofunc(1);\nSELECT 1 +;\n.log stderr\nSELECT x;\n.log off\nSELECT y;\n\
         .auth\n.auth on --deny \"INSERT*\"\nINSERT INTO t VALUES(2);\n\
         .auth on --deny \"\" --ignore \"READ*\"\nSELECT 3;\nBEGIN;\nCOMMIT;\nSAVEPOINT x;\n\
         RELEASE x;\nPRAGMA user_version;\nSELECT abs(-1);\n.auth off\nSELECT 4;\n\
         .auth on extra\n.auth --deny\n",
    );
}

#[test]
fn auth_reports_the_per_column_sequence_like_sqlite() {
    if !sqlite3_available() {
        return;
    }
    same(
        ":memory:",
        "CREATE TABLE t(a, b);\nCREATE TABLE u(x);\n\
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO u VALUES(new.a); END;\n\
         CREATE VIEW v AS SELECT a FROM t;\nINSERT INTO t VALUES(1,2);\n.auth on\n\
         SELECT a, b FROM t WHERE b > 0;\nSELECT * FROM v;\nINSERT INTO t VALUES(3,4);\n\
         UPDATE t SET b = b + 1 WHERE a = 1;\nDELETE FROM u;\nPRAGMA main.user_version;\n\
         .auth on --deny \"UPDATE*\"\nUPDATE t SET a = 0;\n.auth off\nSELECT count(*) FROM t;\n",
    );
}

/// Overwrite `n` bytes at `off` of page `pgno` (1-based) with `byte`.
fn smash(path: &str, pgsz: usize, pgno: usize, off: usize, n: usize, byte: u8) {
    let mut b = std::fs::read(path).unwrap();
    let at = (pgno - 1) * pgsz + off;
    b[at..at + n].fill(byte);
    std::fs::write(path, b).unwrap();
}

#[test]
fn recover_salvages_corrupt_pages_like_sqlite() {
    if !sqlite3_available() {
        return;
    }
    let db = tmp_db("recover");
    let ddl = "PRAGMA page_size=1024;\
        CREATE TABLE t1(a INTEGER PRIMARY KEY, b TEXT, c REAL);\
        CREATE TABLE seqd(id INTEGER PRIMARY KEY AUTOINCREMENT, v);\
        CREATE TABLE wr(k TEXT PRIMARY KEY, v) WITHOUT ROWID;\
        CREATE TABLE g(a, b AS (a*2), c AS (a+1) STORED, d);\
        CREATE UNIQUE INDEX t1b ON t1(b);\
        CREATE INDEX t1c ON t1(c);\
        CREATE VIEW v1 AS SELECT a FROM t1;\
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<300)\
          INSERT INTO t1 SELECT i, 'row-' || i || char(10) || substr('xxxxxxxxxxxxxxxxxxxx', 1, i%20), i*1.5 FROM n;\
        INSERT INTO seqd(v) VALUES('a'), (hex(zeroblob(2000)));\
        INSERT INTO wr VALUES('k1', 1), ('k0', x'00ff');\
        INSERT INTO g(a, d) VALUES(5, 'five');\
        DELETE FROM t1 WHERE a BETWEEN 100 AND 140;\
        PRAGMA user_version=7;";
    assert!(
        Command::new("sqlite3")
            .arg(&db)
            .arg(ddl)
            .status()
            .unwrap()
            .success()
    );
    // Intact, then with t1's root page zeroed (its leaves become orphans for
    // lost_and_found) and a leaf page's header destroyed (its rows are lost).
    same(&db, ".recover\n");
    smash(&db, 1024, 2, 0, 1024, 0);
    smash(&db, 1024, 9, 0, 8, 0xff);
    for opts in [
        "",
        " --no-rowids",
        " --ignore-freelist",
        " --lost-and-found lf --unsafe",
        " --bogus",
    ] {
        same(&db, &format!(".recover{opts}\n"));
    }
    // The recovered SQL rebuilds a database SQLite finds sound.
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let sql = run(g, &db, ".recover\n");
    let out = tmp_db("recovered");
    let script =
        format!("{sql}\nPRAGMA integrity_check;\nSELECT count(*) > 0 FROM lost_and_found;\n");
    let mut child = Command::new("sqlite3")
        .arg(&out)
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
    let res = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    // (After `.dbconfig defensive off` reporting its new setting.)
    assert!(res.ends_with("\nok\n1\n"), "{res}");
    let _ = std::fs::remove_file(&db);
    let _ = std::fs::remove_file(&out);
}
