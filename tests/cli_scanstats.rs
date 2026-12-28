//! `.scanstats on|est` (`sqlite3_stmt_scanstatus_v2` through the shell's
//! `QRF_STYLE_Stats` / `QRF_STYLE_StatsEst` output), differential against
//! the `sqlite3` 3.55.0 shell.
//!
//! The "Cycles" column is a CPU cycle count in SQLite (an instruction count
//! in graphitesql), so the cycle figure and its percentage are normalized
//! away (with the padding before them, which depends on the figure's
//! width); everything else — the plan tree, the header's indentation, the
//! loop and row counters and, with `est`, the planner's estimates — must
//! match byte for byte.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn run(bin: &str, script: &str) -> String {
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
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str("--stderr--\n");
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

/// Replace each "<spaces><cycles><spaces><pct>%" of a stats line by " C P%".
fn normalize(s: &str) -> String {
    let mut out = String::new();
    for line in s.lines() {
        let b = line.as_bytes();
        let mut res: Vec<u8> = Vec::new();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' {
                // Back over the percentage digits, the spaces, the cycle
                // figure (digits, '.', a K/M/G/T/P/E suffix), the spaces.
                let mut j = res.len();
                let digits_end = j;
                while j > 0 && res[j - 1].is_ascii_digit() {
                    j -= 1;
                }
                let ok_pct = j < digits_end;
                let mut k = j;
                while k > 0 && res[k - 1] == b' ' {
                    k -= 1;
                }
                let fig_end = k;
                while k > 0 && (res[k - 1].is_ascii_digit() || b".KMGTPE".contains(&res[k - 1])) {
                    k -= 1;
                }
                if ok_pct && k < fig_end && j > fig_end && res[k].is_ascii_digit() {
                    while k > 0 && res[k - 1] == b' ' {
                        k -= 1;
                    }
                    res.truncate(k);
                    res.extend_from_slice(b" C P%");
                    i += 1;
                    continue;
                }
            }
            res.push(b[i]);
            i += 1;
        }
        out.push_str(&String::from_utf8_lossy(&res));
        out.push('\n');
    }
    out
}

const SETUP: &str = "
CREATE TABLE t1(a INTEGER PRIMARY KEY, b, c);
CREATE INDEX t1b ON t1(b);
CREATE TABLE t2(x, y);
CREATE TABLE t3(p, q);
INSERT INTO t1 SELECT value, value % 7, value * 2 FROM generate_series(1, 200);
INSERT INTO t2 SELECT value % 10, value FROM generate_series(1, 50);
INSERT INTO t3 SELECT value % 5, value FROM generate_series(1, 30);
";

fn assert_same(label: &str, body: &str) {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let script = format!("{SETUP}{body}");
    let s = normalize(&run("sqlite3", &script));
    let g = normalize(&run(env!("CARGO_BIN_EXE_graphitesql"), &script));
    assert_eq!(s, g, "{label}: .scanstats output differs\nscript:\n{body}");
}

#[test]
fn scanstats_full_scan() {
    assert_same(
        "full-scan",
        ".scanstats on\nSELECT * FROM t2 WHERE y > 45;\nSELECT count(*) FROM t1;\nSELECT 1;\n",
    );
}

#[test]
fn scanstats_index_seek() {
    assert_same(
        "index-seek",
        ".scanstats on\nSELECT * FROM t1 WHERE b = 3;\nSELECT c FROM t1 WHERE a BETWEEN 10 AND 14;\n\
         SELECT count(*) FROM t1 WHERE b IN (1, 2, 3);\nSELECT count(*) FROM t1 WHERE b = 3 OR a = 10;\n",
    );
}

#[test]
fn scanstats_join() {
    assert_same(
        "join",
        ".scanstats on\nSELECT t1.a, t2.y FROM t1, t2 WHERE t1.a = t2.x;\n\
         SELECT count(*) FROM t1 LEFT JOIN t2 ON t1.a = t2.x;\n\
         SELECT count(*) FROM t2, t3 WHERE t2.x = t3.p;\n",
    );
}

#[test]
fn scanstats_subquery() {
    assert_same(
        "subquery",
        ".scanstats on\nSELECT a FROM t1 WHERE a IN (SELECT x FROM t2) ORDER BY c DESC LIMIT 3;\n\
         SELECT (SELECT max(q) FROM t3 WHERE p = t2.x) FROM t2 LIMIT 2;\n\
         SELECT * FROM t2 WHERE EXISTS (SELECT 1 FROM t3 WHERE t3.p = t2.x) LIMIT 2;\n\
         WITH c(v) AS MATERIALIZED (SELECT x FROM t2) SELECT count(*) FROM c, c AS d;\n\
         SELECT * FROM (SELECT x FROM t2 ORDER BY y LIMIT 2);\n",
    );
}

#[test]
fn scanstats_sort() {
    assert_same(
        "sort",
        ".scanstats on\nSELECT * FROM t2 ORDER BY y DESC LIMIT 3;\n\
         SELECT b, count(*) FROM t1 GROUP BY b ORDER BY 2;\n\
         SELECT y % 3, count(*) FROM t2 GROUP BY 1;\n\
         SELECT DISTINCT x FROM t2 ORDER BY x DESC LIMIT 3;\n\
         SELECT a FROM t1 WHERE a < 3 UNION SELECT x FROM t2 WHERE y < 3;\n",
    );
}

/// `.scanstats est` adds the planner's estimates (deterministic).
#[test]
fn scanstats_est() {
    assert_same(
        "est",
        ".scanstats est\nSELECT * FROM t1 WHERE b = 3 ORDER BY c;\n\
         SELECT t1.a, t2.y FROM t1, t2 WHERE t1.a = t2.x;\n\
         SELECT x, sum(y) OVER (PARTITION BY x ORDER BY y) FROM t2 LIMIT 3;\n\
         WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT * FROM r;\n\
         SELECT value FROM json_each('[1,2,3]');\n",
    );
}

/// Writes, DDL (whose nested statements have plans), EXPLAIN QUERY PLAN
/// (compiled, never run) and turning it off again.
#[test]
fn scanstats_dml_ddl_eqp() {
    assert_same(
        "dml-ddl-eqp",
        ".scanstats on\nUPDATE t1 SET c = c + 1 WHERE b = 2;\nDELETE FROM t2 WHERE y = 7;\n\
         INSERT INTO t3 SELECT * FROM t3 WHERE p = 1;\nCREATE TABLE t4(z);\nCREATE INDEX t4z ON t4(z);\n\
         EXPLAIN QUERY PLAN SELECT * FROM t1 WHERE b = 3;\nDROP TABLE t4;\n\
         .scanstats off\nSELECT * FROM t1 WHERE b = 3 LIMIT 1;\n",
    );
}

/// Replace the cycles column ("<figure> (<pct>%)") of each instruction
/// line of a `.scanstats vm` listing by "C", with the padding around it.
fn normalize_vm(s: &str) -> String {
    let mut out = String::new();
    for line in s.lines() {
        let addr_end = line.find(' ').unwrap_or(line.len());
        let is_op = addr_end > 0 && line[..addr_end].bytes().all(|b| b.is_ascii_digit());
        match (is_op, line.find("%)")) {
            (true, Some(p)) => {
                out.push_str(&line[..addr_end]);
                out.push_str(" C ");
                out.push_str(line[p + 2..].trim_start());
            }
            _ => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

fn assert_same_vm(label: &str, body: &str) {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let script = format!("{SETUP}{body}");
    let s = normalize_vm(&run("sqlite3", &script));
    let g = normalize_vm(&run(env!("CARGO_BIN_EXE_graphitesql"), &script));
    assert!(
        s.contains("nexec"),
        "{label}: no listing from sqlite3:\n{s}"
    );
    assert_eq!(
        s, g,
        "{label}: .scanstats vm output differs\nscript:\n{body}"
    );
}

/// `.scanstats vm`: the bytecode listing of each statement with the run
/// count of every instruction (the nexec column; P1 of OP_Init counts the
/// runs, the instructions that rewrite themselves when they run show the
/// rewritten form), the loop indentation of the EXPLAIN listing, a DDL
/// statement listed as compiled before it ran, and turning it off.
#[test]
fn scanstats_vm() {
    assert_same_vm(
        "vm",
        ".scanstats vm\nSELECT * FROM t2 WHERE y > 45;\nSELECT 1;\n\
         SELECT * FROM t1 WHERE b = 3 ORDER BY c LIMIT 4;\n\
         SELECT t1.a, t2.y FROM t1, t2 WHERE t1.a = t2.x;\n\
         SELECT b, count(*) FROM t1 GROUP BY b;\n\
         SELECT a FROM t1 WHERE a IN (SELECT x FROM t2) ORDER BY c DESC LIMIT 3;\n\
         SELECT * FROM t2 WHERE EXISTS (SELECT 1 FROM t3 WHERE t3.p = t2.x) LIMIT 2;\n\
         SELECT (SELECT max(q) FROM t3 WHERE p = t2.x) FROM t2 LIMIT 2;\n\
         SELECT x, sum(y) OVER (PARTITION BY x ORDER BY y) FROM t2 LIMIT 3;\n\
         UPDATE t1 SET c = c + 1 WHERE b = 2;\nDELETE FROM t2 WHERE y = 7;\n\
         CREATE TABLE t4(z);\n\
         .scanstats off\nSELECT * FROM t1 WHERE b = 3 LIMIT 1;\n",
    );
}

/// An `EXPLAIN` or `EXPLAIN QUERY PLAN` statement lists the program it
/// explains, which never ran (every count 0).
#[test]
fn scanstats_vm_explain() {
    assert_same_vm(
        "vm-explain",
        ".scanstats vm\nEXPLAIN QUERY PLAN SELECT * FROM t1 WHERE b = 3;\n\
         EXPLAIN SELECT a FROM t1 WHERE a < 3;\n",
    );
}

/// `.scanstats vm` of programs without a loop entry (`INSERT … VALUES`, a
/// whole-table `count(*)`, DDL), which still count their instructions, and
/// of trigger sub-programs (listed after the main program, each counted,
/// its OP_Init counting its runs), nested and fired by several rows.
#[test]
fn scanstats_vm_no_loop_and_triggers() {
    assert_same_vm(
        "vm-triggers",
        "CREATE TABLE log(m, n);\n\
         CREATE TRIGGER tr AFTER INSERT ON t2 BEGIN\n\
           UPDATE t1 SET c = c + 1 WHERE a = new.x;\n\
           INSERT INTO log VALUES ('ins', (SELECT count(*) FROM t3 WHERE p = new.x));\n\
         END;\n\
         CREATE TRIGGER tl AFTER INSERT ON log WHEN new.n > 5 BEGIN\n\
           DELETE FROM t3 WHERE q = new.n;\n\
         END;\n\
         .scanstats vm\nINSERT INTO t2 VALUES (1, 2);\nSELECT count(*) FROM t1;\n\
         INSERT INTO t3 VALUES (7, 8);\n\
         INSERT INTO t2 SELECT p, q FROM t3 WHERE q < 12;\n\
         CREATE TRIGGER tu BEFORE UPDATE ON t3 BEGIN SELECT 'x' || new.p; END;\n\
         UPDATE t3 SET q = q + 1 WHERE p = 2;\n",
    );
}
