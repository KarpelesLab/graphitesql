//! Randomized differential check of `printf`: a few thousand format strings,
//! built from every conversion with random flags, widths and precisions
//! (including `*` and fields wider than the internal buffer), applied to
//! integers, reals, non-finite values, text (quotes, control characters,
//! multi-byte UTF-8), blobs and NULL, and sometimes to too few arguments.
//! Each result, in `hex()`, must match the `sqlite3` CLI byte for byte.

#![cfg(feature = "std")]

use graphitesql::Connection;
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

const FLAGS: &[&str] = &[
    "", "-", "+", " ", "#", "!", "0", ",", "-0", "+0", "#0", " 0", "!-", ",0", "0,", "-#", "+,",
    "#!",
];
const WIDTHS: &[&str] = &["", "1", "5", "12", "*", "30", "0", "70", "100"];
const PRECS: &[&str] = &[
    "", ".0", ".1", ".3", ".*", ".10", ".25", ".", ".60", ".100", ".45",
];
const CONVS: &[&str] = &[
    "d", "i", "u", "x", "X", "o", "p", "r", "f", "e", "E", "g", "G", "c", "s", "z", "q", "Q", "w",
    "j", "J", "%", "n", "lld", "ld",
];
const VALS: &[&str] = &[
    "0",
    "1",
    "-1",
    "7",
    "11",
    "12",
    "13",
    "22",
    "111",
    "112",
    "1234567",
    "-1234567",
    "9223372036854775807",
    "-9223372036854775808",
    "0.0",
    "-0.0",
    "0.5",
    "-0.5",
    "2.5",
    "3.14159",
    "-2.71828",
    "1e10",
    "1e-10",
    "123456789.123",
    "1e300",
    "-1e300",
    "9.9999999",
    "0.000123456",
    "'abc'",
    "'it''s'",
    "'a\"b'",
    "''",
    "'héllo wörld'",
    "'日本語'",
    "char(1,2,10,13,92,31)",
    "'back\\slash'",
    "x'414243'",
    "x'00'",
    "NULL",
    "'12abc'",
    "1.0/0",
    "-1.0/0",
    "4294967296",
    "-255",
];
const STARS: &[&str] = &["3", "-3", "0", "10", "-12", "200"];

/// SplitMix64, so the corpus is reproducible without a dependency.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn pick<'a>(&mut self, v: &[&'a str]) -> &'a str {
        v[(self.next() % v.len() as u64) as usize]
    }
}

fn corpus(seed: u64, n: usize) -> Vec<String> {
    let mut r = Rng(seed);
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let mut fmt = String::new();
        let mut args: Vec<&str> = Vec::new();
        for _ in 0..1 + r.next() % 3 {
            let f = format!(
                "%{}{}{}{}",
                r.pick(FLAGS),
                r.pick(WIDTHS),
                r.pick(PRECS),
                r.pick(CONVS)
            );
            if r.next() % 3 == 0 {
                fmt.push('x');
            }
            for _ in 0..f.matches('*').count() {
                args.push(r.pick(STARS));
            }
            fmt.push_str(&f);
            args.push(r.pick(VALS));
        }
        if r.next() % 5 == 0 {
            let keep = (r.next() % (args.len() as u64 + 1)) as usize;
            args.truncate(keep);
        }
        let mut e = format!("printf('{}'", fmt.replace('\'', "''"));
        for a in args {
            e.push_str(", ");
            e.push_str(a);
        }
        e.push(')');
        out.push(e);
    }
    out
}

#[test]
fn random_formats_match_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let exprs = corpus(0x5eed_0031, 3000);
    let script: String = exprs
        .iter()
        .map(|e| format!("SELECT '#';\nSELECT hex({e});\n"))
        .collect();
    let mut child = Command::new("sqlite3")
        .arg(":memory:")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Feed the script from a thread while the output is read (a pipe
    // holds only so much of either).
    let mut stdin = child.stdin.take().unwrap();
    let feeder = std::thread::spawn(move || {
        use std::io::Write;
        stdin.write_all(script.as_bytes()).unwrap();
    });
    let o = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    // Each expression's output follows its `#` line; one that fails (a
    // result past SQLITE_LIMIT_LENGTH) has none.
    let out = String::from_utf8(o.stdout).unwrap();
    let want: Vec<Option<&str>> = out
        .split("#\n")
        .skip(1)
        .map(|s| s.strip_suffix('\n'))
        .collect();
    assert_eq!(want.len(), exprs.len());
    assert!(want.iter().filter(|w| w.is_some()).count() > exprs.len() * 9 / 10);
    let c = Connection::open_memory().unwrap();
    for (e, w) in exprs.iter().zip(want) {
        let got = match c.query(&format!("SELECT hex({e})")) {
            Ok(r) => match &r.rows[0][0] {
                graphitesql::Value::Text(t) => Some(String::from(t.as_str())),
                other => Some(format!("{other:?}")),
            },
            Err(_) => None,
        };
        assert_eq!(got.as_deref(), w, "diverged on {e}");
    }
}
