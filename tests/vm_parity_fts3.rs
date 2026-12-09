//! Parity gates for FTS3 / FTS4 on the VM: each script runs through the
//! real `sqlite3` (3.55.0) shell and the `graphitesql` shell with
//! `GRAPHITESQL_VM=1`, on fresh database files. The two outputs must be
//! identical — results, errors, `EXPLAIN QUERY PLAN`, the raw shadow-table
//! content the scripts select — and so must the two database files, byte
//! for byte (but for the header's change counter and version fields, and
//! the content of freelist leaf pages, which SQLite does not define): the
//! shadow tables (`%_content`, `%_segments`, `%_segdir`, `%_docsize`,
//! `%_stat`) are the same b-trees with the same bytes.

#![cfg(feature = "std")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmpdb(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("graphitesql_vm_parity_fts3");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{tag}_{}.db", std::process::id()));
    remove(&p);
    p
}

fn remove(p: &Path) {
    for s in ["", "-journal", "-wal", "-shm"] {
        let mut q = p.as_os_str().to_owned();
        q.push(s);
        let _ = std::fs::remove_file(PathBuf::from(q));
    }
}

/// Run `script` through `cmd` on `db`: stdout and stderr, `vtab:` P4s
/// normalized.
fn run(cmd: &str, vm: bool, db: &Path, script: &str) -> String {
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

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// The freelist leaf pages of database image `a`.
fn freelist_leaves(a: &[u8], ps: usize) -> std::collections::HashSet<u32> {
    let mut leaves = std::collections::HashSet::new();
    let mut trunk = be32(a, 32);
    let mut guard = 0;
    while trunk != 0 && guard < 100_000 && (trunk as usize) * ps <= a.len() {
        guard += 1;
        let p = &a[(trunk as usize - 1) * ps..trunk as usize * ps];
        let n = be32(p, 4) as usize;
        for i in 0..n.min((ps - 8) / 4) {
            leaves.insert(be32(p, 8 + 4 * i));
        }
        trunk = be32(p, 0);
    }
    leaves
}

/// The two database files are identical but for the header's change
/// counter / version fields and the freelist leaves.
fn files_identical(tag: &str, a: &Path, b: &Path) {
    let x = std::fs::read(a).unwrap_or_default();
    let y = std::fs::read(b).unwrap_or_default();
    assert_eq!(x.len(), y.len(), "{tag}: database sizes differ");
    if x.is_empty() {
        return;
    }
    let ps = match u16::from_be_bytes([x[16], x[17]]) {
        1 => 65536,
        n => n as usize,
    };
    let mut fl = freelist_leaves(&x, ps);
    fl.extend(freelist_leaves(&y, ps));
    for pg in 1..=x.len() / ps {
        if fl.contains(&(pg as u32)) {
            continue;
        }
        let mut p = x[(pg - 1) * ps..pg * ps].to_vec();
        let mut q = y[(pg - 1) * ps..pg * ps].to_vec();
        if pg == 1 {
            for i in (24..28).chain(92..100) {
                p[i] = 0;
                q[i] = 0;
            }
        }
        if p != q {
            let i = p.iter().zip(&q).position(|(u, v)| u != v).unwrap();
            panic!("{tag}: page {pg} differs at offset {i}");
        }
    }
}

fn check(tag: &str, script: &str) {
    check_with(tag, script, true);
}

/// [`check`], comparing the database files only when `files`.
fn check_with(tag: &str, script: &str, files: bool) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let a = tmpdb(&format!("{tag}_a"));
    let b = tmpdb(&format!("{tag}_b"));
    let want = run("sqlite3", false, &a, script);
    let got = run(env!("CARGO_BIN_EXE_graphitesql"), true, &b, script);
    if want != got {
        let dir = std::env::temp_dir().join("graphitesql_vm_parity_fts3");
        let _ = std::fs::write(dir.join(format!("{tag}.sql")), script);
        let w: Vec<&str> = want.lines().collect();
        let g: Vec<&str> = got.lines().collect();
        let i = w
            .iter()
            .zip(&g)
            .position(|(x, y)| x != y)
            .unwrap_or(w.len().min(g.len()));
        remove(&a);
        remove(&b);
        panic!(
            "{tag}: output differs at line {i}\n sqlite3: {:?}\n graphite: {:?}",
            w.get(i),
            g.get(i)
        );
    }
    if files {
        files_identical(tag, &a, &b);
    }
    remove(&a);
    remove(&b);
}

#[test]
fn fts4_basic_writes_queries_and_commands() {
    check(
        "basic",
        "CREATE VIRTUAL TABLE t USING fts4(a, b);
INSERT INTO t VALUES('the quick brown fox', 'jumps over the lazy dog');
INSERT INTO t VALUES('a stitch in time', 'saves nine');
INSERT INTO t VALUES('all that glitters', 'is not gold');
INSERT INTO t(docid, a, b) VALUES(10, 'the early bird', 'catches the worm');
INSERT INTO t VALUES('fox and hound', 'brown and grey');
SELECT docid, * FROM t;
SELECT docid FROM t WHERE t MATCH 'the';
SELECT docid FROM t WHERE t MATCH 'fox OR gold';
SELECT docid FROM t WHERE t MATCH 'brown -fox';
SELECT docid FROM t WHERE t MATCH '\"quick brown\"';
SELECT docid FROM t WHERE t MATCH 'qu*';
SELECT docid FROM t WHERE t MATCH 'quick NEAR/2 fox';
SELECT docid FROM t WHERE t MATCH 'quick NEAR/1 fox';
SELECT docid FROM t WHERE t MATCH 'a:fox';
SELECT docid FROM t WHERE b MATCH 'the';
SELECT docid FROM t WHERE t MATCH 'the' ORDER BY docid DESC;
SELECT docid FROM t WHERE t MATCH 'the' AND docid > 1;
SELECT * FROM t WHERE docid = 10;
SELECT * FROM t WHERE rowid BETWEEN 2 AND 3;
DELETE FROM t WHERE docid = 2;
UPDATE t SET a = 'changed text here' WHERE docid = 3;
SELECT docid, * FROM t;
SELECT docid FROM t WHERE t MATCH 'changed OR stitch';
SELECT level, idx, start_block, leaves_end_block, end_block, hex(root) FROM t_segdir;
SELECT id, hex(value) FROM t_stat;
SELECT docid, hex(size) FROM t_docsize;
INSERT INTO t(t) VALUES('optimize');
SELECT level, idx, start_block, leaves_end_block, end_block, hex(root) FROM t_segdir;
INSERT INTO t(t) VALUES('integrity-check');
INSERT INTO t(t) VALUES('rebuild');
SELECT level, idx, start_block, leaves_end_block, end_block, hex(root) FROM t_segdir;
SELECT docid FROM t WHERE t MATCH 'fox';
PRAGMA integrity_check;
SELECT total_changes(), changes(), last_insert_rowid();
",
    );
}

#[test]
fn fts4_merges_prefix_indexes_and_large_segments() {
    let mut s = String::from("CREATE VIRTUAL TABLE t USING fts4(a, b, prefix=\"1,3\");\n");
    for i in 1..=18 {
        s.push_str(&format!(
            "INSERT INTO t VALUES('alpha beta gamma {i}', 'delta epsilon {i}');\n"
        ));
    }
    s.push_str(
        "SELECT level, idx, start_block, leaves_end_block, end_block, hex(root) FROM t_segdir ORDER BY level, idx;
BEGIN;
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<300)
INSERT INTO t SELECT 'word' || (i % 97) || ' term' || (i * 7 % 101) || ' x' || i || ' common',
  'zz' || (i % 13) || ' yy' || (i % 300) || ' longer text with some words ' || i FROM c;
COMMIT;
SELECT level, idx, start_block, leaves_end_block, end_block, length(root) FROM t_segdir ORDER BY level, idx;
SELECT count(*), sum(length(block)) FROM t_segments;
SELECT count(*) FROM t WHERE t MATCH 'common';
SELECT count(*) FROM t WHERE t MATCH 'word1*';
SELECT count(*) FROM t WHERE t MATCH 'w*';
SELECT count(*) FROM t WHERE t MATCH 'wor*';
SELECT docid FROM t WHERE t MATCH 'word5 common' ORDER BY docid DESC LIMIT 5;
SELECT docid FROM t WHERE t MATCH '\"longer text\"' LIMIT 3;
SELECT docid FROM t WHERE b MATCH 'yy12*' ORDER BY docid;
SELECT docid FROM t WHERE t MATCH 'alpha -gamma';
SELECT docid FROM t WHERE t MATCH 'alpha OR zz3' LIMIT 10;
DELETE FROM t WHERE docid % 3 = 0;
SELECT count(*) FROM t WHERE t MATCH 'common';
INSERT INTO t(t) VALUES('merge=10,2');
SELECT level, idx, start_block, leaves_end_block, end_block, length(root) FROM t_segdir ORDER BY level, idx;
SELECT id, hex(value) FROM t_stat;
INSERT INTO t(t) VALUES('merge=200,2');
SELECT level, idx, start_block, leaves_end_block, end_block, length(root) FROM t_segdir ORDER BY level, idx;
INSERT INTO t(t) VALUES('optimize');
SELECT level, idx, start_block, leaves_end_block, end_block, length(root) FROM t_segdir ORDER BY level, idx;
INSERT INTO t(t) VALUES('integrity-check');
SELECT count(*) FROM t WHERE t MATCH 'common';
PRAGMA integrity_check;
SELECT total_changes();
",
    );
    check("merges", &s);
}

#[test]
fn fts4_options() {
    check(
        "options",
        "CREATE VIRTUAL TABLE d USING fts4(a, order=desc);
INSERT INTO d VALUES('one two'); INSERT INTO d VALUES('two three'); INSERT INTO d VALUES('three one');
BEGIN; INSERT INTO d VALUES('one one'); INSERT INTO d VALUES('four'); COMMIT;
SELECT docid FROM d WHERE d MATCH 'one';
SELECT docid FROM d WHERE d MATCH 'one' ORDER BY docid ASC;
SELECT docid FROM d WHERE d MATCH 'o*' ORDER BY docid DESC;
SELECT docid FROM d ORDER BY docid;
SELECT level, idx, hex(root) FROM d_segdir;
INSERT INTO d(d) VALUES('optimize');
SELECT level, idx, hex(root) FROM d_segdir;
CREATE VIRTUAL TABLE l USING fts4(a, languageid=\"lid\");
INSERT INTO l(a, lid) VALUES('hello world', 0);
INSERT INTO l(a, lid) VALUES('hello there', 1);
INSERT INTO l(a, lid) VALUES('goodbye world', 1);
SELECT docid, a, lid FROM l;
SELECT docid FROM l WHERE l MATCH 'hello';
SELECT docid FROM l WHERE l MATCH 'hello' AND lid = 1;
SELECT docid FROM l WHERE l MATCH 'world' AND lid = 1;
SELECT level, idx, hex(root) FROM l_segdir;
SELECT * FROM l_content;
CREATE VIRTUAL TABLE n USING fts4(a, b, notindexed=b);
INSERT INTO n VALUES('indexed text', 'not indexed text');
SELECT docid FROM n WHERE n MATCH 'indexed';
SELECT docid FROM n WHERE n MATCH 'not';
SELECT hex(root) FROM n_segdir;
CREATE TABLE src(x, y);
INSERT INTO src VALUES('apple banana', 'cherry');
INSERT INTO src VALUES('banana split', 'date');
CREATE VIRTUAL TABLE e USING fts4(content=\"src\", x, y);
INSERT INTO e(e) VALUES('rebuild');
SELECT docid, * FROM e WHERE e MATCH 'banana';
SELECT * FROM e;
CREATE VIRTUAL TABLE e2 USING fts4(content=src);
INSERT INTO e2(e2) VALUES('rebuild');
SELECT * FROM e2 WHERE e2 MATCH 'cherry';
CREATE VIRTUAL TABLE c USING fts4(content=\"\", a, b);
INSERT INTO c(docid, a, b) VALUES(1, 'contentless doc', 'more');
SELECT docid, a, b FROM c WHERE c MATCH 'more';
CREATE VIRTUAL TABLE z USING fts4(a, compress=upper, uncompress=lower);
INSERT INTO z VALUES('Mixed Case Text');
SELECT * FROM z;
SELECT * FROM z_content;
SELECT docid FROM z WHERE z MATCH 'mixed';
CREATE VIRTUAL TABLE m USING fts4(a, matchinfo=fts3);
INSERT INTO m VALUES('matchinfo fts3 table');
SELECT name FROM sqlite_schema WHERE name LIKE 'm_%' ORDER BY 1;
CREATE VIRTUAL TABLE f3 USING fts3(a, b);
INSERT INTO f3 VALUES('fts three', 'table');
SELECT docid FROM f3 WHERE f3 MATCH 'three';
SELECT name FROM sqlite_schema WHERE name LIKE 'f3%' ORDER BY 1;
INSERT INTO f3(f3) VALUES('automerge=2');
SELECT name FROM sqlite_schema WHERE name LIKE 'f3%' ORDER BY 1;
SELECT id, hex(value) FROM f3_stat;
CREATE VIRTUAL TABLE p USING fts4(a, tokenize=porter);
INSERT INTO p VALUES('running runners ran quickly');
SELECT docid FROM p WHERE p MATCH 'run';
SELECT docid FROM p WHERE p MATCH 'runner';
CREATE VIRTUAL TABLE u USING fts4(a, tokenize=unicode61 \"remove_diacritics=2\");
INSERT INTO u VALUES('Ça va très bien, ÉLÈVE');
SELECT docid FROM u WHERE u MATCH 'eleve';
SELECT docid FROM u WHERE u MATCH 'ca';
PRAGMA integrity_check;
SELECT total_changes();
",
    );
}

#[test]
fn fts4_transactions_rename_drop_errors() {
    check(
        "txn",
        "CREATE VIRTUAL TABLE t USING fts4(a);
BEGIN;
INSERT INTO t VALUES('one');
INSERT INTO t VALUES('two');
SAVEPOINT s1;
INSERT INTO t VALUES('three');
SELECT last_insert_rowid(), total_changes();
ROLLBACK TO s1;
INSERT INTO t VALUES('four');
RELEASE s1;
SELECT last_insert_rowid(), total_changes();
COMMIT;
SELECT docid, a FROM t;
SELECT docid FROM t WHERE t MATCH 'three';
SELECT docid FROM t WHERE t MATCH 'four OR one';
SELECT level, idx, hex(root) FROM t_segdir;
BEGIN;
INSERT INTO t VALUES('five');
ROLLBACK;
SELECT docid FROM t WHERE t MATCH 'five';
SELECT level, idx, hex(root) FROM t_segdir;
BEGIN;
INSERT INTO t VALUES('six');
SELECT docid FROM t WHERE t MATCH 'six';
INSERT INTO t VALUES('seven');
UPDATE t SET a = 'six six' WHERE docid = 5;
SELECT docid, a FROM t WHERE t MATCH 'six';
COMMIT;
SELECT level, idx, hex(root) FROM t_segdir;
INSERT INTO t(docid, a) VALUES(2, 'dup');
INSERT OR REPLACE INTO t(docid, a) VALUES(2, 'replaced');
SELECT docid, a FROM t;
INSERT INTO t(rowid, docid, a) VALUES(1, 2, 'x');
INSERT INTO t(t) VALUES('bogus');
INSERT INTO t(t) VALUES('merge=1');
INSERT INTO t(t) VALUES('merge=1,1');
INSERT INTO t(t) VALUES('automerge=0');
SELECT * FROM t WHERE t MATCH '\"unterminated';
SELECT * FROM t WHERE t MATCH 'a AND';
SELECT * FROM t WHERE t MATCH 'OR a';
SELECT * FROM t WHERE t MATCH NULL;
SELECT * FROM t WHERE t MATCH '';
SELECT * FROM t WHERE t MATCH '-one';
SELECT docid FROM t WHERE t MATCH 'one -two';
SELECT docid FROM t WHERE docid = '2';
SELECT docid FROM t WHERE rowid > 3 AND rowid <= 6;
SELECT docid FROM t WHERE t MATCH 'six' AND rowid > 3;
ALTER TABLE t RENAME TO t2;
SELECT name FROM sqlite_schema ORDER BY name;
SELECT docid, a FROM t2 WHERE t2 MATCH 'six';
INSERT INTO t2 VALUES('after rename');
SELECT docid FROM t2 WHERE t2 MATCH 'rename';
DROP TABLE t2;
SELECT name FROM sqlite_schema ORDER BY name;
CREATE VIRTUAL TABLE bad USING fts4(a, order=sideways);
CREATE VIRTUAL TABLE bad USING fts4(a, matchinfo=fts5);
CREATE VIRTUAL TABLE bad USING fts4(a, foo=bar);
CREATE VIRTUAL TABLE bad USING fts4(a, notindexed=zz);
CREATE VIRTUAL TABLE bad USING fts4(a, compress=x);
CREATE VIRTUAL TABLE bad USING fts4(a, prefix=\"x\");
CREATE VIRTUAL TABLE bad USING fts4(a, tokenize=nosuch);
CREATE VIRTUAL TABLE ok3 USING fts3(a, order=desc);
SELECT * FROM ok3;
PRAGMA integrity_check;
SELECT total_changes();
",
    );
}

#[test]
fn fts4aux_and_query_plans() {
    check(
        "aux",
        "CREATE VIRTUAL TABLE t USING fts4(a, b);
INSERT INTO t VALUES('the quick brown fox', 'jumps over the lazy dog');
INSERT INTO t VALUES('a stitch in time', 'saves nine');
INSERT INTO t VALUES('the fox and the hound', 'brown and grey fox');
CREATE VIRTUAL TABLE ta USING fts4aux(t);
SELECT * FROM ta;
SELECT * FROM ta WHERE term = 'fox';
SELECT * FROM ta WHERE term > 'nine' AND term < 'time';
SELECT * FROM ta WHERE term >= 'quick';
SELECT term, col, documents, occurrences, languageid FROM ta WHERE languageid = 0 AND term='the';
SELECT * FROM ta ORDER BY term DESC LIMIT 3;
EXPLAIN QUERY PLAN SELECT * FROM ta WHERE term = 'fox';
EXPLAIN QUERY PLAN SELECT * FROM t WHERE t MATCH 'fox';
EXPLAIN QUERY PLAN SELECT * FROM t WHERE docid = 2;
EXPLAIN QUERY PLAN SELECT * FROM t WHERE docid > 2 ORDER BY docid DESC;
EXPLAIN QUERY PLAN SELECT * FROM t WHERE a MATCH 'fox' AND docid < 5;
CREATE VIRTUAL TABLE d USING fts4(a, order=desc);
INSERT INTO d VALUES('x y'); INSERT INTO d VALUES('y z');
CREATE VIRTUAL TABLE da USING fts4aux(d);
SELECT * FROM da;
CREATE VIRTUAL TABLE temp.tx USING fts4aux(main, t);
SELECT * FROM tx WHERE term='fox';
CREATE VIRTUAL TABLE bad USING fts4aux(a, b, c);
CREATE VIRTUAL TABLE bad USING fts4aux(main, t);
CREATE VIRTUAL TABLE na USING fts4aux(nosuch);
SELECT * FROM na;
SELECT name, narg, flags FROM pragma_function_list WHERE name IN
  ('snippet','offsets','matchinfo','optimize','match','fts3_tokenizer') ORDER BY 1, 2;
SELECT name FROM pragma_module_list WHERE name LIKE 'fts%' ORDER BY 1;
",
    );
}

#[test]
fn fts4_deferred_tokens_and_big_doclists() {
    check(
        "deferred",
        "CREATE VIRTUAL TABLE t USING fts4(a);
BEGIN;
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<5000)
INSERT INTO t SELECT 'the common word and the ' || CASE WHEN i % 500 = 0 THEN 'rare ' ELSE '' END
  || 'doc' || (i % 50) || ' the end' FROM c;
COMMIT;
SELECT count(*) FROM t WHERE t MATCH 'the';
SELECT docid FROM t WHERE t MATCH 'the rare';
SELECT docid FROM t WHERE t MATCH 'rare the common';
SELECT docid FROM t WHERE t MATCH '\"the rare\"';
SELECT docid FROM t WHERE t MATCH 'rare NEAR the';
SELECT docid FROM t WHERE t MATCH 'rare NEAR/1 doc0';
SELECT docid FROM t WHERE t MATCH 'doc7 rare';
SELECT count(*) FROM t WHERE t MATCH 'doc1*';
SELECT count(*) FROM t WHERE t MATCH 'the -rare';
SELECT count(*) FROM t WHERE t MATCH 'rare OR doc3';
SELECT docid FROM t WHERE t MATCH 'rare' ORDER BY docid DESC;
SELECT level, idx, start_block, leaves_end_block, end_block, length(root) FROM t_segdir;
INSERT INTO t(t) VALUES('integrity-check');
DELETE FROM t WHERE docid BETWEEN 100 AND 2000;
SELECT count(*) FROM t WHERE t MATCH 'the';
SELECT docid FROM t WHERE t MATCH 'the rare';
INSERT INTO t(t) VALUES('optimize');
SELECT level, idx, start_block, leaves_end_block, end_block, length(root) FROM t_segdir;
SELECT docid FROM t WHERE t MATCH 'the rare';
PRAGMA integrity_check;
",
    );
}

#[test]
fn fts4_pending_terms_across_savepoints_and_ddl() {
    // xSavepoint flushes the pending terms (a statement journal opens one
    // on every table of the transaction, a CREATE TABLE included); a
    // catalog reload in the middle of a transaction keeps them.
    check(
        "pending",
        "CREATE VIRTUAL TABLE t USING fts4(a);
BEGIN;
INSERT INTO t VALUES('one');
SAVEPOINT x;
SELECT last_insert_rowid(), total_changes();
INSERT INTO t VALUES('two');
RELEASE x;
SELECT last_insert_rowid(), total_changes();
CREATE TABLE z(x);
INSERT INTO t VALUES('three');
SELECT docid FROM t WHERE t MATCH 'one OR two OR three';
COMMIT;
SELECT docid FROM t WHERE t MATCH 'one OR two OR three';
SELECT level, idx, hex(root) FROM t_segdir;
CREATE TABLE other(x PRIMARY KEY);
BEGIN;
INSERT INTO t VALUES('four');
INSERT INTO other VALUES(1);
INSERT INTO other VALUES(1);
INSERT INTO t VALUES('five');
COMMIT;
SELECT level, idx, hex(root) FROM t_segdir;
SELECT total_changes();
",
    );
}

#[test]
fn fts4_docid_updates_conflicts_and_types() {
    check(
        "docids",
        "CREATE VIRTUAL TABLE t USING fts4(a);
INSERT INTO t VALUES('one'); INSERT INTO t VALUES('two'); INSERT INTO t VALUES('three');
UPDATE t SET docid = 10 WHERE docid = 1;
SELECT docid, a FROM t;
UPDATE t SET rowid = 2 WHERE docid = 3;
UPDATE OR IGNORE t SET docid = 2 WHERE docid = 3;
SELECT docid, a FROM t;
INSERT OR IGNORE INTO t(docid, a) VALUES(2, 'ignored');
SELECT changes();
INSERT OR REPLACE INTO t(docid, a) VALUES(2, 'replaced two');
UPDATE OR REPLACE t SET docid = 2 WHERE docid = 3;
SELECT docid, a FROM t;
SELECT docid FROM t WHERE t MATCH 'two OR three OR one OR replaced';
INSERT INTO t(docid, a) VALUES(-5, 'negative docid');
SELECT docid, a FROM t ORDER BY docid;
SELECT docid FROM t WHERE t MATCH 'docid' ORDER BY docid DESC;
INSERT INTO t(docid, a) VALUES('x', 'text docid');
INSERT INTO t(docid, a) VALUES(1.5, 'real docid');
INSERT INTO t(a, t) VALUES('a', NULL);
INSERT INTO t(a, __langid) VALUES('neg lang', -1);
UPDATE t SET a = NULL WHERE docid = 10;
SELECT docid, a FROM t WHERE docid = 10;
DELETE FROM t WHERE t MATCH 'replaced';
SELECT docid, a FROM t;
DELETE FROM t;
SELECT count(*) FROM t;
SELECT count(*) FROM t_segdir;
SELECT id, hex(value) FROM t_stat;
INSERT INTO t(t) VALUES('integrity-check');
PRAGMA integrity_check;
SELECT total_changes();
",
    );
}

#[test]
fn fts4_temp_and_attached_databases() {
    // (graphitesql writes an empty main database's first page where
    // sqlite3 leaves the file empty: only the output is compared)
    check_with(
        "attached",
        "CREATE VIRTUAL TABLE temp.tt USING fts4(a);
INSERT INTO tt VALUES('temp table text');
SELECT docid, a FROM tt WHERE tt MATCH 'text';
SELECT name FROM temp.sqlite_schema ORDER BY name;
ATTACH '' AS aux;
CREATE VIRTUAL TABLE aux.ta USING fts4(a, b);
INSERT INTO ta VALUES('attached one', 'x');
INSERT INTO aux.ta VALUES('attached two', 'y');
SELECT docid, * FROM ta WHERE ta MATCH 'attached';
SELECT docid, snippet(ta), offsets(ta) FROM aux.ta WHERE ta MATCH 'two';
SELECT level, idx, hex(root) FROM aux.ta_segdir;
CREATE VIRTUAL TABLE aux.taa USING fts4aux(ta);
SELECT * FROM aux.taa;
BEGIN;
INSERT INTO ta VALUES('in txn', 'z');
INSERT INTO tt VALUES('temp in txn');
COMMIT;
SELECT docid FROM ta WHERE ta MATCH 'txn';
SELECT docid FROM tt WHERE tt MATCH 'txn';
PRAGMA aux.integrity_check;
PRAGMA temp.integrity_check;
DROP TABLE aux.ta;
SELECT name FROM aux.sqlite_schema;
DETACH aux;
",
        false,
    );
}

#[test]
fn fts4_automerge_in_transactions() {
    check(
        "automerge",
        "CREATE VIRTUAL TABLE am USING fts4(a);
INSERT INTO am(am) VALUES('automerge=2');
BEGIN;
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<400)
INSERT INTO am SELECT 'alpha' || i || ' beta' || (i%17) || ' gamma ' || (i*13%97)
  || ' delta epsilon zeta eta theta iota kappa' FROM c;
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<400)
INSERT INTO am SELECT 'omega' || i || ' beta' || (i%19) || ' lambda mu nu xi omicron pi rho sigma tau' FROM c;
COMMIT;
SELECT level, idx, start_block, leaves_end_block, end_block, length(root) FROM am_segdir ORDER BY 1, 2;
BEGIN;
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<600)
INSERT INTO am SELECT 'third' || i || ' upsilon phi chi psi ' || (i%23) || ' more words here to fill pages' FROM c;
COMMIT;
SELECT level, idx, start_block, leaves_end_block, end_block, length(root) FROM am_segdir ORDER BY 1, 2;
SELECT id, hex(value) FROM am_stat;
SELECT count(*) FROM am WHERE am MATCH 'beta1*';
INSERT INTO am(am) VALUES('integrity-check');
PRAGMA integrity_check;
",
    );
}
