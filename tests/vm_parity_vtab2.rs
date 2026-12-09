//! Parity gates for non-eponymous virtual tables on the VM: CREATE / DROP
//! / ALTER … RENAME of a virtual table, DML through `OP_VUpdate`,
//! `PRAGMA integrity_check` through `OP_VCheck`, and the `rtree`,
//! `rtree_i32`, `dbstat` and `sqlite_dbpage` modules.
//!
//! Each script runs through the real `sqlite3` (3.55.0) shell and the
//! `graphitesql` shell with `GRAPHITESQL_VM=1`, on fresh databases, and the
//! two outputs must be identical — results, error messages, `EXPLAIN` /
//! `EXPLAIN QUERY PLAN` (the `vtab:<address>` P4 normalized) and, for
//! R-Tree, the raw shadow-table content (`%_node` blobs, `%_rowid`,
//! `%_parent`) after the writes.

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
    let dir = std::env::temp_dir().join("graphitesql_vm_parity_vtab2");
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

const RTREE_SHADOW: &str = "
SELECT nodeno, hex(data) FROM r_node ORDER BY nodeno;
SELECT * FROM r_parent ORDER BY 1;
SELECT * FROM r_rowid ORDER BY 1;
PRAGMA integrity_check;
";

#[test]
fn rtree_writes_and_shadow_tables() {
    let script = format!(
        "
CREATE VIRTUAL TABLE r USING rtree(id, x0, x1, y0, y1);
SELECT last_insert_rowid();
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<600)
INSERT INTO r SELECT i, i*1.5, i*1.5+(i%7), (i*37)%101, (i*37)%101 + (i%5) FROM c;
DELETE FROM r WHERE id%3=0;
SELECT last_insert_rowid(), changes();
UPDATE r SET x1=x1+10 WHERE id%5=1;
INSERT INTO r(x0,x1,y0,y1) VALUES(1,2,3,4);
SELECT last_insert_rowid();
INSERT OR REPLACE INTO r VALUES(8, 1,1,1,1);
INSERT INTO r VALUES(10, 1,1,1,1);
INSERT INTO r VALUES(13, 2,1,1,1);
INSERT OR IGNORE INTO r VALUES(14, 1,1,1,1);
INSERT INTO r VALUES(1000, 0.1, 0.3, -0.1, 1e10);
SELECT * FROM r WHERE id IN (8, 14, 1000);
DELETE FROM r WHERE x0 < 300;
{RTREE_SHADOW}
SELECT schema_version FROM pragma_schema_version;
"
    );
    check("rtree_writes", &[], None, &script);
}

#[test]
fn rtree_queries_and_plans() {
    let script = "
CREATE VIRTUAL TABLE r USING rtree(id, x0, x1, y0, y1, z0, z1, +name, +extra);
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<1500)
INSERT INTO r SELECT i, (i*7919)%1000/3.0, (i*7919)%1000/3.0+(i%13), (i*104729)%997,
  (i*104729)%997 + (i%5)*0.1, -i, -i+1e-7, 'n'||i, x'00ff' FROM c;
UPDATE r SET name=upper(name) WHERE id%3=1;
SELECT id, x0, name FROM r WHERE x0>100 AND x0<120 AND y0>=10;
SELECT count(*) FROM r WHERE y1 < 500 AND z0 > -2000;
SELECT count(*) FROM r WHERE x0 > NULL;
SELECT count(*) FROM r WHERE x0 < 'abc';
SELECT count(*) FROM r WHERE x0 > 'abc';
SELECT count(*) FROM r WHERE x0 > 1e300 OR id=4;
SELECT * FROM r WHERE id = 4.0;
SELECT * FROM r WHERE id = 4.5;
SELECT * FROM r WHERE id = '20';
SELECT r.id, s.id FROM r, r AS s WHERE r.id = s.id + 1 AND s.x0 < 5;
EXPLAIN QUERY PLAN SELECT * FROM r WHERE x0>1 AND y1<2;
EXPLAIN QUERY PLAN SELECT * FROM r WHERE id=5;
EXPLAIN QUERY PLAN SELECT * FROM r, r AS s WHERE r.x0 = s.id;
EXPLAIN SELECT * FROM r WHERE x0>1 AND y1<2 AND z0=3;
EXPLAIN UPDATE r SET x0=1 WHERE id=4;
EXPLAIN DELETE FROM r WHERE x0<5;
EXPLAIN INSERT INTO r VALUES(1,2,3,4,5,6,7,8,9);
PRAGMA integrity_check;
UPDATE r_node SET data = zeroblob(length(data)) WHERE nodeno=(SELECT max(nodeno) FROM r_node);
PRAGMA integrity_check;
";
    check("rtree_queries", &[], None, script);
}

#[test]
fn rtree_i32_and_ddl() {
    let script = format!(
        "
CREATE TABLE t(a);
CREATE VIRTUAL TABLE r USING rtree_i32(id, a, b, +aux, +b2);
EXPLAIN CREATE VIRTUAL TABLE q USING rtree(id, a, b);
EXPLAIN DROP TABLE r;
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<200)
INSERT INTO r SELECT i, i*3.7, i*3.7+5e9, i, 'x'||i FROM c;
DELETE FROM r WHERE id BETWEEN 50 AND 120;
{RTREE_SHADOW}
SELECT rowid, * FROM sqlite_master;
PRAGMA schema_version;
EXPLAIN ALTER TABLE r RENAME TO \"q x\";
ALTER TABLE r RENAME TO \"q x\";
SELECT rowid, * FROM sqlite_master;
SELECT count(*), sum(a), sum(b) FROM \"q x\" WHERE a > 100;
DROP TABLE \"q x\";
SELECT rowid, * FROM sqlite_master;
CREATE VIRTUAL TABLE e1 USING rtree(id);
CREATE VIRTUAL TABLE e2 USING rtree(id, a);
CREATE VIRTUAL TABLE e3 USING rtree(id, a, b, +c, d);
CREATE VIRTUAL TABLE e4 USING rtree(id, a, b, c, d, e, f, g, h, i, j, k, l);
PRAGMA integrity_check;
"
    );
    check("rtree_ddl", &[], None, &script);
}

#[test]
fn dbstat_and_dbpage() {
    let setup = "
CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);
CREATE INDEX tb ON t(b);
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<400)
INSERT INTO t SELECT i, printf('%.*c', i%300, 'x') FROM c;
";
    let script = "
SELECT * FROM dbstat ORDER BY name, path;
SELECT name, sum(pgsize) FROM dbstat GROUP BY name ORDER BY 1;
SELECT * FROM dbstat('main', 1);
CREATE VIRTUAL TABLE temp.s USING dbstat(main);
SELECT name, pageno FROM s WHERE name='tb';
EXPLAIN QUERY PLAN SELECT * FROM dbstat WHERE name='t' AND aggregate=1;
SELECT pgno, length(data) FROM sqlite_dbpage;
SELECT pgno FROM sqlite_dbpage('main') WHERE pgno=2;
UPDATE sqlite_dbpage SET data=data WHERE pgno=4;
PRAGMA page_count;
DROP TABLE s;
";
    check("dbstat", &["--unsafe-testing"], Some(setup), script);
}
