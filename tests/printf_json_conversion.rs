//! `printf()`/`format()` parity with SQLite 3.55's `sqlite3_str_vappendf`,
//! compared byte-for-byte against the sqlite3 CLI:
//!
//! - New `%j`/`%J` conversions: the argument as a JSON string literal (without
//!   / with the surrounding `"`; `%J` of NULL is `null`), honoring width,
//!   `-`, precision (bytes, or characters under `!`), and `*`.
//! - The `#` flag's `0`/`0x` prefix now counts toward a zero-padded field
//!   width (`%#010x` of 255 is `0x000000ff`).
//! - `%#f` drops the sign of a negative value that displays as zero.
//! - The rest of the conversion surface reachable from SQL: `%r` (ordinal),
//!   `%p`, `%n`, `%5%`, byte-based `%s`/`%q` precision and width (characters
//!   under `!`), `%#q`/`%#Q` unistr escapes, `%c` repetition, `%,u`, 31-bit
//!   width/precision masking, a non-text format argument, and stopping at an
//!   invalid conversion while keeping the output so far.

#![cfg(feature = "std")]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn out(bin: &str, sql: &str) -> Vec<u8> {
    Command::new(bin)
        .arg(":memory:")
        .arg(sql)
        .output()
        .unwrap()
        .stdout
}

const CASES: &[&str] = &[
    "printf('%j', 'a\"b\\c')",
    "printf('%J', 'a\"b\\c')",
    "printf('%J', NULL)",
    "printf('%j', NULL)",
    "printf('[%10J]', 'ab')",
    "printf('[%-10J]', 'ab')",
    "printf('[%10j]', 'ab')",
    "printf('[%5J]', NULL)",
    "printf('[%-5J]', NULL)",
    "printf('[%.2J]', 'abcdef')",
    "printf('[%.0J]', 'abcdef')",
    "printf('[%.2j]', 'abcdef')",
    "printf('[%.2J]', 'éèà')",
    "printf('[%!.2J]', 'éèà')",
    "printf('[%!.1J]', 'éèà')",
    "printf('[%!8J]', 'éè')",
    "printf('[%8J]', 'éè')",
    "printf('%J', 'tab' || char(9) || 'nl' || char(10) || 'cr' || char(13) || 'ff' || char(12) || 'bs' || char(8) || 'x' || char(1) || char(31) || char(11))",
    "printf('%J', 123)",
    "printf('%J', 1.5)",
    "printf('%J', x'414243')",
    "printf('%J', x'41004243')",
    "printf('%J', 'a/b')",
    "printf('%J', char(127))",
    "printf('%+J', 'x')",
    "printf('%#J', 'x')",
    "printf('%0J', 'x')",
    "printf('%010J', 'x')",
    "printf('%*J', 6, 'x')",
    "printf('%-*J', 6, 'x')",
    "printf('%.*J', 1, 'xyz')",
    "printf('%lJ', 'x')",
    "printf('%J%J', 'a', 'b')",
    "printf('%J')",
    "printf('%#o', 8)",
    "printf('[%#10o]', 8)",
    "printf('[%#010o]', 8)",
    "printf('[%#010x]', 255)",
    "printf('[%#010X]', 255)",
    "printf('[%#10x]', 255)",
    "printf('[%#-10x]', 255)",
    "printf('[%#08.3x]', 255)",
    "printf('[%#05x]', 0)",
    "printf('[%#5o]', 0)",
    "printf('[%#x]', 0)",
    "printf('[%#.5o]', 8)",
    "printf('[%#010d]', 255)",
    "printf('[%+#010x]', 255)",
    "printf('[%#03x]', 255)",
    "printf('[%#04x]', 255)",
    "printf('[%#02o]', 8)",
    "printf('[%010d]', -42)",
    "printf('[%+010d]', 42)",
    "printf('[% 010d]', 42)",
    "printf('[%-010d]', 42)",
    "printf('[%,d]', 1234567)",
    "printf('[%,015d]', -1234567)",
    "printf('[%,u]', 1234567)",
    "printf('[%,x]', 1234567)",
    "printf('[%,.10d]', 1234567)",
    "printf('[%r]', 1)",
    "printf('[%r]', 2)",
    "printf('[%r]', 3)",
    "printf('[%r]', 11)",
    "printf('[%r]', 12)",
    "printf('[%r]', 13)",
    "printf('[%r]', 21)",
    "printf('[%r]', 112)",
    "printf('[%r]', -1)",
    "printf('[%5r]', 1)",
    "printf('[%,r]', 1001)",
    "printf('[%p]', 255)",
    "printf('[%#p]', 255)",
    "printf('[%n]', 255)",
    "printf('[%5n]', 255)",
    "printf('[%S]', 'x')",
    "printf('[%T]', 'x')",
    "printf('[%.3s]', 'éèàù')",
    "printf('[%!.3s]', 'éèàù')",
    "printf('[%6s]', 'éè')",
    "printf('[%!6s]', 'éè')",
    "printf('[%-6s|]', 'éè')",
    "printf('[%!-6s|]', 'éè')",
    "printf('[%.2q]', 'éèàù')",
    "printf('[%!.2q]', 'éèàù')",
    "printf('[%6q]', 'é''')",
    "printf('[%!6q]', 'é''')",
    "printf('[%#q]', 'a\\b' || char(10) || 'c''')",
    "printf('[%#Q]', 'a\\b' || char(10) || 'c''')",
    "printf('[%#Q]', 'a\\b''c')",
    "printf('[%#w]', 'a\\b\"c' || char(10))",
    "printf('[%#q]', NULL)",
    "printf('[%#Q]', NULL)",
    "printf('[%c]', 'abc')",
    "printf('[%5c]', 'abc')",
    "printf('[%-5c|]', 'abc')",
    "printf('[%.3c]', 'abc')",
    "printf('[%5.3c]', 'abc')",
    "printf('[%-5.3c|]', 'abc')",
    "printf('[%.3c]', 'é')",
    "printf('[%5.3c]', 'é')",
    "printf('[%5c]', 'é')",
    "printf('[%c]', NULL)",
    "printf('[%c]', '')",
    "printf('[%10.3d]', 5)",
    "printf('[%-10.3d]', 5)",
    "printf('[%.0d]', 0)",
    "printf('[%5%]')",
    "printf('[%-5%|]')",
    "printf('[%5]')",
    "printf('[%-]')",
    "printf('[%l]')",
    "printf('[%ll]')",
    "printf('[%lld]', 5)",
    "printf('[%lu]', -1)",
    "printf('[%lx]', -1)",
    "printf('[%hd]', 5)",
    "printf('[%y]', 5)",
    "printf('[%5.2y]', 5)",
    "printf('[%d %d]', 1)",
    "printf('[%s]')",
    "printf('[%z]', 'zz')",
    "printf('[%5z]', 'zz')",
    "printf('[%f]', 1.5)",
    "printf('[%10.2f]', 1.5)",
    "printf('[%-10.2f|]', 1.5)",
    "printf('[%010.2f]', -1.5)",
    "printf('[%+.1e]', 1.5)",
    "printf('[%g]', 1.5)",
    "printf('[%#g]', 1.5)",
    "printf('[%!g]', 1.5)",
    "printf('[%!.3f]', 1.5)",
    "printf('[%,f]', 1234567.5)",
    "printf('[%,.1f]', 1234567.5)",
    "printf('[%f]', 'abc')",
    "printf('[%d]', '12abc')",
    "printf('[%d]', 1.9)",
    "printf('[%d]', -1.9)",
    "printf('[%s]', 1.5)",
    "printf('[%s]', x'4142')",
    "printf('[%10.*s]', 2, 'abcdef')",
    "printf('[%*.*s]', -8, 2, 'abcdef')",
    "printf('[%.*s]', -2, 'abcdef')",
    "printf('[%*s]', -3, 'ab')",
    "printf('[%-*s]', -3, 'ab')",
    "printf('[%0*d]', 5, 3)",
    "printf('[%*d]', '5', 3)",
    "printf('[%.5%]')",
    "printf('[%#.3f]', 0.0)",
    "printf('[%#.0f]', -0.0001)",
    "printf('[%.0f]', -0.0001)",
    "printf('[%5.1f]', 1e300*1e300)",
    "printf('[%05.1f]', 1e300*1e300)",
    "printf('[%+5.1f]', 1e300*1e300)",
    "printf('[%5.1f]', -1e300*1e300)",
    "printf(NULL, 1)",
    "printf(5)",
    "printf(x'2564', 7)",
    "printf('%s', NULL)",
    "printf('%d', NULL)",
    "printf('%.3d', -5)",
    "printf('%+.3d', 5)",
    "printf('%x', -1)",
    "printf('%o', -1)",
    "printf('%u', -1)",
    "printf('%X', 3735928559)",
    "printf('%#X', 3735928559)",
    "printf('%.20d', 1)",
    "printf('[%5.3s]', 'abcdef')",
    "printf('[%-5.3s|]', 'abcdef')",
    "printf('%s', 'a' || char(0) || 'b')",
    "printf('%q', 'a' || char(0) || 'b')",
    "printf('ab%', 1)",
    "printf('%-', 1)",
    "printf('%!', 1)",
    "printf('%!d', 5)",
    "printf('%!5d', 5)",
    "printf('%!c', 'é')",
    "printf('[%!5c]', 'é')",
    "printf('[%5.2c]', 'é')",
    "printf('[%!-5.2c|]', 'é')",
];

#[test]
fn printf_matches_sqlite_3_55() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let mut failures = Vec::new();
    for e in CASES {
        let sql = format!("SELECT quote({e});");
        let (want, got) = (out("sqlite3", &sql), out(g, &sql));
        if want != got {
            failures.push(format!(
                "{sql}\n  sqlite3: {:?}\n  graphite: {:?}",
                String::from_utf8_lossy(&want),
                String::from_utf8_lossy(&got)
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn json_conversion_library_api() {
    use graphitesql::{Connection, Value};
    let c = Connection::open_memory().unwrap();
    let one = |sql: &str| c.query(sql).unwrap().rows[0][0].clone();
    let text = |s: &str| Value::Text(String::from(s).into());
    assert_eq!(one("SELECT printf('%J', 'a\"b')"), text("\"a\\\"b\""));
    assert_eq!(one("SELECT printf('%j', 'a\"b')"), text("a\\\"b"));
    assert_eq!(one("SELECT printf('%J', NULL)"), text("null"));
    assert_eq!(one("SELECT printf('%j', NULL)"), text(""));
    assert_eq!(one("SELECT printf('[%6J]', 'x')"), text("[   \"x\"]"));
    assert_eq!(one("SELECT printf('%#010x', 255)"), text("0x000000ff"));
}
