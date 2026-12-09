//! Parser tests: the trees are rendered with a port of `fts5ExprPrint`
//! (the `fts5_expr()` test function of SQLite's test builds); expected
//! renderings come from SQLite's fts5ea / fts5eb / fts5colset /
//! fts5synonym tests, error messages from the sqlite3 3.55.0 CLI.

use super::super::config::Fts5Config;
use super::super::tokenize::{FTS5_TOKEN_COLOCATED, FTS5_TOKENIZE_QUERY, Fts5Tokenizer, TokenCb};
use super::*;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;

/// A test tokenizer: words are maximal runs of ASCII alphanumerics, `_`,
/// bytes >= 0x80 and the `extra` token characters, folded to lower case.
/// With `syn`, a query tokenization (flags exactly `FTS5_TOKENIZE_QUERY`)
/// adds the colocated synonyms of the tclnum tokenizer of SQLite's tests.
#[derive(Debug, Default)]
struct TestTok {
    extra: Vec<u8>,
    syn: bool,
}

const SYN: &[&[&str]] = &[
    &["zero", "0"],
    &["one", "1", "i"],
    &["two", "2", "ii"],
    &["three", "3", "iii"],
    &["four", "4", "iv"],
];

impl Fts5Tokenizer for TestTok {
    fn tokenize(
        &self,
        flags: i32,
        text: &[u8],
        _locale: Option<&[u8]>,
        x_token: TokenCb<'_>,
    ) -> Result<()> {
        let is_tok =
            |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80 || self.extra.contains(&c);
        let mut i = 0;
        while i < text.len() {
            if !is_tok(text[i]) {
                i += 1;
                continue;
            }
            let s = i;
            while i < text.len() && is_tok(text[i]) {
                i += 1;
            }
            let w = text[s..i].to_ascii_lowercase();
            x_token(0, &w, s as i32, i as i32)?;
            if self.syn && flags == FTS5_TOKENIZE_QUERY {
                for set in SYN {
                    if set.iter().any(|x| x.as_bytes() == w.as_slice()) {
                        for x in set.iter().filter(|x| x.as_bytes() != w.as_slice()) {
                            x_token(FTS5_TOKEN_COLOCATED, x.as_bytes(), s as i32, i as i32)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn cfg_with(cols: &[&str], tok: TestTok) -> Fts5Config {
    let cfg = Fts5Config::for_test("tbl", cols);
    *cfg.t.tok.borrow_mut() = Some(Box::new(tok));
    cfg
}

fn cfg(cols: &[&str]) -> Fts5Config {
    cfg_with(cols, TestTok::default())
}

/// `fts5ExprTermPrint`.
fn term_print(chain: &[Fts5ExprTerm]) -> String {
    let mut z = String::new();
    for (k, p) in chain.iter().enumerate() {
        z.push('"');
        for &c in p.query_term() {
            if c == b'"' {
                z.push('"');
            }
            z.push(c as char);
        }
        z.push('"');
        if k + 1 < chain.len() {
            z.push('|');
        }
    }
    if chain[0].b_prefix {
        z.push_str(" *");
    }
    z
}

/// `fts5ExprPrint`.
fn expr_print(cfg: &Fts5Config, e: &Fts5Expr, id: usize) -> String {
    let n = &e.nodes[id];
    let mut z = String::new();
    if n.e_type == FTS5_EOF {
        return String::from("\"\"");
    }
    if n.e_type == FTS5_STRING || n.e_type == FTS5_TERM {
        let near = n.near.as_ref().unwrap();
        if let Some(cs) = &near.colset {
            if cs.ai_col.len() > 1 {
                z.push('{');
            }
            for (ii, &c) in cs.ai_col.iter().enumerate() {
                z.push_str(&cfg.az_col[c as usize]);
                if ii + 1 != cs.ai_col.len() {
                    z.push(' ');
                }
            }
            z.push_str(if cs.ai_col.len() > 1 { "} : " } else { " : " });
        }
        if near.phrases.len() > 1 {
            z.push_str("NEAR(");
        }
        for (i, &ip) in near.phrases.iter().enumerate() {
            if i != 0 {
                z.push(' ');
            }
            for (it, chain) in e.phrases[ip].a_term.iter().enumerate() {
                if it != 0 {
                    z.push_str(" + ");
                }
                z.push_str(&term_print(chain));
            }
        }
        if near.phrases.len() > 1 {
            z.push_str(&format!(", {})", near.n_near));
        }
    } else {
        let op = match n.e_type {
            FTS5_AND => " AND ",
            FTS5_NOT => " NOT ",
            _ => " OR ",
        };
        for (i, &c) in n.children.iter().enumerate() {
            let s = expr_print(cfg, e, c);
            let t = e.nodes[c].e_type;
            let b = t != FTS5_STRING && t != FTS5_TERM && t != FTS5_EOF;
            if i != 0 {
                z.push_str(op);
            }
            if b {
                z.push('(');
            }
            z.push_str(&s);
            if b {
                z.push(')');
            }
        }
    }
    z
}

/// `fts5ExprFunction` (`fts5_expr()`), with the table's columns.
fn fts5_expr_cfg(cfg: &Fts5Config, z: &str) -> core::result::Result<String, String> {
    match Fts5Expr::new(cfg, false, cfg.n_col, z) {
        Ok(e) => {
            check_tree(&e);
            if e.nodes[e.root].e_type == FTS5_EOF {
                Ok(String::new())
            } else {
                Ok(expr_print(cfg, &e, e.root))
            }
        }
        Err(e) => Err(msg(e)),
    }
}

/// The message of an `Error::Error` (the C `zErr`).
fn msg(e: Error) -> String {
    match e {
        Error::Error(m) => m,
        e => e.to_string(),
    }
}

fn fts5_expr(cols: &[&str], z: &str) -> core::result::Result<String, String> {
    fts5_expr_cfg(&cfg(cols), z)
}

/// The arenas are consistent: every phrase belongs to exactly one nearset
/// of a reachable node, which it points back at; heights are as in C
/// (`assert_expr_depth_ok`).
fn check_tree(e: &Fts5Expr) {
    let mut seen = vec![0usize; e.phrases.len()];
    fn walk(e: &Fts5Expr, id: usize, seen: &mut Vec<usize>) -> i32 {
        let n = &e.nodes[id];
        if let Some(near) = &n.near {
            for &ip in &near.phrases {
                seen[ip] += 1;
                assert_eq!(e.phrases[ip].node, id);
            }
        }
        if matches!(n.e_type, FTS5_TERM | FTS5_STRING | FTS5_EOF) {
            assert_eq!(n.i_height, 0);
            0
        } else {
            let mut m = 0;
            for &c in &n.children {
                m = m.max(walk(e, c, seen));
            }
            assert_eq!(n.i_height, m + 1);
            n.i_height
        }
    }
    walk(e, e.root, &mut seen);
    assert!(seen.iter().all(|&s| s == 1), "{seen:?}");
}

#[test]
fn parse_fts5ea() {
    for (z, want) in [
        ("abc", "\"abc\""),
        ("abc def", "\"abc\" AND \"def\""),
        ("abc*", "\"abc\" *"),
        ("\"abc def ghi\" *", "\"abc\" + \"def\" + \"ghi\" *"),
        ("one AND two", "\"one\" AND \"two\""),
        ("one+two", "\"one\" + \"two\""),
        ("one AND two OR three", "(\"one\" AND \"two\") OR \"three\""),
        ("one OR two AND three", "\"one\" OR (\"two\" AND \"three\")"),
        ("NEAR(one two)", "NEAR(\"one\" \"two\", 10)"),
        (
            "NEAR(\"one three\"* two, 5)",
            "NEAR(\"one\" + \"three\" * \"two\", 5)",
        ),
        ("a OR b NOT c", "\"a\" OR (\"b\" NOT \"c\")"),
        (" one two three", "\"one\" AND \"two\" AND \"three\""),
        ("\tone\ntwo\rthree", "\"one\" AND \"two\" AND \"three\""),
        ("\"abc\"\"def\"", "\"abc\" + \"def\""),
    ] {
        assert_eq!(fts5_expr(&[], z).as_deref(), Ok(want), "{z}");
    }
    assert_eq!(
        fts5_expr(&["c1", "c2"], "c1:abc").as_deref(),
        Ok("c1 : \"abc\"")
    );
    assert_eq!(
        fts5_expr(&["c1", "c2"], "c2 : NEAR(one two) c1:\"hello world\"").as_deref(),
        Ok("c2 : NEAR(\"one\" \"two\", 10) AND c1 : \"hello\" + \"world\"")
    );
    // A tokenizer for which `"` is a token character.
    let c = cfg_with(
        &["x"],
        TestTok {
            extra: vec![b'"'],
            syn: false,
        },
    );
    assert_eq!(
        fts5_expr_cfg(&c, "a AND \"\"\"\"").as_deref(),
        Ok("\"a\" AND \"\"\"\"")
    );
}

#[test]
fn parse_fts5eb() {
    for (z, want) in [
        ("abc", "\"abc\""),
        ("abc \"\"", "\"abc\""),
        ("\"\"", ""),
        ("abc OR \"\"", "\"abc\" OR \"\""),
        ("abc NOT \"\"", "\"abc\" NOT \"\""),
        ("abc AND \"\"", "\"abc\" AND \"\""),
        ("\"\" OR abc", "\"\" OR \"abc\""),
        ("\"\" NOT abc", "\"\" NOT \"abc\""),
        ("\"\" AND abc", "\"\" AND \"abc\""),
        ("abc + \"\" + def", "\"abc\" + \"def\""),
        ("abc \"\" def", "\"abc\" AND \"def\""),
        ("r+e OR w", "\"r\" + \"e\" OR \"w\""),
        ("a AND b NOT c", "\"a\" AND (\"b\" NOT \"c\")"),
        ("a OR b NOT c", "\"a\" OR (\"b\" NOT \"c\")"),
        ("a NOT b AND c", "(\"a\" NOT \"b\") AND \"c\""),
        ("a NOT b OR c", "(\"a\" NOT \"b\") OR \"c\""),
        ("a AND b OR c", "(\"a\" AND \"b\") OR \"c\""),
        ("a OR b AND c", "\"a\" OR (\"b\" AND \"c\")"),
    ] {
        assert_eq!(fts5_expr(&[], z).as_deref(), Ok(want), "{z}");
    }
    assert_eq!(
        fts5_expr(&[], ""),
        Err("fts5: syntax error near \"\"".into())
    );
}

#[test]
fn parse_more_trees() {
    let cols = ["a", "b", "c", "d"];
    for (z, want) in [
        ("abcd AND cdef", "\"abcd\" AND \"cdef\""),
        (
            "{a b} : (abcd AND cdef)",
            "{a b} : \"abcd\" AND {a b} : \"cdef\"",
        ),
        (
            "-{c d} : (abcd AND cdef)",
            "{a b} : \"abcd\" AND {a b} : \"cdef\"",
        ),
        ("-a : x", "{b c d} : \"x\""),
        ("{d a A} : x", "{a d} : \"x\""),
        ("a : (b : x)", ""),
        ("{a b} : ({b c} : x)", "b : \"x\""),
        ("a : (b : x OR a : y)", "\"\" OR a : \"y\""),
        ("^a", "\"a\""),
        (
            "a AND b NEAR(a b)",
            "\"a\" AND \"b\" AND NEAR(\"a\" \"b\", 10)",
        ),
        ("NEAR(a b c, 0)", "NEAR(\"a\" \"b\" \"c\", 0)"),
        ("NEAR(a)", "\"a\""),
        ("NEAR(a b, 99999999999999)", "NEAR(\"a\" \"b\", 999999999)"),
        ("NEAR(\"\" a)", "\"a\""),
        ("NEAR(a \"\")", "\"a\""),
        ("a* + \"\"", "\"a\""),
        ("\"\" + a*", "\"a\" *"),
        (
            "(a OR b) AND (c OR d)",
            "(\"a\" OR \"b\") AND (\"c\" OR \"d\")",
        ),
        ("a OR b OR c", "\"a\" OR \"b\" OR \"c\""),
        ("a NOT b NOT c", "(\"a\" NOT \"b\") NOT \"c\""),
        ("\"\" \"\" a", "\"a\""),
        ("a \"\" \"\"", "\"a\""),
        ("a_b", "\"a_b\""),
        ("x OR \"\" y", "\"x\" OR \"y\""),
        ("x \"\" OR y", "\"x\" OR \"y\""),
        ("A AND B", "\"a\" AND \"b\""),
        ("and AND or", "\"and\" AND \"or\""),
    ] {
        assert_eq!(fts5_expr(&cols, z).as_deref(), Ok(want), "{z}");
    }
}

#[test]
fn parse_caret() {
    let c = cfg(&["x"]);
    let e = Fts5Expr::new(&c, false, 1, "^abc def").unwrap();
    assert_eq!(e.phrase_count(), 2);
    assert!(e.phrases[0].a_term[0][0].b_first);
    assert!(!e.phrases[1].a_term[0][0].b_first);
    // A caret phrase is a STRING node (not TERM).
    assert_eq!(e.nodes[e.phrases[0].node].e_type, FTS5_STRING);
    assert_eq!(e.nodes[e.phrases[1].node].e_type, FTS5_TERM);
    assert_eq!(expr_print(&c, &e, e.root), "\"abc\" AND \"def\"");
}

#[test]
fn parse_synonyms() {
    let c = cfg_with(
        &["x"],
        TestTok {
            extra: Vec::new(),
            syn: true,
        },
    );
    for (z, want) in [
        ("abc", "\"abc\""),
        ("one", "\"one\"|\"i\"|\"1\""),
        ("3", "\"3\"|\"iii\"|\"three\""),
        ("3*", "\"3\" *"),
        ("one + two", "\"one\"|\"i\"|\"1\" + \"two\"|\"ii\"|\"2\""),
    ] {
        assert_eq!(fts5_expr_cfg(&c, z).as_deref(), Ok(want), "{z}");
    }
    // A single-term phrase with synonyms is a STRING node.
    let e = Fts5Expr::new(&c, false, 1, "one").unwrap();
    assert_eq!(e.nodes[e.root].e_type, FTS5_STRING);
    // Cloning reverses the synonym chain, as in C.
    let cl = e.clone_phrase(0).unwrap();
    assert_eq!(expr_print(&c, &cl, cl.root), "\"one\"|\"1\"|\"i\"");
    assert_eq!(cl.nodes[cl.root].e_type, FTS5_STRING);
}

#[test]
fn parse_errors() {
    let cols = ["a", "b"];
    for (z, want) in [
        ("AND", "fts5: syntax error near \"AND\""),
        ("abc def AND", "fts5: syntax error near \"\""),
        ("abc OR AND", "fts5: syntax error near \"AND\""),
        ("(a OR b) abc", "fts5: syntax error near \"abc\""),
        ("NEaR (a b)", "fts5: syntax error near \"NEaR\""),
        ("NEa (a b)", "fts5: syntax error near \"NEa\""),
        ("(a OR b) NOT c)", "fts5: syntax error near \")\""),
        ("nosuch: a nosuch2: b", "no such column: nosuch"),
        ("a: a nosuch2: b", "no such column: nosuch2"),
        ("NOT", "fts5: syntax error near \"NOT\""),
        ("a AND \"abc", "unterminated string"),
        ("NEAR(a b, xyz)", "expected integer, got \"xyz\""),
        ("NEAR(a b, // )", "fts5: syntax error near \"/\""),
        ("NEAR(a b, \"xyz\" )", "expected integer, got \"\"xyz\"\""),
        ("abc | def", "fts5: syntax error near \"|\""),
        ("", "fts5: syntax error near \"\""),
        ("a AND", "fts5: syntax error near \"\""),
        ("a OR", "fts5: syntax error near \"\""),
        ("OR a", "fts5: syntax error near \"OR\""),
        ("(a", "fts5: syntax error near \"\""),
        ("a)", "fts5: syntax error near \")\""),
        ("()", "fts5: syntax error near \")\""),
        ("{a nosuch}: x", "no such column: nosuch"),
        ("-nosuch: x", "no such column: nosuch"),
        ("a:b:c", "fts5: syntax error near \":\""),
        ("NEAR()", "fts5: syntax error near \")\""),
        ("NEAR(a b,)", "fts5: syntax error near \")\""),
        ("NEAR(a b, 3, 4)", "fts5: syntax error near \",\""),
        ("a + + b", "fts5: syntax error near \"+\""),
        ("+a", "fts5: syntax error near \"+\""),
        ("a+", "fts5: syntax error near \"\""),
        ("a**", "fts5: syntax error near \"*\""),
        ("a * * b", "fts5: syntax error near \"*\""),
        ("\"unterminated", "unterminated string"),
        ("x: y: z", "no such column: x"),
        ("a NOT", "fts5: syntax error near \"\""),
        ("NOT a", "fts5: syntax error near \"NOT\""),
        ("a NOT NOT b", "fts5: syntax error near \"NOT\""),
        ("-", "fts5: syntax error near \"\""),
        ("{", "fts5: syntax error near \"\""),
        ("}", "fts5: syntax error near \"}\""),
        ("{}: a", "fts5: syntax error near \"}\""),
        ("{a}:", "fts5: syntax error near \"\""),
        ("a:(", "fts5: syntax error near \"\""),
        ("a:(b", "fts5: syntax error near \"\""),
        ("a:(b) c", "fts5: syntax error near \"c\""),
        ("a, b", "fts5: syntax error near \",\""),
        ("a; b", "fts5: syntax error near \";\""),
        ("a.b", "fts5: syntax error near \".\""),
        ("a-b", "fts5: syntax error near \"\""),
        ("a'b", "fts5: syntax error near \"'\""),
        ("a@b", "fts5: syntax error near \"@\""),
        ("a/b", "fts5: syntax error near \"/\""),
        ("(a b) c", "fts5: syntax error near \"c\""),
        ("a (b c)", "fts5: syntax error near \"a\""),
    ] {
        assert_eq!(fts5_expr(&cols, z), Err(String::from(want)), "{z}");
    }
    // Accepted by sqlite3.
    for z in [
        "\"\"",
        "abc \"\"",
        "{a b}: x",
        "-{a}: x",
        "-a: x",
        "a : (b : x)",
        "{a b} : ({b} : x)",
        "a b c d e f",
        "^a",
        "^\"a b\"",
        "a^b",
        "\"a b\" * c",
        "NEAR(a b, 5) NEAR(c d)",
        "NEAR(a)",
        "NEAR(a b, 99999999999999)",
        "a + b + c",
        "a:(b)",
        "a_b",
    ] {
        assert!(fts5_expr(&cols, z).is_ok(), "{z}");
    }
}

#[test]
fn parse_limits() {
    let cols = ["a", "b"];
    let nest = |n: usize, open: &str| format!("{}a{}", open.repeat(n), ")".repeat(n));
    assert_eq!(fts5_expr(&cols, &nest(97, "(")).as_deref(), Ok("\"a\""));
    assert_eq!(
        fts5_expr(&cols, &nest(98, "(")),
        Err("fts5: parser stack overflow".into())
    );
    assert!(fts5_expr(&cols, &nest(32, "a:(")).is_ok());
    assert_eq!(
        fts5_expr(&cols, &nest(33, "a:(")),
        Err("fts5: parser stack overflow".into())
    );
    let chain = |n: usize, op: &str| vec!["x"; n].join(op);
    assert!(fts5_expr(&cols, &chain(257, " NOT ")).is_ok());
    assert_eq!(
        fts5_expr(&cols, &chain(258, " NOT ")),
        Err("fts5 expression tree is too large (maximum depth 256)".into())
    );
    assert!(fts5_expr(&cols, &chain(1000, " OR ")).is_ok());
    assert!(fts5_expr(&cols, &chain(1000, " ")).is_ok());
    // No panics on odd input.
    for z in [
        "\0abc",
        "a\0)",
        "\u{e9}t\u{e9}",
        "\"\u{e9}\"",
        "\u{1F600}:x",
        "((((",
        "))))",
        "\"\"\"",
    ] {
        let _ = fts5_expr(&cols, z);
    }
}

#[test]
fn parse_detail_modes() {
    for (detail, z, want) in [
        (
            "column",
            "\"a b\"",
            Err("fts5: phrase queries are not supported (detail!=full)"),
        ),
        (
            "column",
            "NEAR(a b)",
            Err("fts5: NEAR queries are not supported (detail!=full)"),
        ),
        ("column", "NEAR(a)", Ok("\"a\"")),
        (
            "column",
            "^a",
            Err("fts5: phrase queries are not supported (detail!=full)"),
        ),
        ("column", "a:x", Ok("a : \"x\"")),
        (
            "column",
            "a + b",
            Err("fts5: phrase queries are not supported (detail!=full)"),
        ),
        ("column", "x OR y", Ok("\"x\" OR \"y\"")),
        ("column", "\"\" a", Ok("\"a\"")),
        ("column", "NEAR(a \"\")", Ok("\"a\"")),
        (
            "none",
            "\"a b\"",
            Err("fts5: phrase queries are not supported (detail!=full)"),
        ),
        (
            "none",
            "NEAR(a b)",
            Err("fts5: NEAR queries are not supported (detail!=full)"),
        ),
        (
            "none",
            "^a",
            Err("fts5: phrase queries are not supported (detail!=full)"),
        ),
        (
            "none",
            "a:x",
            Err("fts5: column queries are not supported (detail=none)"),
        ),
        ("none", "x OR y", Ok("\"x\" OR \"y\"")),
    ] {
        let c = cfg(&["a", "b", &format!("detail={detail}")]);
        assert_eq!(
            fts5_expr_cfg(&c, z),
            want.map(String::from).map_err(String::from),
            "{detail} {z}"
        );
    }
    // A column MATCH on detail=none.
    let c = cfg(&["a", "b", "detail=none"]);
    assert_eq!(
        msg(Fts5Expr::new(&c, false, 0, "x").unwrap_err()),
        "fts5: column queries are not supported (detail=none)"
    );
}

#[test]
fn implicit_column_filter() {
    let c = cfg(&["a", "b"]);
    let e = Fts5Expr::new(&c, false, 1, "x OR a:y").unwrap();
    assert_eq!(expr_print(&c, &e, e.root), "b : \"x\" OR \"\"");
    let e = Fts5Expr::new(&c, false, 0, "x OR a:y").unwrap();
    assert_eq!(expr_print(&c, &e, e.root), "a : \"x\" OR a : \"y\"");
}

#[test]
fn phrase_api() {
    let c = cfg(&["a", "b"]);
    let e = Fts5Expr::new(&c, false, 2, "NEAR(x \"y z\") OR w*").unwrap();
    assert_eq!(e.phrase_count(), 3);
    assert_eq!(e.phrase_size(0), 1);
    assert_eq!(e.phrase_size(1), 2);
    assert_eq!(e.phrase_size(2), 1);
    assert_eq!(e.phrase_size(3), 0);
    assert_eq!(e.phrase_size(-1), 0);
    assert_eq!(e.query_token(1, 1).unwrap(), b"z");
    assert!(e.query_token(1, 2).is_err());
    assert!(e.query_token(3, 0).is_err());
    let cl = e.clone_phrase(2).unwrap();
    assert_eq!(expr_print(&c, &cl, cl.root), "\"w\" *");
    assert_eq!(cl.nodes[cl.root].e_type, FTS5_TERM);
    assert!(e.clone_phrase(3).is_err());
    // Unpositioned: no position lists.
    assert!(e.poslist(0).is_empty());
    assert!(e.poslist(9).is_empty());
}

#[test]
fn expr_and_combines() {
    let c = cfg(&["a", "b"]);
    let e1 = Fts5Expr::new(&c, false, 2, "p AND q").unwrap();
    let e2 = Fts5Expr::new(&c, false, 2, "r OR s").unwrap();
    let e = Fts5Expr::and(Some(e1), Some(e2)).unwrap().unwrap();
    check_tree(&e);
    assert_eq!(
        expr_print(&c, &e, e.root),
        "\"p\" AND \"q\" AND (\"r\" OR \"s\")"
    );
    // The phrases of the second expression come first.
    let toks: Vec<Vec<u8>> = (0..4).map(|i| e.query_token(i, 0).unwrap()).collect();
    assert_eq!(
        toks,
        vec![b"r".to_vec(), b"s".to_vec(), b"p".to_vec(), b"q".to_vec()]
    );
    assert!(Fts5Expr::and(None, None).unwrap().is_none());
    let e3 = Fts5Expr::new(&c, false, 2, "t").unwrap();
    let e = Fts5Expr::and(None, Some(e3)).unwrap().unwrap();
    assert_eq!(expr_print(&c, &e, e.root), "\"t\"");
    // Too deep.
    let deep = vec!["x"; 257].join(" NOT ");
    let d1 = Fts5Expr::new(&c, false, 2, &deep).unwrap();
    let d2 = Fts5Expr::new(&c, false, 2, "y").unwrap();
    assert!(Fts5Expr::and(Some(d1), Some(d2)).is_err());
}

#[test]
fn pattern_expressions() {
    let c = cfg(&["a", "b"]);
    let p = |glob: bool, z: &str| {
        Fts5Expr::pattern(&c, glob, 2, z.as_bytes())
            .unwrap()
            .map(|e| expr_print(&c, &e, e.root))
    };
    assert_eq!(p(false, "%ab%"), None);
    assert_eq!(p(false, "%abc%").as_deref(), Some("\"abc\""));
    assert_eq!(
        p(false, "abc_def%ghij").as_deref(),
        Some("\"abc\" AND \"def\" AND \"ghij\"")
    );
    assert_eq!(
        p(true, "*abc?de[xyz]fgh*").as_deref(),
        Some("\"abc\" AND \"fgh\"")
    );
    assert_eq!(
        p(true, "abc[^]x]yzw").as_deref(),
        Some("\"abc\" AND \"yzw\"")
    );
    assert_eq!(p(true, "abc[").as_deref(), Some("\"abc\""));
    // detail!=full: a phrase becomes an AND of its terms.
    let c2 = cfg(&["a", "b", "detail=column"]);
    let e = Fts5Expr::pattern(&c2, false, 0, b"%abc def%")
        .unwrap()
        .unwrap();
    check_tree(&e);
    assert_eq!(expr_print(&c2, &e, e.root), "a : \"abc\" AND a : \"def\"");
    let c3 = cfg(&["a", "b", "detail=none"]);
    let e = Fts5Expr::pattern(&c3, false, 0, b"%abc def%")
        .unwrap()
        .unwrap();
    check_tree(&e);
    assert_eq!(expr_print(&c3, &e, e.root), "\"abc\" AND \"def\"");
    assert_eq!(e.phrase_count(), 2);
}

#[test]
fn near_trimming() {
    // NEAR("a" "b", 1) with a at 0, 5 and b at 2, 9: only (0, 2) is
    // within distance 1 + nTerm(1).
    let mut phrases = vec![Fts5ExprPhrase::default(), Fts5ExprPhrase::default()];
    let mut w = Fts5PoslistWriter::default();
    w.append(&mut phrases[0].poslist, 0);
    w.append(&mut phrases[0].poslist, 5);
    let mut w = Fts5PoslistWriter::default();
    w.append(&mut phrases[1].poslist, 2);
    w.append(&mut phrases[1].poslist, 9);
    for ph in phrases.iter_mut() {
        ph.a_term.push(vec![Fts5ExprTerm::default()]);
    }
    let near = Fts5ExprNearset {
        n_near: 1,
        colset: None,
        phrases: vec![0, 1],
    };
    assert!(near_is_match(&mut phrases, &near));
    let read = |a: &[u8]| {
        let mut r = Fts5PoslistReader::init(a);
        let mut v = Vec::new();
        while !r.b_eof {
            v.push(r.i_pos);
            r.next();
        }
        v
    };
    assert_eq!(read(&phrases[0].poslist), vec![0]);
    assert_eq!(read(&phrases[1].poslist), vec![2]);
    let near0 = Fts5ExprNearset { n_near: 0, ..near };
    assert!(!near_is_match(&mut phrases, &near0));
}

#[test]
fn populate_detail_column() {
    // The detail!=full auxiliary path: rebuild the position lists from the
    // document text, then check them against the expression.
    let c = cfg(&["a", "b", "detail=column"]);
    let mut e = Fts5Expr::new(&c, false, 2, "x OR (y NOT a:z) OR w*").unwrap();
    assert_eq!(e.phrase_count(), 4);
    let mut pop = e.clear_poslists(false);
    e.populate_poslists(&c, &mut pop, 0, b"x y z").unwrap();
    e.populate_poslists(&c, &mut pop, 1, b"wonder z").unwrap();
    e.check_poslists(7);
    assert_eq!(e.rowid(), 7);
    let read = |a: &[u8]| {
        let mut r = Fts5PoslistReader::init(a);
        let mut v = Vec::new();
        while !r.b_eof {
            v.push(r.i_pos);
            r.next();
        }
        v
    };
    assert_eq!(read(e.poslist(0)), vec![0]);
    // y NOT a:z — z is in column a, so the NOT clears y's list.
    assert!(e.poslist(1).is_empty());
    assert!(e.poslist(2).is_empty());
    assert_eq!(read(e.poslist(3)), vec![1 << 32]);
}
