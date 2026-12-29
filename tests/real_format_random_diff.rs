//! REAL-to-text conversions of random doubles, differentially against the
//! `sqlite3` CLI: printf's `%f` / `%e` / `%g` (every precision, the `!`,
//! `#`, `,`, `0`, `-`, `+` flags and field widths), `CAST(r AS TEXT)`,
//! `quote()`, `||`, the JSON renderer and `round()`, and their text read
//! back as REAL (`sqlite3AtoF`). The values are random
//! bit patterns of every magnitude, short decimals (the `%!.17g`
//! round-trip shortening), halfway cases of each precision, powers of ten
//! and their neighbours, held in a REAL column (integral ones as
//! `MEM_IntReal`) and as literals.

#![cfg(feature = "std")]

use std::fmt::Write as _;
use std::io::Write as _;
use std::process::{Command, Stdio};

fn run(bin: &str, script: &str) -> Vec<u8> {
    let mut child = Command::new(bin)
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let s = script.as_bytes().to_vec();
    let w = std::thread::spawn(move || {
        let _ = stdin.write_all(&s);
    });
    let out = child.wait_with_output().unwrap();
    w.join().unwrap();
    assert!(
        out.stderr.is_empty(),
        "{bin}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// The random values, as SQL literals that read back as the same double
/// (Rust's shortest round-trip form; both engines parse it alike).
fn values() -> Vec<String> {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut v: Vec<f64> = vec![
        0.0,
        -0.0,
        0.5,
        1.0,
        -1.0,
        0.1,
        0.2,
        0.3,
        1.5,
        2.5,
        9.5,
        0.05,
        0.15,
        0.25,
        0.35,
        0.45,
        0.005,
        0.015,
        0.125,
        1e15,
        1e16,
        1e17,
        1e-4,
        1e-5,
        123.456,
        49.47,
        1.0 / 3.0,
        2.0 / 3.0,
        f64::MAX,
        f64::MIN_POSITIVE,
        5e-324,
        9007199254740993.0,
        4503599627370497.5,
    ];
    for e in -310..=308 {
        let p = format!("1e{e}").parse::<f64>().unwrap();
        if e % 7 == 0 {
            v.push(p);
            v.push(f64::from_bits(p.to_bits() + 1));
            v.push(f64::from_bits(p.to_bits().saturating_sub(1).max(1)));
        }
    }
    for i in 0..1500u64 {
        let x = rng.next();
        let r = match i % 5 {
            // A random bit pattern (finite).
            0 => {
                let r = f64::from_bits(x);
                if r.is_finite() {
                    r
                } else {
                    f64::from_bits(x >> 2)
                }
            }
            // A short decimal.
            1 => {
                (x % 10_000_000) as f64
                    / [1.0, 10.0, 100.0, 1e3, 1e4, 1e6, 1e9][(x >> 40) as usize % 7]
            }
            // A halfway case of some precision.
            2 => {
                let k = (x >> 50) as i32 % 12;
                ((x % 100_000) as f64 + 0.5) / 10f64.powi(k)
            }
            // A value of moderate magnitude with full precision.
            3 => (x as f64 / u64::MAX as f64 - 0.5) * 10f64.powi((x >> 56) as i32 % 40 - 20),
            // An integer, exact or not.
            _ => (x >> ((x >> 58) as u32 % 40)) as f64,
        };
        v.push(if x & 1 == 0 { r } else { -r });
    }
    v.iter().map(|r| format!("{r:e}")).collect()
}

/// The REAL-to-text expressions of `$R` (`$K`: a precision 0..=20).
const EXPRS: &[&str] = &[
    "printf('%.*f', $K, $R)",
    "printf('%f', $R)",
    "printf('%.2f', $R)",
    "printf('%.0f', $R)",
    "printf('%#.0f', $R)",
    "printf('%.30f', $R)",
    "printf('%e', $R)",
    "printf('%.*e', $K, $R)",
    "printf('%E', $R)",
    "printf('%g', $R)",
    "printf('%.*g', $K, $R)",
    "printf('%G', $R)",
    "printf('%#g', $R)",
    "printf('%!.15g', $R)",
    "printf('%!.17g', $R)",
    "printf('%!.20e', $R)",
    "printf('%!.*f', $K, $R)",
    "printf('%,.2f', $R)",
    "printf('%015.4f', $R)",
    "printf('%-14.3g|', $R)",
    "printf('%+e', $R)",
    "printf('% 12.*f', $K, $R)",
    "printf('%#.*f', $K, $R)",
    "printf('%,015.1f', $R)",
    "CAST($R AS TEXT)",
    "quote($R)",
    "$R || ''",
    "json_array($R)",
    "json_object('r', $R)",
    "round($R, $K)",
    "CAST(round($R, $K) AS TEXT)",
    // Text to REAL (sqlite3AtoF) of long digit strings and exponents.
    "quote(CAST(printf('%.25f', $R) AS REAL))",
    "quote(0 + printf('%!.30e', $R))",
    "quote(CAST(printf(' %.*e x', $K, $R) AS REAL))",
    "quote(CAST(CAST($R AS TEXT) AS REAL))",
];

fn script() -> String {
    let vals = values();
    let mut s = String::from("CREATE TABLE d(i INTEGER PRIMARY KEY, r REAL, k INT);\n");
    for (i, v) in vals.iter().enumerate() {
        let _ = writeln!(s, "INSERT INTO d VALUES({i}, {v}, {});", i % 21);
    }
    let sub = |r: &str, k: &str| {
        EXPRS
            .iter()
            .map(|e| e.replace("$R", r).replace("$K", k))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let _ = writeln!(s, "SELECT i, {} FROM d ORDER BY i;", sub("r", "k"));
    // The same conversions of literals (constant registers).
    for (i, v) in vals.iter().enumerate().step_by(7) {
        let _ = writeln!(
            s,
            "SELECT {i}, {};",
            sub(&format!("({v})"), &(i % 21).to_string())
        );
    }
    s
}

#[test]
fn real_formatting_of_random_doubles_matches_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let script = script();
    let s_out = String::from_utf8_lossy(&run("sqlite3", &script)).into_owned();
    let g_out =
        String::from_utf8_lossy(&run(env!("CARGO_BIN_EXE_graphitesql"), &script)).into_owned();
    if s_out != g_out {
        let (sl, gl): (Vec<&str>, Vec<&str>) = (s_out.lines().collect(), g_out.lines().collect());
        let i = sl
            .iter()
            .zip(&gl)
            .position(|(a, b)| a != b)
            .unwrap_or(sl.len().min(gl.len()));
        panic!(
            "stdout differs at line {}:\n sqlite3:     {:?}\n graphitesql: {:?}",
            i + 1,
            sl.get(i),
            gl.get(i)
        );
    }
    assert!(s_out.lines().count() > 1500, "{}", s_out.len());
}
