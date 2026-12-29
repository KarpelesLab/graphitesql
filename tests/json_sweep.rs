//! A differential sweep of the JSON functions over generated JSON / JSON5
//! texts — valid and damaged, with deep nesting, edge numbers, escapes,
//! surrogates, control characters and invalid UTF-8 — and over the JSONB
//! those texts convert to. Every document goes through the scalar
//! functions, the editors, `->` / `->>` and `json_each` / `json_tree`, in
//! both `sqlite3` and graphitesql; stdout and stderr must match byte for
//! byte. The generator is a fixed-seed PRNG, so the sweep is deterministic.

#![cfg(feature = "std")]

use std::fmt::Write as _;
use std::io::Write as _;
use std::process::{Command, Stdio};

fn run(bin: &str, script: &str) -> (Vec<u8>, Vec<u8>) {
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
    (out.stdout, out.stderr)
}

/// splitmix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, pct: usize) -> bool {
        self.below(100) < pct
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }
}

/// Each table lists the canonical-JSON choices first, then the JSON5
/// ones, then the malformed ones; a document's level picks from a prefix.
struct Table<T: 'static> {
    xs: &'static [T],
    strict: usize,
    json5: usize,
}

const WS: Table<&[u8]> = Table {
    xs: &[
        b"",
        b"",
        b"",
        b" ",
        b"\t",
        b"\n",
        b"\r\n",
        b"\x0b",
        b"\x0c",
        b"/*c*/",
        b"// line\n",
        b"/**/",
        b"\xc2\xa0",
        b"\xef\xbb\xbf",
        b"\xe2\x80\xa8",
        b"\xe2\x80\x83",
        b"\xe3\x80\x80",
        b"\xe1\x9a\x80",
        b"\xe2\x81\x9f",
        b"/*",
        b"/",
        b"\xe2\x80",
    ],
    strict: 7,
    json5: 19,
};

const NUMBERS: Table<&str> = Table {
    xs: &[
        "0",
        "-0",
        "1",
        "-1",
        "42",
        "9223372036854775807",
        "9223372036854775808",
        "-9223372036854775808",
        "-9223372036854775809",
        "18446744073709551616",
        "123456789012345678901234567890",
        "0.5",
        "-0.0",
        "1.5e3",
        "1E-2",
        "1e+2",
        "2.5E+10",
        "1e999",
        "-1e999",
        "9.9e999",
        "1.7976931348623157e308",
        "4.9e-324",
        "1e-400",
        // JSON5
        "0x1F",
        "0X1f",
        "-0x10",
        "0xFFFFFFFFFFFFFFFF",
        "0x7FFFFFFFFFFFFFFF",
        "0x8000000000000000",
        "0x1ffffffffffffffff",
        "+1",
        "+0.5",
        "+.5",
        ".5",
        "-.5",
        "5.",
        "-5.",
        "1.e5",
        ".5e2",
        "+1e3",
        "Infinity",
        "-Infinity",
        "+Infinity",
        "inf",
        "-inf",
        "+inf",
        "INF",
        "infinity",
        "NaN",
        "nan",
        "QNaN",
        "SNaN",
        "snan",
        // malformed
        "-NaN",
        "01",
        "-01",
        "00",
        "1.2.3",
        "1e",
        "1e+",
        "1ee2",
        ".",
        "-",
        "+",
        "0x",
        "0xg",
        "1.5e3.2",
        "Infinityx",
        "nanx",
    ],
    strict: 23,
    json5: 53,
};

const KEYWORDS: Table<&str> = Table {
    xs: &[
        "true", "false", "null", "tru", "nul", "fals", "truex", "nullx", "True", "NULL", "t", "n",
    ],
    strict: 3,
    json5: 3,
};

const ESCAPES: Table<&[u8]> = Table {
    xs: &[
        b"\\n",
        b"\\\"",
        b"\\\\",
        b"\\/",
        b"\\b",
        b"\\f",
        b"\\r",
        b"\\t",
        b"\\u0041",
        b"\\u00e9",
        b"\\u0000",
        b"\\u001f",
        b"\\u20AC",
        b"\\ud83d\\ude00",
        b"\\ud83d",
        b"\\ude00",
        b"\\udbff\\udfff",
        b"\\uD800x",
        // JSON5
        b"\\x41",
        b"\\x7f",
        b"\\xff",
        b"\\v",
        b"\\0",
        b"\\'",
        b"\\\n",
        b"\\\r\n",
        b"\\\r",
        b"\\\xe2\x80\xa8",
        b"\\\xe2\x80\xa9",
        // malformed
        b"\\u12",
        b"\\uzzzz",
        b"\\x4",
        b"\\01",
        b"\\q",
        b"\\",
    ],
    strict: 18,
    json5: 29,
};

const RAW: Table<&[u8]> = Table {
    xs: &[
        b"a",
        b"b",
        b"Z",
        b" ",
        b"_",
        b"$",
        b"'",
        b"\"",
        b"\x7f",
        b"\xc3\xa9",
        b"\xe2\x82\xac",
        b"\xf0\x9f\x98\x80",
        b"\xe2\x80\xa8",
        b"\x80",
        b"\xff",
        b"\xc3",
        b"\xe2\x82",
        b"\xed\xa0\x80",
        b"\xf4\x8f\xbc\x80",
        b"\xc0\xaf",
        // JSON5 (control characters)
        b"\x01",
        b"\x1f",
        b"\t",
        b"\n",
    ],
    strict: 20,
    json5: 24,
};

struct Gen {
    rng: Rng,
    out: Vec<u8>,
    /// 0: canonical JSON, 1: JSON5, 2: anything.
    level: u8,
}

impl Gen {
    fn pick<T: Copy>(&mut self, t: &Table<T>) -> T {
        let n = match self.level {
            0 => t.strict,
            1 => t.json5,
            // Mostly well formed even so.
            _ if self.rng.chance(80) => t.json5,
            _ => t.xs.len(),
        };
        t.xs[self.rng.below(n)]
    }

    fn ws(&mut self) {
        let w = self.pick(&WS);
        self.out.extend_from_slice(w);
    }

    fn string_body(&mut self, delim: u8) {
        let n = self.rng.below(6);
        for _ in 0..n {
            match self.rng.below(10) {
                0..=4 => {
                    let r = self.pick(&RAW);
                    if r == [delim] {
                        self.out.push(b'\\');
                    }
                    self.out.extend_from_slice(r);
                }
                5..=7 => {
                    let e = self.pick(&ESCAPES);
                    self.out.extend_from_slice(e);
                }
                _ => {
                    let w = self.rng.below(26) as u8;
                    self.out.push(b'a' + w);
                }
            }
        }
    }

    fn string(&mut self) {
        let delim = if self.level > 0 && self.rng.chance(15) {
            b'\''
        } else {
            b'"'
        };
        self.out.push(delim);
        self.string_body(delim);
        self.out.push(delim);
    }

    fn key(&mut self) {
        let k = if self.level == 0 {
            0
        } else if self.level == 1 {
            self.rng.below(9)
        } else {
            self.rng.below(10)
        };
        match k {
            0..=4 => self.string(),
            5 => {
                let k = *self.rng.pick(&["a", "b", "$x", "_k", "a1", "\\u0061b"][..]);
                self.out.extend_from_slice(k.as_bytes());
            }
            6 => {
                let k = *self
                    .rng
                    .pick(&["true", "null", "Infinity", "NaN", "x\u{e9}"][..]);
                self.out.extend_from_slice(k.as_bytes());
            }
            7 | 8 => self.out.extend_from_slice(b"\"a\""),
            _ => self.number(),
        }
    }

    fn number(&mut self) {
        let n = self.pick(&NUMBERS);
        self.out.extend_from_slice(n.as_bytes());
    }

    fn trailing_comma(&mut self, n: usize) {
        if n > 0 && self.level > 0 && self.rng.chance(15) {
            self.out.push(b',');
        }
    }

    fn value(&mut self, depth: usize) {
        self.ws();
        let leaf = depth >= 4 || self.rng.chance(45);
        if leaf {
            match self.rng.below(10) {
                0..=3 => self.number(),
                4..=6 => self.string(),
                _ => {
                    let k = self.pick(&KEYWORDS);
                    self.out.extend_from_slice(k.as_bytes());
                }
            }
        } else if self.rng.chance(50) {
            self.out.push(b'[');
            let n = self.rng.below(5);
            for i in 0..n {
                if i > 0 {
                    self.ws();
                    self.out.push(b',');
                }
                self.value(depth + 1);
            }
            self.trailing_comma(n);
            self.ws();
            self.out.push(b']');
        } else {
            self.out.push(b'{');
            let n = self.rng.below(5);
            for i in 0..n {
                if i > 0 {
                    self.ws();
                    self.out.push(b',');
                }
                self.ws();
                self.key();
                self.ws();
                self.out.push(b':');
                self.value(depth + 1);
            }
            self.trailing_comma(n);
            self.ws();
            self.out.push(b'}');
        }
        self.ws();
    }

    /// One document: mostly well formed, some damaged.
    fn doc(&mut self) -> Vec<u8> {
        self.out.clear();
        self.level = match self.rng.below(20) {
            0..=7 => 0,
            8..=15 => 1,
            _ => 2,
        };
        self.value(0);
        let mut d = std::mem::take(&mut self.out);
        if self.rng.chance(12) && !d.is_empty() {
            match self.rng.below(4) {
                0 => {
                    let i = self.rng.below(d.len());
                    d.remove(i);
                }
                1 => {
                    let i = self.rng.below(d.len() + 1);
                    let c = *self.rng.pick(&b"[]{},:\"'\\\x00x5.-"[..]);
                    d.insert(i, c);
                }
                2 => {
                    let i = self.rng.below(d.len());
                    d.truncate(i);
                }
                _ => {
                    let i = self.rng.below(d.len());
                    d[i] = *self.rng.pick(&b"\x00\x01 }]\"\xff"[..]);
                }
            }
        }
        d
    }
}

fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for c in b {
        let _ = write!(s, "{c:02X}");
    }
    s
}

/// The statements run on document `id` (the column `j` of row `id` of
/// table `d`; `b` is its JSONB when it converts).
fn statements(script: &mut String, id: usize) {
    let j = format!("(SELECT j FROM d WHERE id={id})");
    let b = format!("(SELECT b FROM d WHERE id={id})");
    let paths = [
        "'$'",
        "'$[0]'",
        "'$[1]'",
        "'$[#-1]'",
        "'$.a'",
        "'$.\"a\"'",
        "'$.b[0]'",
        "'$[0].a'",
        "'$[1][0]'",
        "'$.x\u{e9}'",
    ];
    let q = |script: &mut String, s: String| {
        let _ = writeln!(script, "SELECT {id}, {s};");
    };
    q(script, format!("hex(json({j}))"));
    q(script, format!("hex(jsonb({j}))"));
    q(
        script,
        (1..=15)
            .map(|f| format!("json_valid({j},{f})"))
            .collect::<Vec<_>>()
            .join(","),
    );
    q(
        script,
        format!("json_valid({b},4), json_valid({b},8), json_valid({b},3)"),
    );
    q(
        script,
        format!("json_error_position({j}), json_error_position({b})"),
    );
    q(script, format!("json_type({j}), json_array_length({j})"));
    for p in &paths {
        q(
            script,
            format!(
                "json_type({j},{p}), quote(json_extract({j},{p})), hex(jsonb_extract({j},{p}))"
            ),
        );
        q(
            script,
            format!(
                "json_array_length({j},{p}), quote(json_extract({b},{p})), hex(jsonb_extract({b},{p}))"
            ),
        );
    }
    q(
        script,
        format!(
            "quote(json_extract({j},'$[0]','$.a','$[#-1]')), hex(jsonb_extract({b},'$[0]','$.a'))"
        ),
    );
    for a in ["'a'", "0", "-1", "1", "'$[0]'", "'[0]'", "'x\u{e9}'", "'b'"] {
        q(
            script,
            format!("quote({j} -> {a}), quote({j} ->> {a}), quote({b} -> {a})"),
        );
    }
    q(script, format!("hex(json_pretty({j}))"));
    q(script, format!("hex(json_pretty({b}, '\t'))"));
    q(
        script,
        format!("hex(json_quote({j})), hex(json_quote(json({j})))"),
    );
    q(
        script,
        format!(
            "hex(json_array({j}, json({j}))), hex(jsonb_array({b})), hex(json_object('k', json({j})))"
        ),
    );
    q(script, format!("hex(json_set({j},'$.a',99,'$[0]','x'))"));
    q(script, format!("hex(jsonb_set({b},'$.b[0]',json('[1]')))"));
    q(
        script,
        format!("hex(json_insert({j},'$[#]',json('{{\"z\":1}}'),'$.n',null))"),
    );
    q(
        script,
        format!("hex(json_replace({j},'$[0]',1.5,'$.a','v'))"),
    );
    q(script, format!("hex(json_array_insert({j},'$[0]',7))"));
    q(script, format!("hex(json_remove({j},'$[0]','$.a'))"));
    q(script, format!("hex(jsonb_remove({b},'$[#-1]'))"));
    q(
        script,
        format!("hex(json_patch({j},'{{\"a\":null,\"b\":{{\"c\":1}}}}'))"),
    );
    q(
        script,
        format!("hex(json_patch('{{\"a\":1,\"b\":2}}',{j}))"),
    );
    q(script, format!("hex(jsonb_patch({b},{b}))"));
    let _ = writeln!(
        script,
        "SELECT {id}, key, quote(value), type, quote(atom), id, parent, fullkey, path \
         FROM json_tree({j});"
    );
    let _ = writeln!(
        script,
        "SELECT {id}, key, quote(value), type, id, fullkey, path FROM json_each({j});"
    );
    let _ = writeln!(
        script,
        "SELECT {id}, key, hex(value), type, id, parent, fullkey, path FROM jsonb_tree({b});"
    );
    for p in ["'$.a'", "'$[0]'", "'$[1]'"] {
        let _ = writeln!(
            script,
            "SELECT {id}, key, quote(value), type, id, parent, fullkey, path \
             FROM json_tree({j}, {p});"
        );
        let _ = writeln!(
            script,
            "SELECT {id}, key, quote(value), id, fullkey, path FROM json_each({b}, {p});"
        );
    }
    let _ = writeln!(
        script,
        "SELECT {id}, hex(json_group_array(value)), hex(json_group_object(fullkey, value)) \
         FROM json_tree({j});"
    );
    if id % 4 == 0 {
        // Odd and malformed paths, and edits that build substructure.
        for p in [
            "'$.a.b'",
            "'$[#-2]'",
            "'$[#]'",
            "'$.\"a b\"'",
            "'$.a[0][1]'",
            "'$[ 0]'",
            "'$.'",
            "'$['",
            "'$a'",
            "'$.a\\'",
            "'$.\"'",
            "'$[-1]'",
            "'$[#-0]'",
            "'$[1x]'",
            "'$.\"a\\u0062\"'",
            "'$.\"\\\"\"'",
            "'$.\u{e9}'",
            "'$[00]'",
            "'$[9999999999999999999]'",
            "'$.a.'",
            "'$..a'",
            "'$.*'",
        ] {
            q(
                script,
                format!(
                    "quote(json_extract({j},{p})), json_type({b},{p}), \
                 hex(json_set({j},{p},1)), hex(json_insert({b},{p},json('[]')))"
                ),
            );
            q(
                script,
                format!(
                    "hex(json_remove({j},{p})), hex(json_array_insert({j},{p},2)), \
                 hex(json_replace({j},{p},'r'))"
                ),
            );
        }
        q(
            script,
            format!("hex(json_set({j},'$.x.y[0]',1,'$.x.z','w'))"),
        );
        q(script, format!("hex(jsonb_set({b},'$[#].q',2))"));
    }
}

/// Deeply nested documents, around `JSON_MAX_DEPTH` (1000).
fn deep_docs() -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    for n in [998usize, 999, 1000, 1001, 1500] {
        v.push([b"[".repeat(n), b"]".repeat(n)].concat());
        let mut o = Vec::new();
        for _ in 0..n {
            o.extend_from_slice(b"{\"a\":");
        }
        o.push(b'1');
        o.extend_from_slice(&b"}".repeat(n));
        v.push(o);
    }
    v.push(b"[".repeat(1200));
    v
}

fn sweep(seed: u64, n_docs: usize) {
    let mut g = Gen {
        rng: Rng(seed),
        out: Vec::new(),
        level: 0,
    };
    let mut script = String::from("CREATE TABLE d(id INTEGER PRIMARY KEY, j, b);\n");
    let mut docs: Vec<Vec<u8>> = (0..n_docs).map(|_| g.doc()).collect();
    // A few non-text documents.
    for v in ["1", "-2.5", "x'5b315d'", "x'13'", "x'0b'", "''"] {
        let _ = writeln!(script, "INSERT INTO d(id, j) VALUES({}, {v});", docs.len());
        docs.push(Vec::new());
    }
    for (i, d) in docs.iter().enumerate() {
        if !d.is_empty() {
            let _ = writeln!(
                script,
                "INSERT INTO d(id, j) VALUES({i}, CAST(x'{}' AS TEXT));",
                hex(d)
            );
        }
    }
    script.push_str("UPDATE d SET b = CASE WHEN json_valid(j, 2) THEN jsonb(j) END;\n");
    for i in 0..docs.len() {
        statements(&mut script, i);
    }
    check(&script, &format!("sweep seed {seed}"));
}

fn check(script: &str, label: &str) {
    if let Ok(dir) = std::env::var("JSON_SWEEP_SAVE") {
        let _ = std::fs::write(
            std::path::Path::new(&dir).join(format!("{}.sql", label.replace(' ', "_"))),
            script,
        );
    }
    let s = run("sqlite3", script);
    let g = run(env!("CARGO_BIN_EXE_graphitesql"), script);
    if s != g {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("json_sweep_{}.sql", label.replace(' ', "_")));
        let _ = std::fs::write(&path, script);
        let first_diff = |a: &[u8], b: &[u8]| -> String {
            let al: Vec<&[u8]> = a.split(|&c| c == b'\n').collect();
            let bl: Vec<&[u8]> = b.split(|&c| c == b'\n').collect();
            for k in 0..al.len().max(bl.len()) {
                let x = al.get(k).copied().unwrap_or(b"<eof>");
                let y = bl.get(k).copied().unwrap_or(b"<eof>");
                if x != y {
                    return format!(
                        "line {}:\n  sqlite3:  {}\n  graphite: {}",
                        k + 1,
                        String::from_utf8_lossy(x),
                        String::from_utf8_lossy(y)
                    );
                }
            }
            String::from("(same)")
        };
        panic!(
            "{label}: output differs from sqlite3 (script saved to {})\nstdout {}\nstderr {}",
            path.display(),
            first_diff(&s.0, &g.0),
            first_diff(&s.1, &g.1)
        );
    }
}

fn have_oracle() -> bool {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 CLI not found; skipping");
        return false;
    }
    true
}

#[test]
fn json_sweep_generated() {
    if !have_oracle() {
        return;
    }
    let n: usize = std::env::var("JSON_SWEEP_DOCS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(150);
    let seeds: Vec<u64> = match std::env::var("JSON_SWEEP_SEED") {
        Ok(v) => v.split(',').filter_map(|x| x.parse().ok()).collect(),
        Err(_) => vec![0x5eed_0001, 0x5eed_0002],
    };
    for seed in seeds {
        sweep(seed, n);
    }
}

#[test]
fn json_sweep_deep() {
    if !have_oracle() {
        return;
    }
    let mut script = String::new();
    for (i, d) in deep_docs().iter().enumerate() {
        let j = format!("CAST(x'{}' AS TEXT)", hex(d));
        let _ = writeln!(
            script,
            "SELECT {i}, length(json({j})), json_valid({j}), json_valid({j}, 8), json_error_position({j});"
        );
        let _ = writeln!(
            script,
            "SELECT {i}, length(jsonb({j})), json_type({j}), json_array_length({j});"
        );
        let _ = writeln!(
            script,
            "SELECT {i}, json_valid(jsonb({j}), 8), json_error_position(jsonb({j}));"
        );
        let _ = writeln!(
            script,
            "SELECT {i}, count(*), max(length(fullkey)) FROM json_tree({j});"
        );
        let _ = writeln!(
            script,
            "SELECT {i}, length(json_pretty({j})), length(json_set({j}, '$[0]', 1));"
        );
        let _ = writeln!(
            script,
            "SELECT {i}, length(json_array(json({j}))), length(jsonb_array(jsonb({j})));"
        );
    }
    check(&script, "deep");
}
