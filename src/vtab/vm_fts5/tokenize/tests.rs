//! Tests of the built-in tokenizers: hand-checked streams, the porter
//! vocabulary of SQLite's `fts5porter.test`, and (with `std`) token
//! streams compared with the `sqlite3` CLI.

use super::*;
use alloc::string::ToString;
use alloc::vec;

/// `(tflags, token, iStart, iEnd)` of every token of `text`.
pub(crate) fn tokens(az_arg: &[&str], flags: i32, text: &[u8]) -> Vec<(i32, Vec<u8>, i32, i32)> {
    let args: Vec<String> = az_arg.iter().map(|s| s.to_string()).collect();
    let (tok, _) = create_tokenizer(&args).expect("create tokenizer");
    let mut out = Vec::new();
    tok.tokenize(flags, text, None, &mut |tf, t, s, e| {
        out.push((tf, t.to_vec(), s, e));
        Ok(())
    })
    .expect("tokenize");
    out
}

/// The token strings of `text` (lossy UTF-8).
fn terms(az_arg: &[&str], text: &str) -> Vec<String> {
    tokens(az_arg, FTS5_TOKENIZE_DOCUMENT, text.as_bytes())
        .into_iter()
        .map(|(_, t, _, _)| String::from_utf8_lossy(&t).into_owned())
        .collect()
}

fn create(az_arg: &[&str]) -> Result<(Box<dyn Fts5Tokenizer>, i32)> {
    let args: Vec<String> = az_arg.iter().map(|s| s.to_string()).collect();
    create_tokenizer(&args)
}

#[test]
fn unicode61_basic() {
    let t = tokens(
        &[],
        FTS5_TOKENIZE_DOCUMENT,
        "Hello, Wörld! ÉCOLE".as_bytes(),
    );
    assert_eq!(
        t,
        vec![
            (0, b"hello".to_vec(), 0, 5),
            (0, b"world".to_vec(), 7, 13),
            (0, b"ecole".to_vec(), 15, 21),
        ]
    );
    assert_eq!(
        terms(&["unicode61", "remove_diacritics", "0"], "Wörld"),
        ["wörld"]
    );
    assert_eq!(
        terms(&["unicode61", "tokenchars", "-"], "a-b c_d"),
        ["a-b", "c", "d"]
    );
    assert_eq!(terms(&["unicode61", "separators", "x"], "axb"), ["a", "b"]);
    assert!(terms(&[], "").is_empty());
    assert!(terms(&[], " \t.,").is_empty());
}

#[test]
fn ascii_basic() {
    let t = tokens(&["ascii"], 0, "Hé-llo WORLD".as_bytes());
    assert_eq!(
        t,
        vec![
            (0, "hé".as_bytes().to_vec(), 0, 3),
            (0, b"llo".to_vec(), 4, 7),
            (0, b"world".to_vec(), 8, 13)
        ]
    );
}

#[test]
fn trigram_basic() {
    let t = tokens(&["trigram"], 0, b"AbCd");
    assert_eq!(
        t,
        vec![(0, b"abc".to_vec(), 0, 3), (0, b"bcd".to_vec(), 1, 4)]
    );
    assert!(tokens(&["trigram"], 0, b"ab").is_empty());
    let t = tokens(&["trigram", "case_sensitive", "1"], 0, b"AbC");
    assert_eq!(t, vec![(0, b"AbC".to_vec(), 0, 3)]);
    let (_, pat) = create(&["trigram"]).unwrap();
    assert_eq!(pat, FTS5_PATTERN_LIKE);
    let (_, pat) = create(&["trigram", "case_sensitive", "1"]).unwrap();
    assert_eq!(pat, FTS5_PATTERN_GLOB);
    let (_, pat) = create(&["trigram", "remove_diacritics", "1"]).unwrap();
    assert_eq!(pat, FTS5_PATTERN_NONE);
    let (_, pat) = create(&["porter", "trigram"]).unwrap();
    assert_eq!(pat, FTS5_PATTERN_NONE);
}

#[test]
fn porter_basic() {
    assert_eq!(
        terms(&["porter"], "Running quickly, caresses ponies cats"),
        ["run", "quickli", "caress", "poni", "cat"]
    );
    // Tokens longer than 64 bytes are not stemmed.
    let long = "x".repeat(70) + "ing";
    assert_eq!(terms(&["porter"], &long), [long]);
    // Flags pass through.
    let t = tokens(
        &["porter"],
        FTS5_TOKENIZE_QUERY | FTS5_TOKENIZE_PREFIX,
        b"runs",
    );
    assert_eq!(t, vec![(0, b"run".to_vec(), 0, 4)]);
}

#[test]
fn constructor_errors() {
    for bad in [
        &["unicode61", "remove_diacritics", "3"][..],
        &["unicode61", "remove_diacritics", "01"],
        &["unicode61", "remove_diacritics", ""],
        &["unicode61", "categories", "Xx"],
        &["unicode61", "categories", "L"],
        &["unicode61", "foo", "bar"],
        &["unicode61", "tokenchars"],
        &["ascii", "x"],
        &["ascii", "foo", "1"],
        &["trigram", "case_sensitive", "2"],
        &["trigram", "case_sensitive", "1", "remove_diacritics", "1"],
        &["trigram", "x"],
        &["porter", "nosuch"],
        &["porter", "ascii", "x"],
        &["porter", "trigram", "case_sensitive", "2"],
    ] {
        match create(bad) {
            Err(Error::Error(m)) => assert!(!m.starts_with("no such tokenizer"), "{bad:?}: {m}"),
            Err(e) => panic!("{bad:?}: {e:?}"),
            Ok(_) => panic!("{bad:?} accepted"),
        }
    }
    match create(&["nosuch", "a"]) {
        Err(Error::Error(m)) => assert_eq!(m, "no such tokenizer: nosuch"),
        _ => panic!(),
    }
    assert!(create(&["PoRtEr", "AsCiI"]).is_ok());
    assert!(create(&["unicode61", "categories", "  L*\tN*  "]).is_ok());
}

/// Every byte string tokenizes without panicking, with offsets inside the
/// text.
#[test]
fn arbitrary_bytes() {
    let mut seed = 0x1234_5678_u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let configs: &[&[&str]] = &[
        &[],
        &[
            "unicode61",
            "remove_diacritics",
            "2",
            "categories",
            "L* N* Co M* S*",
        ],
        &["ascii"],
        &["porter"],
        &["trigram"],
        &["trigram", "case_sensitive", "1"],
        &["trigram", "remove_diacritics", "2"],
    ];
    for _ in 0..300 {
        let n = (next() % 40) as usize;
        let text: Vec<u8> = (0..n)
            .map(|_| {
                let r = next();
                match r % 4 {
                    0 => b"aZ .\x00"[(r >> 8) as usize % 5],
                    _ => (r >> 8) as u8,
                }
            })
            .collect();
        for c in configs {
            for (_, _, s, e) in tokens(c, 0, &text) {
                assert!(0 <= s && s <= e && e as usize <= text.len());
            }
        }
    }
}

const PORTER_VOCAB: &str = include_str!("porter_vocab.txt");

fn check_porter_vocab(vocab: &str) -> usize {
    let mut n = 0;
    let args = [String::from("porter")];
    let (tok, _) = create_tokenizer(&args).unwrap();
    let mut it = vocab.split_whitespace();
    while let (Some(w), Some(stem)) = (it.next(), it.next()) {
        let mut got = Vec::new();
        tok.tokenize(0, w.as_bytes(), None, &mut |_, t, _, _| {
            got.push(t.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            got.first().map(|t| String::from_utf8_lossy(t).into_owned()),
            Some(String::from(stem)),
            "porter({w})"
        );
        n += 1;
    }
    n
}

/// A sample of the `test_vocab` of SQLite's ext/fts5/test/fts5porter.test.
#[test]
fn porter_vocab_sample() {
    assert!(check_porter_vocab(PORTER_VOCAB) > 3000);
}

/// The whole `test_vocab` of fts5porter.test, when the SQLite sources are
/// present (`reference/`).
#[cfg(feature = "std")]
#[test]
fn porter_vocab_full() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/reference/sqlite-src-3550000/ext/fts5/test/fts5porter.test"
    );
    let path = std::env::var("GRAPHITESQL_FTS5PORTER_TEST").unwrap_or_else(|_| String::from(path));
    let Ok(src) = std::fs::read_to_string(&path) else {
        return;
    };
    let Some(body) = src.split("set test_vocab {").nth(1) else {
        return;
    };
    let body = body.split('}').next().unwrap_or("");
    assert!(check_porter_vocab(body) > 20000);
}

// ---------------------------------------------------------------------------
// Comparison with the sqlite3 CLI
// ---------------------------------------------------------------------------

/// Run `sql` with the `sqlite3` CLI (3.55 or later) on an in-memory
/// database: `(stdout, stderr)`, `None` when no suitable CLI is found.
#[cfg(feature = "std")]
pub(crate) fn oracle(sql: &str) -> Option<(String, String)> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let run = |sql: &str| -> Option<(String, String)> {
        let mut child = Command::new("sqlite3")
            .arg(":memory:")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        child.stdin.take()?.write_all(sql.as_bytes()).ok()?;
        let out = child.wait_with_output().ok()?;
        Some((
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ))
    };
    let (v, _) = run("SELECT sqlite_version();")?;
    let mut parts = v.trim().split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let (major, minor) = (parts.next()?, parts.next()?);
    if (major, minor) < (3, 55) {
        return None;
    }
    run(sql)
}

/// Upper-case hex of `b` (SQL `hex()`).
pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|c| alloc::format!("{c:02X}")).collect()
}

/// The `tokenize=` option of a CREATE VIRTUAL TABLE for `az_arg`.
pub(crate) fn tokenize_option(az_arg: &[&str]) -> String {
    if az_arg.is_empty() {
        return String::new();
    }
    let spec: Vec<String> = az_arg
        .iter()
        .map(|a| alloc::format!("'{}'", a.replace('\'', "''")))
        .collect();
    alloc::format!(", tokenize=\"{}\"", spec.join(" ").replace('"', "\"\""))
}

/// Texts covering scripts, folding, diacritics, punctuation, emoji and
/// invalid UTF-8.
pub(crate) fn sample_texts() -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = [
        "Hello, World! The quick brown fox jumps over the lazy dog.",
        "Ünïcödé façade naïve résumé Ångström ÀÉÎÕÜ àéîõü Œuvre ŒŒ",
        "Καλημέρα ΚΌΣΜΕ ἀρχή ΣΊΣΥΦΟΣ ς Ω ώ ϐ",
        "Привет МИР Ёлка йод ЙОД Ђ ѣ Ѫ",
        "中文字符测试 日本語のテキスト カタカナ 한국어 텍스트",
        "emoji 😀 test🎉ok ❤️ 👍🏽 a😀b",
        "e\u{301}cole a\u{308}b \u{301}x o\u{328}\u{301} n\u{303}",
        "foo_bar-baz o'neil x.y 3.14 1,000 #tag @user a+b=c",
        "",
        "   \t\n  ",
        "ǅungla ǈ Ǆ ŉ ß ẞ ﬁ İstanbul ı Ǳ ǲ ǳ",
        "ＡＢＣ ｄｅｆ １２３ 𐐀𐐁 𐐨",
        "ⅰⅱⅲ Ⅻ ① ²³ ½ ٣٤ ߁",
        "Caresses ponies ties caress cats feed agreed plastered bled motoring sing \
         conflated troubled sized hopping tanned falling hissing fizzed failing filing \
         happy sky relational conditional rational valenci hesitanci digitizer \
         conformabli radicalli differentli vileli analogousli vietnamization \
         predication operator feudalism decisiveness hopefulness callousness \
         formaliti sensitiviti sensibiliti triplicate formative formalize \
         electriciti electrical hopeful goodness revival allowance inference \
         airliner gyroscopic adjustable defensible irritant replacement adjustment \
         dependent adoption homologou communism activate angulariti homologous \
         effective bowdlerize probate rate cease controll roll",
        "Generalizations OSCILLATORS oscillating Running RUNS ran a aa aaa ies sses ss s yy",
    ]
    .iter()
    .map(|s| s.as_bytes().to_vec())
    .collect();
    v.push(b"ab\xffcd \xc3( \x80\x80x \xe2\x82 tail\xc3".to_vec());
    v.push(b"\xf0\x9f\x98 \xc0\xaf \xe0\x80\xafz \xed\xa0\x80y \xef\xbf\xbe \xef\xbf\xbf".to_vec());
    v.push(b"\xf8\x88\x80\x80\x80x \xfc\x84\x80\x80\x80\x80y \xfe\xff \xf4\x90\x80\x80 q".to_vec());
    v.push(b"a\x00b \x00\x00 c\x00".to_vec());
    v.push(b"x\xc3\xa9\x80\x80\x80\x80\x80\x80\x80\x80y".to_vec());
    v.push(
        ("a".repeat(100) + " " + &"é".repeat(60) + " " + &"generalization".repeat(5)).into_bytes(),
    );
    v
}

/// Tokenizer configurations compared with sqlite3.
pub(crate) fn sample_configs() -> Vec<Vec<&'static str>> {
    [
        &[][..],
        &["unicode61"],
        &["unicode61", "remove_diacritics", "0"],
        &["unicode61", "remove_diacritics", "2"],
        &["unicode61", "tokenchars", "-_'.@#"],
        &["unicode61", "separators", "aeé€"],
        &["unicode61", "categories", "L* N* Co Mn"],
        &["unicode61", "categories", "Lu Nd", "tokenchars", "😀é"],
        &["unicode61", "categories", "L* N* Co So", "separators", "😀"],
        &[
            "unicode61",
            "remove_diacritics",
            "0",
            "categories",
            "C* L* M* N* P* S* Z*",
        ],
        &[
            "UNICODE61",
            "REMOVE_DIACRITICS",
            "2",
            "TokenChars",
            "\u{301}",
        ],
        &["ascii"],
        &["ascii", "tokenchars", "-_", "separators", "xé"],
        &["porter"],
        &["porter", "ascii"],
        &["porter", "unicode61", "remove_diacritics", "0"],
        &["porter", "porter", "unicode61", "tokenchars", "-"],
        &["trigram"],
        &["trigram", "case_sensitive", "1"],
        &["trigram", "remove_diacritics", "1"],
        &["trigram", "case_sensitive", "0", "remove_diacritics", "2"],
    ]
    .iter()
    .map(|c| c.to_vec())
    .collect()
}

/// Token strings and positions match sqlite3's (via an fts5vocab
/// `instance` table) for every sample configuration and text.
#[cfg(feature = "std")]
#[test]
fn token_streams_match_sqlite3() {
    use core::fmt::Write;
    let texts = sample_texts();
    for cfg in sample_configs() {
        let mut sql = alloc::format!(
            "CREATE VIRTUAL TABLE t USING fts5(x{});\n",
            tokenize_option(&cfg)
        );
        let mut expect = String::new();
        for (i, text) in texts.iter().enumerate() {
            let doc = i + 1;
            let _ = writeln!(
                sql,
                "INSERT INTO t(rowid, x) VALUES({doc}, CAST(X'{}' AS TEXT));",
                hex(text)
            );
            for (pos, (_, tok, _, _)) in tokens(&cfg, FTS5_TOKENIZE_DOCUMENT, text)
                .iter()
                .enumerate()
            {
                let _ = writeln!(expect, "{doc}|{pos}|{}", hex(tok));
            }
        }
        sql.push_str(
            "CREATE VIRTUAL TABLE v USING fts5vocab(t, instance);\n\
             SELECT doc, offset, hex(term) FROM v ORDER BY doc, offset;\n",
        );
        let Some((out, err)) = oracle(&sql) else {
            return;
        };
        assert_eq!(err, "", "{cfg:?}");
        assert_eq!(out, expect, "{cfg:?}");
    }
}

/// Constructor errors: the same configurations fail in sqlite3, with the
/// message `load_tokenizer` reports.
#[cfg(feature = "std")]
#[test]
fn constructor_errors_match_sqlite3() {
    let cases: &[&[&str]] = &[
        &["unicode61", "remove_diacritics", "3"],
        &["unicode61", "remove_diacritics", ""],
        &["unicode61", "categories", "Xx"],
        &["unicode61", "categories", "L"],
        &["unicode61", "foo", "bar"],
        &["unicode61", "tokenchars"],
        &["ascii", "x"],
        &["trigram", "case_sensitive", "2"],
        &["trigram", "case_sensitive", "1", "remove_diacritics", "1"],
        &["porter", "nosuch"],
        &["porter", "ascii", "x"],
        &["nosuch", "x"],
        &["Trigram", "Case_Sensitive", "1"],
        &["porter", "porter"],
        &["unicode61", "categories", "Lu  Ll\tNd"],
    ];
    for cfg in cases {
        let sql = alloc::format!(
            "CREATE VIRTUAL TABLE t USING fts5(x{});\nINSERT INTO t VALUES('abc');\n",
            tokenize_option(cfg)
        );
        let Some((_, err)) = oracle(&sql) else {
            return;
        };
        let args: Vec<String> = cfg.iter().map(|s| s.to_string()).collect();
        let mine = match create_tokenizer(&args) {
            Ok(_) => String::new(),
            Err(Error::Error(m)) if m.starts_with("no such tokenizer") => m,
            Err(_) => String::from("error in tokenizer constructor"),
        };
        if mine.is_empty() {
            assert_eq!(err, "", "{cfg:?}");
        } else {
            assert!(err.contains(&mine), "{cfg:?}: {err} vs {mine}");
        }
    }
}
