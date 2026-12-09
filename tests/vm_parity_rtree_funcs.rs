//! Parity gates for the SQL functions of rtree.c — `rtreenode()`,
//! `rtreedepth()`, `rtreecheck()` — and the helper functions of geopoly /
//! fts5 (`geopoly_debug()`, `fts5()`, `fts5_insttoken()`, …), with their
//! `PRAGMA function_list` rows: each script runs through the real `sqlite3`
//! (3.55.0) shell and the `graphitesql` shell with `GRAPHITESQL_VM=1`, on
//! fresh databases, and the two outputs must be identical.

#![cfg(feature = "std")]

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmpdir() -> PathBuf {
    let dir = std::env::temp_dir().join("graphitesql_vm_parity_rtree_funcs");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn tmpdb(tag: &str) -> PathBuf {
    let p = tmpdir().join(format!("{tag}_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

/// Run `script` through `cmd` on `db`: stdout and stderr.
fn run(cmd: &str, db: &PathBuf, unsafe_testing: bool, script: &str) -> String {
    use std::io::Write;
    let mut c = Command::new(cmd);
    if unsafe_testing {
        c.arg("-unsafe-testing");
    }
    c.arg(db);
    c.env("GRAPHITESQL_VM", "1");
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

/// The script with `@AUX@` replaced by a fresh database path for `tag`.
fn with_aux(tag: &str, script: &str) -> (String, PathBuf) {
    let aux = tmpdb(&format!("{tag}_aux"));
    (script.replace("@AUX@", &aux.to_string_lossy()), aux)
}

fn check_with(tag: &str, unsafe_testing: bool, script: &str) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let a = tmpdb(&format!("{tag}_a"));
    let b = tmpdb(&format!("{tag}_b"));
    let (sa, aux_a) = with_aux(&format!("{tag}_a"), script);
    let want = run("sqlite3", &a, unsafe_testing, &sa);
    let (sb, aux_b) = with_aux(&format!("{tag}_b"), script);
    let got = run(env!("CARGO_BIN_EXE_graphitesql"), &b, unsafe_testing, &sb);
    for p in [&a, &b, &aux_a, &aux_b] {
        let _ = std::fs::remove_file(p);
    }
    if want != got {
        let _ = std::fs::write(tmpdir().join(format!("{tag}.sql")), script);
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

fn check(tag: &str, script: &str) {
    check_with(tag, false, script);
}

#[test]
fn rtreenode_and_rtreedepth() {
    check(
        "node_depth",
        "CREATE VIRTUAL TABLE r USING rtree(id,x0,x1,y0,y1,+aux);\n\
         INSERT INTO r VALUES(1,0,1,2,3,'a'),(2,3,4,5,6,'b');\n\
         CREATE VIRTUAL TABLE ri USING rtree_i32(id,x0,x1);\n\
         INSERT INTO ri VALUES(1,5,7);\n\
         CREATE VIRTUAL TABLE re USING rtree(id,x0,x1);\n\
         SELECT rtreenode(2, data), rtreedepth(data) FROM r_node;\n\
         SELECT rtreenode(1, data) FROM ri_node;\n\
         SELECT rtreenode(0, data), rtreenode(6, data), rtreenode('x', data) FROM re_node;\n\
         SELECT rtreenode(2, x'0001000200000000000000013f8000003f800000000000000000000000000000');\n\
         SELECT rtreenode(1, NULL), rtreenode(1, x''), rtreenode(1, x'000000'), \
                rtreenode(1, 'abcd'), rtreenode(1, 1234);\n\
         SELECT rtreenode(1, x'00000001000000000000000a7f800000ff800000');\n\
         SELECT rtreenode(1, x'00000001000000000000000a7fc0000000000001');\n\
         SELECT rtreenode(1, x'000000010000000000000007447a0000461c4000');\n\
         SELECT rtreenode(1, x'0000000200000000000000073f9e0419c2c80000fffffffffffffff9bf800000358637bd');\n\
         SELECT rtreenode(1.9, x'000000010000000000000007447a0000461c4000');\n\
         SELECT rtreedepth(x'0003'), rtreedepth(x'ffff'), rtreedepth(zeroblob(4));\n\
         SELECT rtreedepth(x'00');\n\
         SELECT rtreedepth('abc');\n\
         SELECT rtreedepth(1);\n\
         SELECT rtreedepth(NULL);\n\
         SELECT rtreenode(1);\n\
         SELECT rtreedepth(1, 2);\n",
    );
}

#[test]
fn rtreecheck_tables_and_errors() {
    check(
        "check",
        "CREATE VIRTUAL TABLE r USING rtree(id,x0,x1,y0,y1,+aux);\n\
         INSERT INTO r VALUES(1,0,1,2,3,'a'),(2,3,4,5,6,'b');\n\
         CREATE VIRTUAL TABLE ri USING rtree_i32(id,x0,x1);\n\
         CREATE VIRTUAL TABLE re USING rtree(id,x0,x1);\n\
         INSERT INTO ri VALUES(1,5,7);\n\
         CREATE TABLE t1(a); CREATE TABLE t3(a,b,c); INSERT INTO t3 VALUES(1,2,3);\n\
         CREATE VIEW v AS SELECT 1 a, 2 b, 3 c;\n\
         SELECT rtreecheck('r');\n\
         SELECT rtreecheck('main', 'r');\n\
         SELECT rtreecheck('MAIN', 'R');\n\
         SELECT rtreecheck('ri'), rtreecheck('re');\n\
         SELECT rtreecheck(x'72');\n\
         SELECT rtreecheck('nosuch');\n\
         SELECT rtreecheck('t1');\n\
         SELECT rtreecheck('t3');\n\
         SELECT rtreecheck('v');\n\
         SELECT rtreecheck();\n\
         SELECT rtreecheck('a', 'b', 'c');\n\
         SELECT rtreecheck(NULL);\n\
         SELECT rtreecheck('nosuchdb', 'r');\n\
         SELECT rtreecheck('temp', 'r');\n\
         CREATE VIRTUAL TABLE g USING geopoly(a, b);\n\
         INSERT INTO g(_shape, a) VALUES(geopoly_regular(0,0,1,5), 'x');\n\
         SELECT rtreecheck('g');\n\
         CREATE TABLE log(x);\n\
         INSERT INTO log SELECT rtreecheck('r');\n\
         INSERT INTO log VALUES(rtreecheck('main', 'r'));\n\
         SELECT * FROM log;\n\
         SELECT count(*) FROM r WHERE rtreecheck('r') = 'ok';\n\
         EXPLAIN SELECT rtreecheck('r');\n",
    );
}

#[test]
fn rtreecheck_attached_and_temp() {
    check(
        "check_schemas",
        "ATTACH '@AUX@' AS aux;\n\
         CREATE VIRTUAL TABLE aux.ra USING rtree(id, a, b);\n\
         INSERT INTO aux.ra VALUES(1, 1, 2);\n\
         SELECT rtreecheck('aux', 'ra');\n\
         SELECT rtreecheck('ra');\n\
         CREATE VIRTUAL TABLE temp.rt USING rtree(id, a, b);\n\
         INSERT INTO rt VALUES(1, 1, 2);\n\
         SELECT rtreecheck('temp', 'rt');\n\
         SELECT rtreecheck('temp', 'ra');\n",
    );
}

#[test]
fn rtreecheck_corrupt_shadow_tables() {
    check_with(
        "check_corrupt",
        true,
        "CREATE VIRTUAL TABLE r USING rtree(id,x0,x1,y0,y1,+aux);\n\
         INSERT INTO r VALUES(1,0,1,2,3,'a'),(2,3,4,5,6,'b');\n\
         CREATE VIRTUAL TABLE ri USING rtree_i32(id,x0,x1);\n\
         INSERT INTO ri VALUES(1,5,7),(2,8,9);\n\
         SELECT rtreecheck('r');\n\
         UPDATE r_node SET data=x'00000001' WHERE nodeno=1;\n\
         SELECT rtreecheck('r');\n\
         UPDATE r_node SET data=x'00' WHERE nodeno=1;\n\
         SELECT rtreecheck('r');\n\
         UPDATE r_node SET data=x'0001000200000000000000013f8000003f800000000000000000000000000000' WHERE nodeno=1;\n\
         SELECT rtreecheck('r');\n\
         UPDATE r_node SET data=x'002a0000' WHERE nodeno=1;\n\
         SELECT rtreecheck('r');\n\
         UPDATE ri_node SET data=x'00000002000000000000000100000009000000070000000000000002000000080000000a' WHERE nodeno=1;\n\
         SELECT rtreecheck('ri');\n\
         DELETE FROM ri_rowid WHERE rowid=2;\n\
         INSERT INTO ri_parent VALUES(5,1);\n\
         SELECT rtreecheck('ri');\n\
         UPDATE ri_rowid SET nodeno=7 WHERE rowid=1;\n\
         SELECT rtreecheck('ri');\n\
         DELETE FROM r_node;\n\
         SELECT rtreecheck('r');\n\
         DROP TABLE r_rowid;\n\
         SELECT rtreecheck('r');\n",
    );
}

#[test]
fn geopoly_and_fts5_helpers() {
    let mut script = String::from(
        "SELECT geopoly_debug(geopoly_regular(0,0,1,4)), geopoly_debug(NULL);\n\
         SELECT geopoly_debug();\n",
    );
    if cfg!(feature = "fts5") {
        script.push_str(
            "SELECT fts5(1), fts5(NULL), fts5_insttoken('x'), typeof(fts5_insttoken(1));\n\
             SELECT fts5_get_locale(1, 2);\n\
             SELECT typeof(fts5_locale(NULL, 'abc')), fts5_locale('', 'abc'), \
                    fts5_locale(NULL, NULL) IS NULL;\n\
             SELECT substr(fts5_source_id(), 1, 6);\n\
             SELECT fts5();\n",
        );
    }
    check("helpers", &script);
}

#[test]
fn function_list_rows() {
    let mut script = String::from(
        "SELECT name, builtin, type, enc, narg, flags FROM pragma_function_list \
         WHERE name LIKE 'rtree%' OR name = 'geopoly_debug' ORDER BY 1, 5;\n",
    );
    if cfg!(feature = "fts5") {
        script.push_str(
            "SELECT name, builtin, type, enc, narg, flags FROM pragma_function_list \
             WHERE name LIKE 'fts5%' ORDER BY 1, 5;\n",
        );
    }
    check("function_list", &script);
}
