//! `%`, the bitwise operators (`&`, `|`, `<<`, `>>`) and unary `~` convert their
//! operands with `sqlite3VdbeIntValue`: a TEXT/BLOB operand contributes only its
//! leading *integer* prefix (`sqlite3Atoi64`), not its full numeric value. So
//! `'1e3' % 7` is `1 % 7` (not `1000 % 7`), `'inf' % 2` is `0 % 2` (→ `0.0`),
//! and `~'1e3'` is `-2`. A REAL operand truncates (saturating), so `1e999 % 2`
//! is `i64::MAX % 2`. Differential against the sqlite3 CLI.

#![cfg(feature = "std")]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn out(bin: &str, sql: &str) -> String {
    let o = Command::new(bin)
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("spawn");
    String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
}

#[test]
fn text_operands_use_integer_prefix() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let cases = [
        "SELECT 'inf' % 2, '-inf' % 2, 1e999 % 2, -1e999 % 3, 'nan' % 2;",
        "SELECT '1e3' % 7, '1e3'*1 % 7, ' 12.5' % 5, '99999999999999999999.5' % 7;",
        "SELECT x'3132' % 5, '1e3' % 7.0, 7 % '1e1', 7.5 % '1e1', 'abc' % 2.5, 5.5 % 0.5;",
        "SELECT '1e3' | 0, 'inf' | 0, ' 12.5' | 0, '99999999999999999999.5' | 0;",
        "SELECT x'3132' | 0, 1e999 | 0, '-9e99' | 0, '0x10' | 0, '1e3' << 1, '3.9' >> 1, 2.9 & 3;",
        "SELECT ~'1e3', ~'inf', ~' 12.5', ~x'3132', ~1e999, ~'-0', ~-1e999;",
        "CREATE TABLE t(a); INSERT INTO t VALUES('1e3'),('inf'),(2.5),('-7.5e1'); \
         SELECT ~a, a | 0, a % 3, a & 6, 100 % a FROM t;",
    ];
    for sql in cases {
        assert_eq!(out("sqlite3", sql), out(g, sql), "mismatch for {sql}");
    }
}
