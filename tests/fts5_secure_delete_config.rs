//! The FTS5 `secure-delete` configuration value (SQLite 3.55): enabling it on a
//! `contentless_delete=1` table is an error ("'secure-delete' may not be used
//! with a contentless_delete=1 table"), and a value that is not a non-negative
//! integer is a bad key (`SQL logic error`). Compared with the sqlite3 CLI
//! through the library API; skipped when sqlite3 is not installed.

#![cfg(all(feature = "std", feature = "fts5"))]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// sqlite3's outcome: `Ok(stdout)` or `Err(message)` with the CLI's own
/// prefix removed.
fn oracle(sql: &str) -> Result<String, String> {
    let o = Command::new("sqlite3")
        .arg(":memory:")
        .arg(sql)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    if let Some(line) = err.lines().next() {
        let msg = line.split_once(": ").map(|(_, m)| m).unwrap_or(line);
        return Err(msg.trim().to_string());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim_end().to_string())
}

fn graphite(setup: &str, cmd: &str) -> Result<String, String> {
    let mut c = graphitesql::Connection::open_memory().unwrap();
    c.execute(setup).unwrap();
    match c.execute(cmd) {
        Ok(_) => Ok("ok".to_string()),
        Err(e) => {
            let s = e.to_string();
            Err(s.strip_prefix("error: ").unwrap_or(&s).to_string())
        }
    }
}

#[test]
fn secure_delete_config_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    for table in [
        "CREATE VIRTUAL TABLE f USING fts5(x, content='', contentless_delete=1)",
        "CREATE VIRTUAL TABLE f USING fts5(x, content='', contentless_delete=0)",
        "CREATE VIRTUAL TABLE f USING fts5(x)",
    ] {
        for v in ["1", "0", "'1'", "2", "'x'", "-1", "1.5", "NULL", "'2.0'"] {
            let cmd = format!("INSERT INTO f(f, rank) VALUES('secure-delete', {v})");
            let want = oracle(&format!("{table}; {cmd}; SELECT 'ok';"));
            let got = graphite(table, &cmd);
            assert_eq!(got, want, "{table}; {cmd}");
        }
    }
}
