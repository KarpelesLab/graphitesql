//! Parity gates for the `geopoly` module on the VM (geopoly.c): CREATE /
//! DROP / ALTER … RENAME of a geopoly table, its DML through `OP_VUpdate`
//! (`_shape` and auxiliary-column changes, rowid changes, conflict modes),
//! overlap / within / rowid / full-scan queries — the
//! `geopoly_overlap(_shape, ?)` and `geopoly_within(_shape, ?)` constraints
//! reach `xBestIndex` through `xFindFunction`, and the calls run the
//! module's overloads —, the geopoly SQL functions and the
//! `geopoly_group_bbox` aggregate.
//!
//! Each script runs through the real `sqlite3` (3.55.0) shell and the
//! `graphitesql` shell with `GRAPHITESQL_VM=1`, on fresh databases, and the
//! two outputs must be identical — results, error messages, `EXPLAIN` /
//! `EXPLAIN QUERY PLAN` (the `vtab:<address>` P4 normalized) and the raw
//! shadow-table content (`%_node` blobs, `%_rowid`, `%_parent`) after the
//! writes.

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
    let dir = std::env::temp_dir().join("graphitesql_vm_parity_geopoly");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{tag}_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

/// Run `script` through `cmd` on `db`; stdout and stderr, `vtab:` P4s
/// normalized.
fn run(cmd: &str, vm: bool, args: &[&str], db: &PathBuf, script: &str) -> String {
    use std::io::Write;
    let mut c = Command::new(cmd);
    c.args(args).arg(db);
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

/// The script's output from both shells on fresh databases (or, with
/// `setup`, on copies of a database `sqlite3` built with it — for modules
/// that report the b-tree layout, which is not part of the file format).
fn check(tag: &str, args: &[&str], setup: Option<&str>, script: &str) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let a = tmpdb(&format!("{tag}_a"));
    let b = tmpdb(&format!("{tag}_b"));
    if let Some(s) = setup {
        run("sqlite3", false, &[], &a, s);
        std::fs::copy(&a, &b).unwrap();
    }
    let want = run("sqlite3", false, args, &a, script);
    let got = run(env!("CARGO_BIN_EXE_graphitesql"), true, args, &b, script);
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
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
}

const SHADOW: &str = "
SELECT nodeno, hex(data) FROM g_node ORDER BY nodeno;
SELECT * FROM g_parent ORDER BY 1;
SELECT rowid, nodeno, hex(a0), typeof(a0), a1, a2 FROM g_rowid ORDER BY 1;
PRAGMA integrity_check;
";

#[test]
fn geopoly_writes_and_shadow_tables() {
    let script = format!(
        "
CREATE VIRTUAL TABLE g USING geopoly(name, val);
SELECT last_insert_rowid();
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<400)
INSERT INTO g(_shape, name, val) SELECT geopoly_regular((i*37)%100, (i*53)%100,
  1+(i%5), 3+(i%7)), 'n'||i, i*1.5 FROM c;
SELECT last_insert_rowid(), changes();
INSERT INTO g(rowid, _shape, name) VALUES(1000, '[[0,0],[10,0],[10,10],[0,10],[0,0]]', 'square');
INSERT INTO g VALUES(geopoly_blob('[[1,1],[2,1],[2,2],[1,1]]'), 'blob', x'00ff');
INSERT INTO g(_shape) VALUES(x'000000033f8000003f800000400000003f8000004000000040000000');
SELECT last_insert_rowid();
UPDATE g SET val = val + 1 WHERE rowid % 7 = 0;
UPDATE g SET _shape = geopoly_xform(_shape, 1, 0, 0, 1, 5, 5) WHERE rowid % 11 = 0;
UPDATE g SET _shape = ' [ [0,0] , [3,0], [3,3] ,[0,0] ] ', name = 'json' WHERE rowid = 12;
UPDATE g SET rowid = rowid + 5000 WHERE rowid % 13 = 0;
UPDATE g SET rowid = 6000, _shape = geopoly_regular(1,1,1,4) WHERE rowid = 17;
DELETE FROM g WHERE rowid % 3 = 0;
SELECT changes();
INSERT INTO g(rowid, _shape) VALUES(1000, '[[0,0],[1,0],[1,1],[0,0]]');
INSERT OR REPLACE INTO g(rowid, _shape, name) VALUES(1000, '[[0,0],[1,0],[1,1],[0,0]]', 'repl');
INSERT OR IGNORE INTO g(rowid, _shape) VALUES(1000, '[[5,5],[6,5],[6,6],[5,5]]');
UPDATE g SET rowid = 1000 WHERE rowid = 4;
UPDATE OR REPLACE g SET rowid = 1000 WHERE rowid = 5;
INSERT INTO g(_shape) VALUES('junk');
INSERT INTO g(_shape) VALUES(NULL);
INSERT INTO g(_shape) VALUES(x'0100');
UPDATE g SET _shape = 5 WHERE rowid = 7;
SELECT rowid, name, val, geopoly_json(_shape) FROM g
  WHERE rowid IN (1, 2, 7, 12, 1000, 1001, 1002, 5013, 6000);
SELECT count(*), sum(val), sum(geopoly_area(_shape)) FROM g;
{SHADOW}
DELETE FROM g WHERE rowid > 100;
{SHADOW}
"
    );
    check("geopoly_writes", &[], None, &script);
}

#[test]
fn geopoly_queries_and_plans() {
    let script = "
CREATE VIRTUAL TABLE g USING geopoly(name);
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<1200)
INSERT INTO g(_shape, name) SELECT geopoly_regular((i*7919)%1000/10.0, (i*104729)%997/10.0,
  0.5+(i%9)/4.0, 3+(i%5)), 'n'||i FROM c;
SELECT rowid, name FROM g
  WHERE geopoly_overlap(_shape, '[[10,10],[20,10],[20,20],[10,20],[10,10]]') ORDER BY rowid;
SELECT rowid, name FROM g WHERE geopoly_within(_shape, geopoly_regular(50, 50, 10, 32)) ORDER BY rowid;
SELECT count(*) FROM g WHERE GEOPOLY_OVERLAP(_shape, geopoly_bbox(geopoly_regular(30, 70, 8, 5)));
SELECT count(*) FROM g WHERE geopoly_within(_shape, geopoly_regular(30, 70, 8, 5)) = 1;
SELECT count(*) FROM g WHERE geopoly_overlap(_shape, geopoly_regular(30, 70, 8, 5)) > 1;
SELECT rowid, name, geopoly_svg(_shape, 'fill=red') FROM g WHERE rowid = 77;
SELECT rowid, name FROM g WHERE rowid = 77.0;
SELECT rowid, name FROM g WHERE rowid = '78';
SELECT rowid FROM g WHERE rowid = 77.5;
SELECT count(*) FROM g WHERE name LIKE 'n1%';
SELECT geopoly_json(geopoly_group_bbox(_shape)) FROM g;
SELECT rowid % 4, geopoly_json(geopoly_group_bbox(_shape)), count(*) FROM g WHERE rowid < 300 GROUP BY 1;
SELECT geopoly_group_bbox(_shape) FROM g WHERE rowid < 0;
SELECT a.rowid, b.rowid FROM g AS a, g AS b
  WHERE a.rowid < 15 AND geopoly_overlap(b._shape, a._shape) AND b.rowid <> a.rowid ORDER BY 1, 2;
SELECT a.rowid, b.rowid FROM g AS a, g AS b
  WHERE a.rowid < 10 AND geopoly_within(a._shape, b._shape) ORDER BY 1, 2;
SELECT rowid FROM g WHERE geopoly_overlap(_shape, 'junk');
SELECT rowid FROM g WHERE geopoly_overlap(_shape, NULL);
SELECT rowid FROM g WHERE geopoly_within(_shape, 42);
SELECT count(*) FROM g WHERE geopoly_contains_point(_shape, 50, 50);
EXPLAIN QUERY PLAN SELECT * FROM g WHERE geopoly_overlap(_shape, '[[0,0],[1,0],[1,1],[0,0]]');
EXPLAIN QUERY PLAN SELECT * FROM g WHERE geopoly_within(_shape, '[[0,0],[1,0],[1,1],[0,0]]');
EXPLAIN QUERY PLAN SELECT * FROM g WHERE rowid = 5;
EXPLAIN QUERY PLAN SELECT * FROM g WHERE name = 'x';
EXPLAIN QUERY PLAN SELECT a.rowid FROM g AS a, g AS b WHERE geopoly_overlap(b._shape, a._shape);
EXPLAIN SELECT rowid, name FROM g WHERE geopoly_overlap(_shape, '[[0,0],[1,0],[1,1],[0,0]]');
EXPLAIN SELECT rowid, name FROM g WHERE geopoly_within(_shape, ?1) AND name > 'n5';
EXPLAIN SELECT geopoly_area(_shape) FROM g WHERE rowid = 5;
EXPLAIN SELECT geopoly_group_bbox(_shape) FROM g;
EXPLAIN SELECT a.rowid FROM g AS a, g AS b WHERE geopoly_overlap(b._shape, a._shape);
EXPLAIN UPDATE g SET name = 'x' WHERE rowid = 4;
EXPLAIN UPDATE g SET _shape = geopoly_xform(_shape, 1, 0, 0, 1, 1, 1)
  WHERE geopoly_within(_shape, '[[0,0],[9,0],[9,9],[0,0]]');
EXPLAIN DELETE FROM g WHERE geopoly_overlap(_shape, '[[0,0],[9,0],[9,9],[0,0]]');
EXPLAIN INSERT INTO g VALUES('[[0,0],[9,0],[9,9],[0,0]]', 'x');
UPDATE g SET name = upper(name) WHERE geopoly_overlap(_shape, '[[0,0],[30,0],[30,30],[0,0]]');
DELETE FROM g WHERE geopoly_within(_shape, '[[50,50],[100,50],[100,100],[50,100],[50,50]]');
SELECT count(*), max(name) FROM g;
SELECT nodeno, hex(data) FROM g_node ORDER BY nodeno;
SELECT * FROM g_parent ORDER BY 1;
SELECT rowid, nodeno, hex(a0), a1 FROM g_rowid ORDER BY 1;
PRAGMA integrity_check;
";
    check("geopoly_queries", &[], None, script);
}

#[test]
fn geopoly_ddl() {
    let script = "
CREATE TABLE t(a);
EXPLAIN CREATE VIRTUAL TABLE q USING geopoly(a, b);
CREATE VIRTUAL TABLE g USING geopoly(a, b);
CREATE VIRTUAL TABLE h USING geopoly();
CREATE VIRTUAL TABLE IF NOT EXISTS g USING geopoly(x);
INSERT INTO h VALUES('[[0,0],[1,0],[1,1],[0,0]]');
INSERT INTO g(_shape, a, b) VALUES('[[0,0],[1,0],[1,1],[0,0]]', 1, 2),
  (geopoly_regular(0,0,1,5), 'x', NULL);
SELECT rowid, *, typeof(_shape) FROM g;
SELECT rowid, geopoly_json(_shape) FROM h;
SELECT rowid, * FROM sqlite_master;
EXPLAIN DROP TABLE h;
EXPLAIN ALTER TABLE g RENAME TO \"q x\";
ALTER TABLE g RENAME TO \"q x\";
SELECT rowid, * FROM sqlite_master;
SELECT rowid, a FROM \"q x\" WHERE geopoly_overlap(_shape, '[[0,0],[1,0],[1,1],[0,0]]');
SELECT nodeno, hex(data) FROM \"q x_node\";
DROP TABLE h;
DROP TABLE \"q x\";
SELECT rowid, * FROM sqlite_master;
PRAGMA integrity_check;
";
    check("geopoly_ddl", &[], None, script);
}

#[test]
fn geopoly_functions() {
    let script = "
SELECT geopoly_json('[[0,0],[1,0],[1,1],[0,0]]'), geopoly_json(' [ [ 1.5e0 , -2 ] , [3,4,5],[1.5,-2]]');
SELECT geopoly_json('[[0,0],[1,0],[1,1],[0,1]]'), geopoly_json('[[0,0],[1,0],[0,0]]'),
  geopoly_json('[[0,0],[1,0],[1,1],[0,0],]');
SELECT geopoly_json('[[0,0],[1,0],[1,1],[0,0]] x'), geopoly_json('[[00,0],[1,0],[1,1],[00,0]]'),
  geopoly_json(42), geopoly_json(NULL);
SELECT hex(geopoly_blob('[[0,0],[1,0],[1,1],[0,0]]')),
  hex(geopoly_blob(x'000000033f8000003f800000400000003f8000004000000040000000'));
SELECT geopoly_blob(x'0100'), geopoly_blob(x'02000003000000000000000000000000000000000000000000000000');
SELECT geopoly_area('[[0,0],[1,0],[1,1],[0,0]]'), geopoly_area('[[0,0],[1,1],[1,0],[0,0]]'),
  geopoly_area(geopoly_regular(0,0,1,100));
SELECT geopoly_json(geopoly_ccw('[[0,0],[1,1],[1,0],[0,0]]')), geopoly_json(geopoly_ccw('[[0,0],[1,0],[1,1],[0,0]]'));
SELECT geopoly_json(geopoly_bbox(geopoly_regular(3, 4, 2, 7))), geopoly_bbox(NULL);
SELECT geopoly_svg('[[0,0],[1,0],[1,1],[0,0]]'),
  geopoly_svg('[[0,0],[1.25,0],[1,1e10],[0,0]]', 'a=1', NULL, '', 2, 3.5);
SELECT geopoly_svg(), geopoly_svg(NULL, 'x');
SELECT geopoly_json(geopoly_xform('[[0,0],[1,0],[1,1],[0,0]]', 0.5, 0.25, -1, 2, 10, '3'));
SELECT geopoly_json(geopoly_regular(0, 0, 1, 3)), geopoly_json(geopoly_regular(NULL, 1, 2, 4)),
  geopoly_regular(0,0,0,4), geopoly_regular(0,0,1,2), geopoly_regular(0,0,1e300,5);
SELECT length(geopoly_regular(1, 2, 3, 5000)), length(geopoly_regular(1, 2, 3, '10'));
SELECT geopoly_contains_point('[[0,0],[2,0],[2,2],[0,0]]', 1, 0.5),
  geopoly_contains_point('[[0,0],[2,0],[2,2],[0,0]]', 1, 1),
  geopoly_contains_point('[[0,0],[2,0],[2,2],[0,0]]', 3, 1),
  geopoly_contains_point('[[0,0],[2,0],[2,2],[0,0]]', 0, 0);
SELECT geopoly_overlap('[[0,0],[2,0],[2,2],[0,0]]', '[[1,0],[3,0],[3,2],[1,0]]'),
  geopoly_overlap('[[0,0],[2,0],[2,2],[0,0]]', '[[0,0],[2,0],[2,2],[0,0]]'),
  geopoly_overlap('[[0,0],[1,0],[1,1],[0,0]]', '[[5,5],[6,5],[6,6],[5,5]]');
SELECT geopoly_overlap(geopoly_regular(0,0,10,20), geopoly_regular(0,0,1,6)),
  geopoly_overlap(geopoly_regular(0,0,1,6), geopoly_regular(0,0,10,20)),
  geopoly_overlap(NULL, '[[0,0],[1,0],[1,1],[0,0]]');
SELECT geopoly_within(geopoly_regular(0,0,1,6), geopoly_regular(0,0,10,20)),
  geopoly_within(geopoly_regular(0,0,10,20), geopoly_regular(0,0,1,6)),
  geopoly_within('[[0,0],[2,0],[2,2],[0,0]]', '[[0,0],[2,0],[2,2],[0,0]]');
SELECT geopoly_debug(1);
SELECT geopoly_json(geopoly_group_bbox(s)) FROM (SELECT geopoly_regular(value, value*2, 1, 4) AS s
  FROM generate_series(1, 5) UNION ALL SELECT 'junk' UNION ALL SELECT NULL);
SELECT geopoly_group_bbox(x) FROM (SELECT 1 AS x UNION ALL SELECT NULL);
EXPLAIN SELECT geopoly_area(?1), geopoly_svg(?1, ?2, ?3);
EXPLAIN SELECT geopoly_group_bbox(value) FROM generate_series(1, 3);
";
    check("geopoly_functions", &[], None, script);
}

#[test]
fn geopoly_self_insert_rowids_and_rollback() {
    let script = "
CREATE VIRTUAL TABLE g USING geopoly(a);
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<60)
INSERT INTO g(_shape, a) SELECT geopoly_regular(i, i%7, 2, 4), i FROM c;
INSERT INTO g(_shape, a) SELECT geopoly_xform(_shape, 1, 0, 0, 1, 0.5, 0.5), a+100 FROM g WHERE rowid < 30;
EXPLAIN INSERT INTO g(_shape, a) SELECT _shape, a FROM g WHERE rowid < 30;
INSERT INTO g(rowid, _shape) VALUES('abc', '[[0,0],[1,0],[1,1],[0,0]]');
INSERT INTO g(rowid, _shape) VALUES(2.5, '[[0,0],[1,0],[1,1],[0,0]]');
INSERT INTO g(rowid, _shape) VALUES('77', '[[0,0],[1,0],[1,1],[0,0]]');
UPDATE g SET a = a * 2 WHERE geopoly_within(_shape, '[[0,0],[30,0],[30,30],[0,30],[0,0]]');
SELECT changes();
BEGIN;
DELETE FROM g WHERE a > 100;
ROLLBACK;
SELECT count(*), sum(a) FROM g;
SELECT rowid, a FROM g WHERE geopoly_overlap(_shape, geopoly_regular(10, 3, 1, 6)) ORDER BY 1;
SELECT nodeno, hex(data) FROM g_node ORDER BY nodeno;
SELECT * FROM g_parent ORDER BY 1;
SELECT rowid, nodeno, hex(a0), a1 FROM g_rowid ORDER BY 1;
";
    check("geopoly_self_insert", &[], None, script);
}
