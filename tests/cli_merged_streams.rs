//! Former ROADMAP §4 divergences, pinned against the sqlite3 CLI with stdout
//! and stderr sent to the *same* file (as `2>&1` does), so the order in which
//! results and errors interleave is compared too:
//!
//! - a `DEFAULT -0x8000000000000000` column is accepted at CREATE; the
//!   `hex literal too big` error comes when the default is compiled (INSERT);
//! - `RETURNING sum(a), zzz` reports the missing column before the aggregate
//!   misuse;
//! - an unknown schema prefix on `PRAGMA x.table_list` (and the other schema
//!   pragmas) is `unknown database x`;
//! - results printed before an error reach the stream before the error text.

#![cfg(feature = "std")]

use std::fs::File;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// Run `script` on stdin with stdout and stderr merged into one file.
fn merged(bin: &str, script: &str, tag: &str) -> String {
    let dir = std::env::temp_dir().join(format!("graphitesql-merged-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join(format!("{tag}.sql"));
    let out = dir.join(format!("{tag}.out"));
    std::fs::write(&input, script).unwrap();
    let f = File::create(&out).unwrap();
    Command::new(bin)
        .arg(":memory:")
        .stdin(File::open(&input).unwrap())
        .stdout(Stdio::from(f.try_clone().unwrap()))
        .stderr(Stdio::from(f))
        .status()
        .unwrap();
    let s = std::fs::read_to_string(&out).unwrap();
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_file(&out);
    let _ = std::fs::remove_dir(&dir);
    s
}

const SCRIPT: &str = "\
CREATE TABLE t(a, b DEFAULT -0x8000000000000000);
SELECT 'created';
INSERT INTO t(a) VALUES(1);
SELECT count(*) FROM t;
CREATE TABLE t2(a DEFAULT (-0x8000000000000000));
INSERT INTO t2 DEFAULT VALUES;
ALTER TABLE t2 ADD COLUMN b DEFAULT -0x8000000000000000;
CREATE TABLE t3(a DEFAULT -0x7fffffffffffffff);
INSERT INTO t3 DEFAULT VALUES;
SELECT * FROM t3;
CREATE TABLE r(a);
INSERT INTO r VALUES(1) RETURNING sum(a), zzz;
INSERT INTO r VALUES(1) RETURNING zzz, sum(a);
INSERT INTO r VALUES(1) RETURNING sum(a);
UPDATE r SET a=2 RETURNING sum(a), zzz;
DELETE FROM r RETURNING count(*), zzz;
PRAGMA x.table_list;
PRAGMA main.table_list;
PRAGMA x.table_list(r);
PRAGMA x.table_info(r);
PRAGMA x.index_list(r);
SELECT 1;
SELECT nosuch;
WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<3000) SELECT x FROM c;
SELECT bad syntax here;
.print hello
.bogus
SELECT 2;
SELECT abs(-9223372036854775808);
.mode box
SELECT 4 AS x;
SELECT nosuch2;
SELECT 'end';
";

#[test]
fn merged_streams_match_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    assert_eq!(merged("sqlite3", SCRIPT, "o"), merged(g, SCRIPT, "g"));
}
