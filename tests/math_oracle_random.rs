//! Randomized bit-for-bit differential test of the SQL math functions against
//! the real `sqlite3` CLI: many random arguments per function (every
//! magnitude, near the hard spots of each algorithm), compared through
//! `hex(ieee754_to_blob(...))` so every last-bit difference shows.
//!
//! Unlike `libm_bit_exact.rs`, whose arguments sit well inside a rounding
//! interval, random arguments also land near rounding boundaries, where the
//! answer depends on exactly which libm `sqlite3` links (glibc version, FMA
//! or not). The test therefore only passes against the reference libm
//! graphitesql reproduces — glibc 2.43 on an FMA-capable x86_64 — and is
//! `#[ignore]`d by default. Run it with
//!
//! ```text
//! cargo test --release --test math_oracle_random -- --ignored
//! ```
//!
//! (`GRAPHITESQL_MATH_ORACLE_N` sets the arguments per function, default
//! 20000). Huge `sin`/`cos`/`tan` arguments (beyond 2^20·π/2), where a
//! last-ulp difference from glibc is known and accepted, are left out.

#![cfg(feature = "std")]

use graphitesql::Connection;
use std::io::Write;
use std::process::{Command, Stdio};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// A random double with an exponent in `[lo, hi]` and a random sign.
    fn mag(&mut self, lo: i32, hi: i32) -> f64 {
        let e = lo + (self.next() % (hi - lo + 1) as u64) as i32;
        let m = self.next() & ((1u64 << 52) - 1);
        f64::from_bits((self.next() & (1u64 << 63)) | (((e + 1023) as u64) << 52) | m)
    }
    fn sign(&mut self) -> f64 {
        if self.next() & 1 == 0 { 1.0 } else { -1.0 }
    }
}

/// One argument (pair) for `f`.
fn args(f: &str, r: &mut Rng, i: u64) -> (f64, f64) {
    let k = i % 8;
    let x = match f {
        "exp" | "sinh" | "cosh" | "tanh" => match k {
            0 => r.unit() * 1500.0 - 750.0,
            1 => -708.0 - r.unit() * 40.0,
            2 => 709.0 + r.unit() * 1.0,
            3 => r.mag(-60, 5),
            _ => r.unit() * 40.0 - 20.0,
        },
        "ln" | "log10" | "log2" | "sqrt" => match k {
            0 => f64::from_bits(r.next() >> 1),
            1 => f64::from_bits(r.next() >> 13),
            2 => 1.0 + r.mag(-60, -4),
            3 => r.unit() * 2.0,
            _ => r.unit() * 1e6,
        },
        "sin" | "cos" | "tan" => match k {
            0 => r.unit() * 20.0 - 10.0,
            1 => r.mag(-32, 20),
            2 => {
                let n = (r.next() % 2_000_000) as f64 - 1_000_000.0;
                n * std::f64::consts::FRAC_PI_2 * (1.0 + r.mag(-53, -40))
            }
            3 => (((r.next() % 52) as f64 + 0.5) / 64.0 + r.mag(-60, -30)) * r.sign(),
            4 => std::f64::consts::FRAC_PI_4 * (1.0 + r.mag(-53, -20)),
            _ => r.mag(-8, 3),
        },
        "atan" => match k {
            0 => r.unit() * 20.0 - 10.0,
            1 => r.mag(-32, 70),
            2 => ((r.next() % 65) as f64 / 64.0 + r.mag(-60, -8)) * r.sign(),
            3 => 1.0 / ((r.next() % 64 + 1) as f64 / 64.0 + r.mag(-60, -8)),
            _ => r.mag(-8, 8),
        },
        "pow" => {
            return match k {
                0 => (r.unit() * 1000.0, 2.0),
                1 => (r.mag(-1074, 1023).abs(), r.mag(-70, 12)),
                2 => (1.0 + r.mag(-60, -3), r.mag(0, 60)),
                3 => {
                    let x = r.mag(-1022, 1023).abs();
                    let t = [1023.9, -1021.9, -1074.5, -1060.0][(r.next() % 4) as usize];
                    (x, t / x.log2() * (1.0 + r.mag(-50, -20)))
                }
                4 => (-(r.unit() * 100.0), ((r.next() % 200) as f64) - 100.0),
                5 => (r.unit() * 10.0, r.unit() * 10.0),
                _ => (r.mag(-30, 30).abs(), r.mag(-30, 8)),
            };
        }
        _ => unreachable!(),
    };
    (x, 0.0)
}

fn blob(x: f64) -> String {
    format!("ieee754_from_blob(x'{:016X}')", x.to_bits())
}

#[test]
#[ignore = "bit-exact only against the reference glibc; see the module docs"]
fn random_args_match_sqlite3_bit_for_bit() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let n: u64 = std::env::var("GRAPHITESQL_MATH_ORACLE_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000);
    let funcs = [
        "exp", "ln", "log10", "log2", "pow", "sqrt", "sin", "cos", "tan", "atan", "sinh", "cosh",
        "tanh",
    ];
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let mut setup = String::from("CREATE TABLE t(f TEXT, x REAL, y REAL);\n");
    let mut queries = Vec::new();
    for f in funcs {
        for chunk in 0..n.div_ceil(500) {
            setup.push_str("INSERT INTO t VALUES ");
            for i in chunk * 500..((chunk + 1) * 500).min(n) {
                let (x, y) = args(f, &mut r, i);
                if i != chunk * 500 {
                    setup.push(',');
                }
                setup.push_str(&format!("('{f}', {}, {})", blob(x), blob(y)));
            }
            setup.push_str(";\n");
        }
        let call = if f == "pow" {
            "pow(x, y)".to_string()
        } else {
            format!("{f}(x)")
        };
        queries.push((
            f,
            format!(
                "SELECT hex(ieee754_to_blob(x)), hex(ieee754_to_blob(y)), \
                 hex(ieee754_to_blob({call})) FROM t WHERE f = '{f}' ORDER BY rowid"
            ),
        ));
    }

    // The oracle: one script, one result block per function.
    let mut script = setup.clone();
    for (_, q) in &queries {
        script.push_str(q);
        script.push_str(";\n");
    }
    let mut child = Command::new("sqlite3")
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(script.as_bytes()).unwrap());
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    let want: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect();

    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(&setup).unwrap();
    let mut got = Vec::new();
    for (_, q) in &queries {
        for row in c.query(q).unwrap().rows {
            let cell = |v: &graphitesql::Value| match v {
                graphitesql::Value::Text(t) => t.as_str().to_string(),
                _ => String::new(),
            };
            got.push(format!(
                "{}|{}|{}",
                cell(&row[0]),
                cell(&row[1]),
                cell(&row[2])
            ));
        }
    }
    assert_eq!(got.len(), want.len(), "row counts differ");
    // sin, cos, tan and atan are correctly rounded here; glibc's (IBM
    // Accurate Mathematical Library) are not quite, so near a rounding
    // midpoint the two can be an ulp apart — about 0.1% of these arguments.
    // Allow exactly that much; everything else must match bit for bit.
    let near = ["sin", "cos", "tan", "atan"];
    let mut bad = Vec::new();
    let mut one_ulp = vec![0u64; funcs.len()];
    for (i, (g, w)) in got.iter().zip(&want).enumerate() {
        if g == w {
            continue;
        }
        let fi = i / n as usize;
        let f = funcs[fi];
        let bits = |s: &str| u64::from_str_radix(s.rsplit('|').next().unwrap_or(""), 16).ok();
        let ulps = match (bits(g), bits(w)) {
            (Some(a), Some(b)) => a.abs_diff(b),
            _ => u64::MAX,
        };
        if near.contains(&f) && ulps == 1 {
            one_ulp[fi] += 1;
        } else {
            bad.push(format!("  {f}: graphitesql {g} vs sqlite3 {w}"));
        }
    }
    let per_fn: Vec<String> = funcs
        .iter()
        .zip(&one_ulp)
        .filter(|(_, k)| **k > 0)
        .map(|(f, k)| format!("{f} {k}"))
        .collect();
    eprintln!("1-ulp differences from glibc: {}", per_fn.join(", "));
    assert!(
        bad.is_empty(),
        "{} of {} results differ:\n{}",
        bad.len(),
        got.len(),
        bad.iter().take(40).cloned().collect::<Vec<_>>().join("\n")
    );
    for (f, k) in funcs.iter().zip(&one_ulp) {
        assert!(*k * 200 <= n, "{f}: {k} of {n} results an ulp off glibc");
    }
}
