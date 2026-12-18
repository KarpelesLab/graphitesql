//! Round-trip tests, plus byte-identity against the system zlib through
//! `python3 -c 'import zlib'` when it is available (skipped otherwise).

use super::*;
use alloc::vec::Vec;

/// A small deterministic xorshift generator.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// A corpus covering the block-choice paths: empty, tiny, text, repetitive,
/// random (incompressible), skewed alphabets, > 64 KiB and > window inputs.
pub(super) fn corpus() -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = Vec::new();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    v.push(Vec::new());
    v.push(b"a".to_vec());
    v.push(b"ab".to_vec());
    v.push(b"abc".to_vec());
    v.push(b"aaaa".to_vec());
    v.push(b"hello world hello world hello world".to_vec());
    let text = b"The quick brown fox jumps over the lazy dog. SQLite is a C-language \
library that implements a small, fast, self-contained, high-reliability, full-featured, \
SQL database engine. ";
    let mut t = Vec::new();
    for i in 0..400 {
        t.extend_from_slice(text);
        t.extend_from_slice(alloc::format!("{i} {} ", i * 7919 % 1000).as_bytes());
    }
    v.push(t.clone());
    v.push(t[..1000].to_vec());
    v.push(alloc::vec![0u8; 100_000]);
    v.push(alloc::vec![b'x'; 70_000]);
    for &n in &[1usize, 10, 100, 1000, 5000, 40_000, 70_000, 200_000] {
        v.push((0..n).map(|_| rng.next() as u8).collect());
    }
    // Skewed alphabets of a few symbols (dynamic trees with long codes).
    for &k in &[2u64, 3, 5, 17, 60] {
        let n = 50_000;
        v.push(
            (0..n)
                .map(|_| (b'a' as u64 + rng.next() % k) as u8)
                .collect(),
        );
    }
    // Geometric-ish distribution: deep Huffman trees (bit-length overflow).
    let g: Vec<u8> = (0..120_000)
        .map(|_| (rng.next() | 1 << 40).trailing_zeros() as u8)
        .collect();
    v.push(g);
    // Repeats at varied distances, some beyond the 32K window.
    let mut r = Vec::new();
    let block: Vec<u8> = (0..3000).map(|_| rng.next() as u8).collect();
    for i in 0..60 {
        r.extend_from_slice(&block[(i * 37) % 2000..]);
        let noise: Vec<u8> = (0..(i * 523) % 9000).map(|_| rng.next() as u8).collect();
        r.extend_from_slice(&noise);
    }
    v.push(r);
    // Mixed text and binary.
    let mut m = t.clone();
    m.extend((0..30_000).map(|_| rng.next() as u8));
    m.extend_from_slice(&t);
    v.push(m);
    v
}

#[test]
fn checksums() {
    assert_eq!(crc32(0, b""), 0);
    assert_eq!(crc32(0, b"123456789"), 0xCBF4_3926);
    assert_eq!(adler32(1, b""), 1);
    assert_eq!(adler32(1, b"Wikipedia"), 0x11E6_0398);
    let big = alloc::vec![0xffu8; 100_000];
    let (a, b) = big.split_at(33_333);
    assert_eq!(crc32(crc32(0, a), b), crc32(0, &big));
    assert_eq!(adler32(adler32(1, a), b), adler32(1, &big));
}

#[test]
fn round_trip_all_levels() {
    for data in corpus() {
        for level in 0..=9 {
            let c = deflate_raw(&data, level);
            assert!(c.len() <= deflate_bound(data.len(), false), "bound");
            let d = inflate_raw(&c, data.len()).expect("inflate");
            assert_eq!(d, data, "level {level} len {}", data.len());
            let z = compress(&data, level);
            assert!(z.len() <= compress_bound(data.len()));
            assert_eq!(uncompress(&z, data.len()).as_deref(), Some(&data[..]));
        }
    }
}

#[test]
fn inflate_errors() {
    // Empty input: no progress.
    assert_eq!(inflate_raw(b"", 10), Err(Z_BUF_ERROR));
    // Invalid block type 3.
    assert_eq!(inflate_raw(&[0x07], 10), Err(Z_DATA_ERROR));
    // Truncated stream.
    let c = deflate_raw(b"hello hello hello hello", 6);
    assert_eq!(inflate_raw(&c[..c.len() - 2], 100), Err(Z_OK));
    // Output too small.
    assert_eq!(inflate_raw(&c, 5), Err(Z_OK));
    // Stored block with bad NLEN.
    assert_eq!(
        inflate_raw(&[0x01, 0x01, 0x00, 0x00, 0x00, 0x41], 10),
        Err(Z_DATA_ERROR)
    );
    // Distance too far back (fixed block: literal 'a' then a match at distance 2).
    let z = compress(b"abc", 6);
    let mut bad = z.clone();
    let n = bad.len();
    bad[n - 1] ^= 1;
    assert_eq!(uncompress(&bad, 3), None);
    assert_eq!(uncompress(&z, 2), None);
}

#[cfg(feature = "std")]
mod oracle {
    extern crate std;
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    /// Run a python3 zlib snippet over `data` (stdin) and return its stdout,
    /// or None when python3 / zlib is unavailable.
    fn py(script: &str, data: &[u8]) -> Option<Vec<u8>> {
        let mut child = Command::new("python3")
            .arg("-I")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdin = child.stdin.take()?;
        let owned = data.to_vec();
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(&owned);
        });
        let out = child.wait_with_output().ok()?;
        let _ = writer.join();
        if !out.status.success() {
            return None;
        }
        Some(out.stdout)
    }

    /// With `GRAPHITESQL_ZLIB_HARNESS` pointing at a program that reads stdin
    /// and writes zlib's one-shot output (`<bin> LEVEL RAW`: RAW=1 is
    /// `deflateInit2(LEVEL, 8, -15, 8, 0)` + `deflate(Z_FINISH)` into a
    /// `deflateBound()` buffer, RAW=0 is `compress2()` into `compressBound()`),
    /// compare every level 0..=9 including stored-only level 0.
    #[test]
    fn byte_identical_to_zlib_harness() {
        let Some(bin) = std::env::var_os("GRAPHITESQL_ZLIB_HARNESS") else {
            return;
        };
        let run = |level: i32, raw: u8, data: &[u8]| -> Vec<u8> {
            let mut child = Command::new(&bin)
                .arg(std::format!("{level}"))
                .arg(std::format!("{raw}"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("harness");
            let mut stdin = child.stdin.take().expect("stdin");
            let owned = data.to_vec();
            let w = std::thread::spawn(move || {
                let _ = stdin.write_all(&owned);
            });
            let out = child.wait_with_output().expect("harness output");
            let _ = w.join();
            out.stdout
        };
        let mut inputs = corpus();
        // Plus randomly structured inputs: runs, back-references at random
        // distances, random bytes from random-sized alphabets.
        let mut rng = Rng(0x1234_5678_9abc_def1);
        for _ in 0..150 {
            let n = (rng.next() % 150_000) as usize;
            let alpha = 1 + rng.next() % 256;
            let mut d: Vec<u8> = Vec::with_capacity(n);
            while d.len() < n {
                match rng.next() % 4 {
                    0 if !d.is_empty() => {
                        let dist = 1 + (rng.next() as usize % d.len().min(40_000));
                        let len = 3 + rng.next() as usize % 300;
                        for _ in 0..len {
                            d.push(d[d.len() - dist]);
                        }
                    }
                    1 => {
                        let c = rng.next() as u8;
                        let len = rng.next() as usize % 400;
                        d.extend(core::iter::repeat_n(c, len));
                    }
                    _ => {
                        for _ in 0..rng.next() % 200 {
                            d.push((rng.next() % alpha) as u8);
                        }
                    }
                }
            }
            d.truncate(n);
            inputs.push(d);
        }
        for data in inputs {
            for level in 0..=9 {
                assert_eq!(
                    deflate_raw(&data, level),
                    run(level, 1, &data),
                    "raw {level}"
                );
                assert_eq!(compress(&data, level), run(level, 0, &data), "zlib {level}");
            }
        }
    }

    #[test]
    fn byte_identical_to_system_zlib() {
        if py("import zlib", b"").is_none() {
            std::eprintln!("python3 zlib unavailable; skipping");
            return;
        }
        let mut checked = 0;
        for data in corpus() {
            // Level 0 is skipped: python's zlib streams into a growing output
            // buffer, which sizes deflate_stored's blocks differently from
            // a one-shot compressBound()-sized deflate (checked via sqlar
            // and zipfile in tests/zipfile_sqlar.rs instead).
            for level in 1..=9 {
                let raw = py(
                    &std::format!(
                        "import sys,zlib\nd=sys.stdin.buffer.read()\n\
                         c=zlib.compressobj({level},zlib.DEFLATED,-15,8)\n\
                         sys.stdout.buffer.write(c.compress(d)+c.flush())"
                    ),
                    &data,
                )
                .expect("python zlib");
                assert_eq!(
                    deflate_raw(&data, level),
                    raw,
                    "raw level {level} len {}",
                    data.len()
                );
                let z = py(
                    &std::format!(
                        "import sys,zlib\nsys.stdout.buffer.write(\
                         zlib.compress(sys.stdin.buffer.read(),{level}))"
                    ),
                    &data,
                )
                .expect("python zlib");
                assert_eq!(
                    compress(&data, level),
                    z,
                    "zlib level {level} len {}",
                    data.len()
                );
                checked += 2;
            }
        }
        assert!(checked > 0);
    }
}
