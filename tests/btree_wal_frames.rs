//! The pages a b-tree write dirties, observed through the WAL: every commit
//! must append the same frames (same pages, same order, same images) as
//! `sqlite3`. A balance that frees a sibling must not write that sibling —
//! SQLite only makes a sibling writable when it keeps it (`balance_nonroot`
//! calls `sqlite3PagerWrite` on the reused pages only), so a freed one
//! becomes a freelist leaf without a frame of its own.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("gbtwal_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Run `bin` on `main.db` inside `dir` with `input` on stdin.
fn run_in(bin: &str, dir: &Path, input: &str) -> String {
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

/// The frames of a `-wal` image: page number, commit size and page bytes.
fn wal_frames(wal: &[u8]) -> Vec<(u32, u32, Vec<u8>)> {
    let be = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    let ps = be(&wal[8..12]) as usize;
    let mut out = Vec::new();
    let mut off = 32;
    while off + 24 + ps <= wal.len() {
        let h = &wal[off..off + 24];
        out.push((
            be(&h[0..4]),
            be(&h[4..8]),
            wal[off + 24..off + 24 + ps].to_vec(),
        ));
        off += 24 + ps;
    }
    out
}

/// Run `ops` after `setup` (checkpointed away) in both engines and compare
/// the frames the ops appended.
fn same_frames(tag: &str, setup: &str, ops: &str) {
    let script = format!(
        "PRAGMA journal_mode=wal;\n{setup}\nPRAGMA wal_checkpoint(TRUNCATE);\n{ops}\n\
         .shell cp main.db-wal wal.copy\n"
    );
    let (g, s) = (scratch(&format!("{tag}_g")), scratch(&format!("{tag}_s")));
    assert_eq!(
        run_in(env!("CARGO_BIN_EXE_graphitesql"), &g, &script),
        run_in("sqlite3", &s, &script)
    );
    let gw = wal_frames(&std::fs::read(g.join("wal.copy")).unwrap());
    let sw = wal_frames(&std::fs::read(s.join("wal.copy")).unwrap());
    let shape = |f: &[(u32, u32, Vec<u8>)]| -> Vec<(u32, u32)> {
        f.iter().map(|(p, c, _)| (*p, *c)).collect()
    };
    assert_eq!(shape(&gw), shape(&sw), "frame sequence");
    for (i, (a, b)) in gw.iter().zip(&sw).enumerate() {
        assert!(a.2 == b.2, "frame {} (page {}) differs", i + 1, a.0);
    }
    for d in [g, s] {
        let _ = std::fs::remove_dir_all(d);
    }
}

const SETUP: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY, b);\n\
                     CREATE INDEX i ON t(b);\n\
                     INSERT INTO t SELECT value, \
                     replace(hex(zeroblob(250)), '0', char(65 + value % 26)) || value \
                     FROM generate_series(1, 30);";

#[test]
fn delete_that_frees_a_sibling_writes_sqlites_frames() {
    if !sqlite3_available() {
        return;
    }
    same_frames("bulk", SETUP, "DELETE FROM t WHERE a < 20;");
}

#[test]
fn row_by_row_deletes_write_sqlites_frames() {
    if !sqlite3_available() {
        return;
    }
    let ops: String = (1..20)
        .map(|i| format!("DELETE FROM t WHERE a = {i};\n"))
        .collect();
    same_frames("rows", SETUP, &ops);
}
