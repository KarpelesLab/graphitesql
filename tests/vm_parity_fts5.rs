//! Parity gates for FTS5 (and fts5vocab) on the VM: each script runs
//! through the real `sqlite3` (3.55.0) shell and the `graphitesql` shell
//! with `GRAPHITESQL_VM=1`, on fresh databases, and the two outputs must be
//! identical — results, error messages, `EXPLAIN` / `EXPLAIN QUERY PLAN`
//! (the `vtab:<address>` P4 normalized) and the raw shadow-table content
//! (`%_data` blocks, `%_idx`, `%_docsize`, `%_config`, `%_content`) after
//! the writes.

#![cfg(feature = "std")]

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmpdb(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("graphitesql_vm_parity_fts5");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{tag}_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

/// Run `script` through `cmd` on `db`; stdout and stderr, `vtab:` P4s
/// normalized.
fn run(cmd: &str, vm: bool, db: &PathBuf, script: &str) -> String {
    use std::io::Write;
    let mut c = Command::new(cmd);
    c.arg(db);
    if vm {
        c.env("GRAPHITESQL_VM", "1");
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
    let s = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut r = String::new();
    let mut rest = s.as_str();
    while let Some(i) = rest.find("vtab:") {
        r.push_str(&rest[..i + 5]);
        rest = &rest[i + 5..];
        let n = rest
            .find(|c: char| !c.is_ascii_hexdigit() && c != 'x')
            .unwrap_or(rest.len());
        r.push('X');
        rest = &rest[n..];
    }
    r.push_str(rest);
    r
}

fn check(tag: &str, script: &str) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let a = tmpdb(&format!("{tag}_a"));
    let b = tmpdb(&format!("{tag}_b"));
    let want = run("sqlite3", false, &a, script);
    let got = run(env!("CARGO_BIN_EXE_graphitesql"), true, &b, script);
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
    if want != got {
        let dir = std::env::temp_dir().join("graphitesql_vm_parity_fts5");
        let _ = std::fs::write(dir.join(format!("{tag}.sql")), script);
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
}

/// The shadow tables of FTS5 table `t`.
fn shadow(t: &str, content: bool, docsize: bool) -> String {
    let mut s = format!(
        "SELECT id, hex(block) FROM {t}_data ORDER BY id;\n\
         SELECT segid, hex(term), pgno FROM {t}_idx ORDER BY 1, 2;\n\
         SELECT k, v FROM {t}_config ORDER BY k;\n"
    );
    if docsize {
        s.push_str(&format!(
            "SELECT id, hex(sz) FROM {t}_docsize ORDER BY id;\n"
        ));
    }
    if content {
        s.push_str(&format!("SELECT * FROM {t}_content ORDER BY id;\n"));
    }
    s.push_str("PRAGMA integrity_check;\n");
    s
}

const DOCS: &str = "
INSERT INTO ft(rowid, a, b) VALUES(1, 'the quick brown fox', 'jumps over the lazy dog');
INSERT INTO ft(rowid, a, b) VALUES(2, 'a stitch in time', 'saves nine');
INSERT INTO ft(rowid, a, b) VALUES(3, 'all that glitters', 'is not gold');
INSERT INTO ft(a, b) VALUES('the early bird', 'catches the worm');
INSERT INTO ft(a, b) VALUES('fox and hound', 'brown and grey');
";

#[test]
fn fts5_basic_writes_and_shadow() {
    let script = format!(
        "CREATE VIRTUAL TABLE ft USING fts5(a, b);\n{DOCS}\
         SELECT rowid, * FROM ft;\n\
         SELECT last_insert_rowid();\n\
         {}\
         DELETE FROM ft WHERE rowid = 2;\n\
         UPDATE ft SET b = 'changed text here' WHERE rowid = 3;\n\
         SELECT last_insert_rowid();\n\
         {}",
        shadow("ft", true, true),
        shadow("ft", true, true)
    );
    check("basic", &script);
}

#[test]
fn fts5_transaction_segments() {
    let script = format!(
        "CREATE VIRTUAL TABLE ft USING fts5(a, b);\n\
         BEGIN;\n{DOCS}COMMIT;\n\
         {}\
         BEGIN;\n\
         INSERT INTO ft(a, b) VALUES('one two', 'three');\n\
         SAVEPOINT s1;\n\
         INSERT INTO ft(a, b) VALUES('four five', 'six');\n\
         ROLLBACK TO s1;\n\
         INSERT INTO ft(a, b) VALUES('seven', 'eight nine');\n\
         RELEASE s1;\n\
         COMMIT;\n\
         {}\
         BEGIN; INSERT INTO ft(a, b) VALUES('x y', 'z'); ROLLBACK;\n\
         {}",
        shadow("ft", true, true),
        shadow("ft", true, true),
        shadow("ft", true, true)
    );
    check("txn", &script);
}

#[test]
fn fts5_queries_and_plans() {
    let script = format!(
        "CREATE VIRTUAL TABLE ft USING fts5(a, b);\n{DOCS}\
         SELECT rowid, a FROM ft WHERE ft MATCH 'fox';\n\
         SELECT rowid, a FROM ft WHERE ft MATCH 'the AND (brown OR bird)';\n\
         SELECT rowid FROM ft WHERE ft MATCH 'b:brown';\n\
         SELECT rowid FROM ft WHERE ft MATCH '\"quick brown\"';\n\
         SELECT rowid FROM ft WHERE ft MATCH 'NEAR(fox dog, 5)';\n\
         SELECT rowid FROM ft WHERE ft MATCH 'th*';\n\
         SELECT rowid FROM ft WHERE ft MATCH 'the NOT fox';\n\
         SELECT rowid FROM ft WHERE a MATCH 'fox';\n\
         SELECT rowid FROM ft WHERE ft = 'fox';\n\
         SELECT rowid, rank FROM ft WHERE ft MATCH 'the' ORDER BY rank;\n\
         SELECT rowid, bm25(ft) FROM ft WHERE ft MATCH 'the' ORDER BY bm25(ft) DESC;\n\
         SELECT rowid, bm25(ft, 10.0, 1.0) FROM ft WHERE ft MATCH 'the OR fox';\n\
         SELECT highlight(ft, 0, '[', ']'), highlight(ft, 1, '<', '>') FROM ft WHERE ft MATCH 'the';\n\
         SELECT snippet(ft, -1, '[', ']', '...', 3) FROM ft WHERE ft MATCH 'fox';\n\
         SELECT rowid FROM ft WHERE ft MATCH 'fox' ORDER BY rowid DESC;\n\
         SELECT rowid FROM ft WHERE ft MATCH 'the' AND rowid > 1 AND rowid < 5;\n\
         SELECT rowid FROM ft WHERE rowid = 3;\n\
         SELECT rowid FROM ft WHERE rowid BETWEEN 2 AND 4 ORDER BY rowid DESC;\n\
         SELECT count(*) FROM ft;\n\
         SELECT rowid FROM ft WHERE ft MATCH 'nosuchterm';\n\
         SELECT * FROM ft WHERE ft MATCH 'a AND';\n\
         SELECT * FROM ft WHERE ft MATCH '*reads';\n\
         SELECT highlight(ft, 0, '', '') FROM ft;\n\
         EXPLAIN QUERY PLAN SELECT * FROM ft WHERE ft MATCH 'fox';\n\
         EXPLAIN QUERY PLAN SELECT * FROM ft WHERE ft MATCH 'fox' ORDER BY rank;\n\
         EXPLAIN QUERY PLAN SELECT * FROM ft WHERE rowid = 4;\n\
         EXPLAIN QUERY PLAN SELECT * FROM ft WHERE rowid > 4 AND rowid < 9;\n\
         EXPLAIN QUERY PLAN SELECT * FROM ft;\n\
         EXPLAIN SELECT * FROM ft WHERE ft MATCH 'fox' ORDER BY rank;\n\
         EXPLAIN SELECT rowid, highlight(ft, 0, '[', ']') FROM ft WHERE ft MATCH 'fox';\n\
         EXPLAIN SELECT * FROM ft WHERE rowid BETWEEN 1 AND 3 ORDER BY rowid DESC;\n\
         EXPLAIN INSERT INTO ft(a, b) VALUES('p', 'q');\n\
         EXPLAIN DELETE FROM ft WHERE ft MATCH 'fox';\n\
         EXPLAIN UPDATE ft SET a = 'z' WHERE rowid = 1;\n\
         EXPLAIN INSERT INTO ft(ft) VALUES('optimize');\n"
    );
    check("queries", &script);
}

#[test]
fn fts5_commands() {
    let script = format!(
        "CREATE VIRTUAL TABLE ft USING fts5(a, b);\n{DOCS}\
         INSERT INTO ft(ft) VALUES('optimize');\n{}\
         {DOCS}\
         INSERT INTO ft(ft, rank) VALUES('merge', 2);\n\
         INSERT INTO ft(ft, rank) VALUES('automerge', 2);\n\
         INSERT INTO ft(ft, rank) VALUES('crisismerge', 4);\n\
         INSERT INTO ft(ft, rank) VALUES('usermerge', 3);\n\
         INSERT INTO ft(ft, rank) VALUES('pgsz', 64);\n\
         INSERT INTO ft(ft, rank) VALUES('rank', 'bm25(2.0, 1.0)');\n\
         INSERT INTO ft(ft, rank) VALUES('secure-delete', 1);\n\
         INSERT INTO ft(ft, rank) VALUES('nosuch', 1);\n\
         INSERT INTO ft(ft, rank) VALUES('pgsz', 'x');\n\
         {DOCS}\
         DELETE FROM ft WHERE rowid IN (1, 3);\n\
         INSERT INTO ft(ft) VALUES('integrity-check');\n\
         INSERT INTO ft(ft) VALUES('rebuild');\n\
         INSERT INTO ft(ft) VALUES('delete-all');\n\
         SELECT rowid, rank FROM ft WHERE ft MATCH 'the' ORDER BY rank;\n\
         {}",
        shadow("ft", true, true),
        shadow("ft", true, true)
    );
    check("commands", &script);
}

#[test]
fn fts5_options() {
    let script = format!(
        "CREATE VIRTUAL TABLE p USING fts5(a, b UNINDEXED, prefix='1,2', detail=column, columnsize=0);\n\
         INSERT INTO p VALUES('hello world', 'x'), ('help me', 'y'), ('world peace', 'z');\n\
         SELECT rowid, * FROM p WHERE p MATCH 'hel*';\n\
         SELECT rowid FROM p WHERE p MATCH 'w*';\n\
         {}\
         CREATE VIRTUAL TABLE n USING fts5(a, detail=none, tokenize='porter ascii');\n\
         INSERT INTO n VALUES('running runners run'), ('ran quickly');\n\
         SELECT rowid FROM n WHERE n MATCH 'run';\n\
         {}\
         CREATE VIRTUAL TABLE c USING fts5(a, b, content='');\n\
         INSERT INTO c(rowid, a, b) VALUES(10, 'alpha beta', 'gamma'), (20, 'beta', 'delta');\n\
         SELECT rowid, a FROM c WHERE c MATCH 'beta';\n\
         DELETE FROM c WHERE rowid = 10;\n\
         INSERT INTO c(c, rowid, a, b) VALUES('delete', 10, 'alpha beta', 'gamma');\n\
         {}\
         CREATE VIRTUAL TABLE cd USING fts5(a, content='', contentless_delete=1);\n\
         INSERT INTO cd(rowid, a) VALUES(1, 'one two'), (2, 'two three');\n\
         DELETE FROM cd WHERE rowid = 1;\n\
         SELECT rowid FROM cd WHERE cd MATCH 'two';\n\
         {}\
         CREATE TABLE src(id INTEGER PRIMARY KEY, x, y);\n\
         INSERT INTO src VALUES(1, 'red green', 'blue'), (2, 'green', 'yellow');\n\
         CREATE VIRTUAL TABLE e USING fts5(x, y, content='src', content_rowid='id');\n\
         INSERT INTO e(e) VALUES('rebuild');\n\
         SELECT rowid, x, y FROM e WHERE e MATCH 'green';\n\
         SELECT highlight(e, 0, '[', ']') FROM e WHERE e MATCH 'green';\n\
         {}\
         CREATE VIRTUAL TABLE t3 USING fts5(a, tokenize='trigram');\n\
         INSERT INTO t3 VALUES('abcdefg'), ('xyzabc');\n\
         SELECT rowid FROM t3 WHERE a LIKE '%bcd%';\n\
         SELECT rowid FROM t3 WHERE t3 MATCH 'abc';\n\
         EXPLAIN QUERY PLAN SELECT rowid FROM t3 WHERE a LIKE '%bcd%';\n\
         CREATE VIRTUAL TABLE bad USING fts5(a, nosuch=1);\n\
         CREATE VIRTUAL TABLE bad USING fts5(rank);\n\
         CREATE VIRTUAL TABLE bad USING fts5(a, tokenize='nosuch');\n",
        shadow("p", true, false),
        shadow("n", true, true),
        shadow("c", false, true),
        shadow("cd", false, true),
        shadow("e", false, true)
    );
    check("options", &script);
}

#[test]
fn fts5_vocab_and_ddl() {
    let script = format!(
        "CREATE VIRTUAL TABLE ft USING fts5(a, b);\n{DOCS}\
         CREATE VIRTUAL TABLE v1 USING fts5vocab(ft, row);\n\
         CREATE VIRTUAL TABLE v2 USING fts5vocab(ft, col);\n\
         CREATE VIRTUAL TABLE v3 USING fts5vocab(ft, instance);\n\
         SELECT * FROM v1;\n\
         SELECT * FROM v2;\n\
         SELECT * FROM v3;\n\
         SELECT * FROM v1 WHERE term = 'the';\n\
         SELECT * FROM v1 WHERE term >= 'f' AND term < 'l';\n\
         EXPLAIN QUERY PLAN SELECT * FROM v1 WHERE term = 'the';\n\
         SELECT rowid, * FROM sqlite_master;\n\
         ALTER TABLE ft RENAME TO g;\n\
         SELECT rowid, * FROM sqlite_master;\n\
         SELECT rowid FROM g WHERE g MATCH 'fox';\n\
         DROP TABLE g;\n\
         SELECT rowid, * FROM sqlite_master;\n"
    );
    check("vocab", &script);
}
