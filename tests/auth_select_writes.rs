//! A `SELECT` whose virtual table writes (FTS3's `optimize()`) runs on the
//! write path; the shell shows each of its rows between the authorizer
//! lines of the steps around it, as `sqlite3_step` interleaves them —
//! byte for byte against `sqlite3` 3.55 in list and box modes.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_355() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

/// Run `bin` on `stdin` (in-memory database); stdout and stderr, with the
/// virtual-table pointers of `vtab:` P4 operands masked.
fn run(bin: &str, stdin: &str) -> String {
    let mut child = Command::new(bin)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let s = format!(
        "{}\n--stderr--\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut r = String::new();
    let mut rest = s.as_str();
    while let Some(i) = rest.find("vtab:") {
        r.push_str(&rest[..i + 5]);
        rest = rest[i + 5..].trim_start_matches(|c: char| c.is_ascii_hexdigit());
        r.push_str("PTR");
    }
    r.push_str(rest);
    r
}

fn check(label: &str, script: &str) {
    if !sqlite3_355() {
        eprintln!("sqlite3 3.55 not on PATH; skipping");
        return;
    }
    let want = run("sqlite3", script);
    let got = run(env!("CARGO_BIN_EXE_graphitesql"), script);
    if want != got {
        let w: Vec<&str> = want.lines().collect();
        let g: Vec<&str> = got.lines().collect();
        let i = w.iter().zip(&g).take_while(|(a, b)| a == b).count();
        panic!(
            "{label}: output differs at line {}\n sqlite3:    {:?}\n graphitesql: {:?}",
            i + 1,
            w.get(i),
            g.get(i)
        );
    }
}

#[test]
fn optimize_rows_interleave_with_authorizer_lines() {
    check(
        "optimize",
        "CREATE VIRTUAL TABLE t USING fts4(x);
INSERT INTO t VALUES('a b'),('b c'),('c d');
.auth on
SELECT optimize(t) FROM t;
SELECT optimize(t) FROM t;
.mode box
SELECT optimize(t), x FROM t;
.mode list
SELECT optimize(t) FROM t WHERE t MATCH 'b';
INSERT INTO t VALUES('e f');
SELECT optimize(t) FROM t LIMIT 2;
.auth off
SELECT count(*) FROM t;
",
    );
}
