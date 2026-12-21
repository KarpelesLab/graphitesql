//! Connection / pager residuals, each differential against the sqlite3 3.55
//! CLI: the same script runs through the `graphitesql` shell and `sqlite3`
//! on fresh database files; the outputs (and, where it matters, the database
//! files) must be identical.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// A fresh scratch directory for one test (and one engine).
fn scratch(tag: &str, engine: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("gconnres_{tag}_{engine}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Run `bin` on `main.db` inside `dir` with `input` on stdin; stdout and
/// stderr, concatenated.
fn run(bin: &str, dir: &std::path::Path, input: &str) -> String {
    let mut child = Command::new(bin)
        .arg("main.db")
        .current_dir(dir)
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

/// Run `input` through both shells in fresh directories; assert the output
/// matches and return the two directories (graphitesql, sqlite3).
fn same(tag: &str, input: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let gd = scratch(tag, "g");
    let sd = scratch(tag, "s");
    let g = run(env!("CARGO_BIN_EXE_graphitesql"), &gd, input);
    let s = run("sqlite3", &sd, input);
    assert_eq!(g, s, "input: {input}");
    (gd, sd)
}

/// The size of `name` in `dir`, `None` when it does not exist.
fn size(dir: &std::path::Path, name: &str) -> Option<u64> {
    std::fs::metadata(dir.join(name)).ok().map(|m| m.len())
}

fn cleanup(dirs: (std::path::PathBuf, std::path::PathBuf)) {
    let _ = std::fs::remove_dir_all(dirs.0);
    let _ = std::fs::remove_dir_all(dirs.1);
}

#[test]
fn wal_checkpoint_noop_reports_frame_counts() {
    if !sqlite3_available() {
        return;
    }
    // Every commit here dirties page 1 in sqlite too (a schema change), so
    // the frame counts line up.
    let d = same(
        "ckptnoop",
        "PRAGMA journal_mode=wal;\n\
         PRAGMA wal_checkpoint(noop);\n\
         CREATE TABLE t(x);\n\
         PRAGMA wal_checkpoint(noop);\n\
         PRAGMA main.wal_checkpoint(noop);\n\
         PRAGMA wal_checkpoint;\n\
         PRAGMA wal_checkpoint(noop);\n\
         CREATE TABLE u(y);\n\
         PRAGMA wal_checkpoint(noop);\n\
         PRAGMA wal_checkpoint(truncate);\n\
         PRAGMA wal_checkpoint(noop);\n\
         ATTACH 'aux.db' AS aux;\n\
         PRAGMA aux.wal_checkpoint(noop);\n\
         PRAGMA wal_checkpoint(noop);\n",
    );
    cleanup(d);
}

/// The database file with the header bytes sqlite accepts as diverging
/// (`change_counter`, `version_valid_for`, the embedded version) zeroed.
fn db_bytes(dir: &std::path::Path, name: &str) -> Vec<u8> {
    let mut b = std::fs::read(dir.join(name)).unwrap_or_default();
    for r in [24..28, 92..100] {
        if b.len() >= r.end {
            b[r].fill(0);
        }
    }
    b
}

#[test]
fn journal_mode_out_of_wal_checkpoints_and_rewrites_the_header() {
    if !sqlite3_available() {
        return;
    }
    for mode in ["delete", "persist", "truncate", "memory", "off"] {
        let script = format!(
            "PRAGMA journal_mode=wal;\n\
             CREATE TABLE t(x);\n\
             INSERT INTO t VALUES(1),(2);\n\
             BEGIN;\n\
             PRAGMA journal_mode={mode};\n\
             COMMIT;\n\
             PRAGMA journal_mode={mode};\n\
             SELECT * FROM t;\n\
             INSERT INTO t VALUES(3);\n\
             PRAGMA journal_mode;\n\
             .shell test -e main.db-wal && echo wal-exists\n\
             .shell od -An -tx1 -j16 -N4 main.db\n\
             PRAGMA journal_mode=wal;\n\
             INSERT INTO t VALUES(4);\n\
             PRAGMA journal_mode=delete;\n\
             SELECT * FROM t;\n\
             .shell test -e main.db-wal && echo wal-exists\n\
             .shell od -An -tx1 -j16 -N4 main.db\n"
        );
        let d = same(&format!("leavewal_{mode}"), &script);
        assert_eq!(db_bytes(&d.0, "main.db"), db_bytes(&d.1, "main.db"));
        assert_eq!(size(&d.0, "main.db-wal"), size(&d.1, "main.db-wal"));
        cleanup(d);
    }
}
