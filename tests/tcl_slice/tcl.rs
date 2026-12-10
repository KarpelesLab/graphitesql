//! A tiny, TCL-free reader for the subset of Tcl syntax SQLite's `test/*.test`
//! files use around their SQL assertions: script → commands → words, Tcl list
//! parsing / canonical formatting, backslash substitution, and Tcl 8.6's
//! `tcl_precision 15` double formatting (what `tester.tcl` sets).
//!
//! Nothing here evaluates Tcl: `$var` and `[command]` substitutions go
//! through a [`Resolver`] (the extractor's tiny interpreter in
//! `extract.rs`, with `expr` in `texpr.rs`).

/// How a word was written in the script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WordKind {
    /// `{...}` — literal (backslash-newline already collapsed).
    Brace,
    /// `"..."` — subject to `$`/`[`/`\` substitution.
    Quote,
    /// A bare word — subject to substitution.
    Bare,
}

/// One word of a command, before substitution.
#[derive(Debug, Clone)]
pub struct Word {
    pub kind: WordKind,
    pub text: String,
}

/// A parsed command: its words.
pub type Command = Vec<Word>;

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | 0x0b | 0x0c)
}

/// Skip `\<newline><whitespace>*` at `i` (a word separator), returning the new
/// index, or `i` when there is no backslash-newline there.
fn skip_bs_newline(b: &[u8], i: usize) -> usize {
    if i + 1 < b.len() && b[i] == b'\\' && b[i + 1] == b'\n' {
        let mut j = i + 2;
        while j < b.len() && (is_space(b[j]) || b[j] == b'\n') {
            j += 1;
        }
        j
    } else {
        i
    }
}

/// Index just past the `]` matching the `[` at `i`.
fn skip_bracket(b: &[u8], mut i: usize) -> Result<usize, String> {
    debug_assert_eq!(b[i], b'[');
    i += 1;
    let mut depth = 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Ok(i);
                }
            }
            b'{' => i = skip_brace(b, i)?.0,
            b'"' => i = skip_quote(b, i)?,
            _ => i += 1,
        }
    }
    Err("unterminated [".into())
}

/// Parse a braced word at `i` (`b[i] == '{'`): returns (index past `}`,
/// content with backslash-newline sequences collapsed to one space).
fn skip_brace(b: &[u8], mut i: usize) -> Result<(usize, String), String> {
    debug_assert_eq!(b[i], b'{');
    i += 1;
    let mut depth = 1;
    let mut out: Vec<u8> = Vec::new();
    while i < b.len() {
        match b[i] {
            b'\\' => {
                if i + 1 < b.len() && b[i + 1] == b'\n' {
                    out.push(b' ');
                    i = skip_bs_newline(b, i);
                } else {
                    out.push(b'\\');
                    if i + 1 < b.len() {
                        out.push(b[i + 1]);
                    }
                    i += 2;
                }
            }
            b'{' => {
                depth += 1;
                out.push(b'{');
                i += 1;
            }
            b'}' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Ok((i, String::from_utf8_lossy(&out).into_owned()));
                }
                out.push(b'}');
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Err("unterminated {".into())
}

/// Index just past the closing `"` of the quoted word at `i`.
fn skip_quote(b: &[u8], mut i: usize) -> Result<usize, String> {
    debug_assert_eq!(b[i], b'"');
    i += 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'[' => i = skip_bracket(b, i)?,
            b'"' => return Ok(i + 1),
            _ => i += 1,
        }
    }
    Err("unterminated \"".into())
}

/// Split a Tcl script into commands of unsubstituted words.
pub fn parse_script(src: &str) -> Result<Vec<Command>, String> {
    let b = src.as_bytes();
    let mut i = 0;
    let mut cmds = Vec::new();
    loop {
        // Between commands: whitespace, newlines, `;`, backslash-newline.
        loop {
            let j = skip_bs_newline(b, i);
            if j != i {
                i = j;
            } else if i < b.len() && (is_space(b[i]) || b[i] == b'\n' || b[i] == b';') {
                i += 1;
            } else {
                break;
            }
        }
        if i >= b.len() {
            break;
        }
        if b[i] == b'#' {
            while i < b.len() && b[i] != b'\n' {
                if b[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            continue;
        }
        let mut words = Vec::new();
        loop {
            // Inside a command: spaces and backslash-newline separate words.
            loop {
                let j = skip_bs_newline(b, i);
                if j != i {
                    i = j;
                } else if i < b.len() && is_space(b[i]) {
                    i += 1;
                } else {
                    break;
                }
            }
            if i >= b.len() || b[i] == b'\n' || b[i] == b';' {
                break;
            }
            match b[i] {
                b'{' => {
                    let (j, text) = skip_brace(b, i)?;
                    if j < b.len() && !is_space(b[j]) && b[j] != b'\n' && b[j] != b';' {
                        if b[j] == b'\\' && j + 1 < b.len() && b[j + 1] == b'\n' {
                        } else {
                            return Err("extra characters after close-brace".into());
                        }
                    }
                    words.push(Word {
                        kind: WordKind::Brace,
                        text,
                    });
                    i = j;
                }
                b'"' => {
                    let j = skip_quote(b, i)?;
                    if j < b.len() && !is_space(b[j]) && b[j] != b'\n' && b[j] != b';' {
                        return Err("extra characters after close-quote".into());
                    }
                    words.push(Word {
                        kind: WordKind::Quote,
                        text: src[i + 1..j - 1].to_string(),
                    });
                    i = j;
                }
                _ => {
                    let start = i;
                    while i < b.len() && !is_space(b[i]) && b[i] != b'\n' && b[i] != b';' {
                        match b[i] {
                            b'\\' => {
                                if i + 1 < b.len() && b[i + 1] == b'\n' {
                                    break;
                                }
                                i += 2;
                            }
                            b'[' => i = skip_bracket(b, i)?,
                            _ => i += 1,
                        }
                    }
                    let end = i.min(b.len());
                    words.push(Word {
                        kind: WordKind::Bare,
                        text: src[start..end].to_string(),
                    });
                }
            }
        }
        if !words.is_empty() {
            cmds.push(words);
        }
    }
    Ok(cmds)
}

/// Decode one backslash sequence starting at `b[i] == '\\'`, appending to
/// `out`; returns the index past it.
fn backslash(b: &[u8], i: usize, out: &mut String) -> usize {
    let Some(&c) = b.get(i + 1) else {
        out.push('\\');
        return i + 1;
    };
    let hex = |j: usize, max: usize| {
        let mut v: u32 = 0;
        let mut n = 0;
        while n < max && j + n < b.len() && b[j + n].is_ascii_hexdigit() {
            v = v * 16 + (b[j + n] as char).to_digit(16).unwrap();
            n += 1;
        }
        (v, n)
    };
    match c {
        b'a' => out.push('\x07'),
        b'b' => out.push('\x08'),
        b'f' => out.push('\x0c'),
        b'n' => out.push('\n'),
        b'r' => out.push('\r'),
        b't' => out.push('\t'),
        b'v' => out.push('\x0b'),
        b'\n' => {
            out.push(' ');
            return skip_bs_newline(b, i);
        }
        b'x' | b'u' | b'U' => {
            let max = match c {
                b'x' => 2,
                b'u' => 4,
                _ => 8,
            };
            let (v, n) = hex(i + 2, max);
            if n == 0 {
                out.push(c as char);
                return i + 2;
            }
            out.push(char::from_u32(v).unwrap_or('\u{fffd}'));
            return i + 2 + n;
        }
        b'0'..=b'7' => {
            let mut v: u32 = 0;
            let mut n = 0;
            while n < 3 && i + 1 + n < b.len() && (b'0'..=b'7').contains(&b[i + 1 + n]) {
                v = v * 8 + (b[i + 1 + n] - b'0') as u32;
                n += 1;
            }
            out.push(char::from_u32(v & 0xff).unwrap());
            return i + 1 + n;
        }
        _ => {
            // Any other character stands for itself (possibly multi-byte).
            let s = std::str::from_utf8(&b[i + 1..]).unwrap_or("");
            if let Some(ch) = s.chars().next() {
                out.push(ch);
                return i + 1 + ch.len_utf8();
            }
            out.push(c as char);
        }
    }
    i + 2
}

/// A Tcl value, with the internal representation `tclsqlite` looks at when
/// it binds a variable (`int`/`wideInt` → integer, `double` → real, a pure
/// string → text).
#[derive(Debug, Clone, PartialEq)]
pub enum TVal {
    Str(String),
    Int(i64),
    Dbl(f64),
}

impl TVal {
    /// The string representation.
    pub fn to_str(&self) -> String {
        match self {
            TVal::Str(s) => s.clone(),
            TVal::Int(i) => i.to_string(),
            TVal::Dbl(d) => tcl_double(*d),
        }
    }
}

/// Resolves the substitutions of a word: `$name` and `[script]`. An `Err` is
/// an unsupported construct.
pub trait Resolver {
    fn var(&mut self, name: &str) -> Result<TVal, String>;
    fn cmd(&mut self, script: &str) -> Result<TVal, String>;
}

/// Parse the variable reference at `text[i] == '$'`: (name, index past it),
/// or `None` for a lone `$`.
pub fn var_ref(text: &str, i: usize) -> Result<Option<(String, usize)>, String> {
    let b = text.as_bytes();
    if b.get(i + 1) == Some(&b'{') {
        let end = text[i + 2..].find('}').ok_or("unterminated ${")?;
        return Ok(Some((text[i + 2..i + 2 + end].to_string(), i + 3 + end)));
    }
    let mut j = i + 1;
    while j < b.len()
        && (b[j].is_ascii_alphanumeric()
            || b[j] == b'_'
            || (b[j] == b':' && b.get(j + 1) == Some(&b':')))
    {
        j += if b[j] == b':' { 2 } else { 1 };
    }
    if j == i + 1 {
        return Ok(None);
    }
    if b.get(j) == Some(&b'(') {
        return Err("array variable".into());
    }
    Ok(Some((text[i + 1..j].to_string(), j)))
}

/// Substitute a quoted or bare word: backslashes, `$var` and `[command]`.
pub fn substitute(text: &str, r: &mut dyn Resolver) -> Result<String, String> {
    let b = text.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i = backslash(b, i, &mut out),
            b'[' => {
                let j = skip_bracket(b, i)?;
                out.push_str(&r.cmd(&text[i + 1..j - 1])?.to_str());
                i = j;
            }
            b'$' => match var_ref(text, i)? {
                None => {
                    out.push('$');
                    i += 1;
                }
                Some((name, j)) => {
                    out.push_str(&r.var(&name)?.to_str());
                    i = j;
                }
            },
            _ => {
                let s = &text[i..];
                let ch = s.chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    Ok(out)
}

/// The value of a word: braces are literal, the rest substituted. A word
/// that is exactly one `$var` or one `[command]` keeps that value's type.
pub fn word_value(w: &Word, r: &mut dyn Resolver) -> Result<TVal, String> {
    if w.kind == WordKind::Brace {
        return Ok(TVal::Str(w.text.clone()));
    }
    let t = &w.text;
    let b = t.as_bytes();
    if b.first() == Some(&b'$')
        && let Some((name, j)) = var_ref(t, 0)?
        && j == t.len()
    {
        return r.var(&name);
    }
    if b.first() == Some(&b'[') && skip_bracket(b, 0)? == t.len() {
        return r.cmd(&t[1..t.len() - 1]);
    }
    substitute(t, r).map(TVal::Str)
}

/// Index past the `]` closing the bracket opened at `b[i] == '['`.
pub fn bracket_end(b: &[u8], i: usize) -> Result<usize, String> {
    skip_bracket(b, i)
}

/// Parse a Tcl list into its elements.
pub fn parse_list(s: &str) -> Result<Vec<String>, String> {
    let b = s.as_bytes();
    let ws = |c: u8| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c);
    let mut i = 0;
    let mut out = Vec::new();
    loop {
        while i < b.len() && ws(b[i]) {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        match b[i] {
            b'{' => {
                let mut depth = 1;
                let start = i + 1;
                i += 1;
                while i < b.len() {
                    match b[i] {
                        b'\\' => i += 1,
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                if i >= b.len() {
                    return Err("unmatched open brace in list".into());
                }
                out.push(s[start..i].to_string());
                i += 1;
                if i < b.len() && !ws(b[i]) {
                    return Err("list element in braces followed by garbage".into());
                }
            }
            b'"' => {
                i += 1;
                let mut e = String::new();
                loop {
                    if i >= b.len() {
                        return Err("unmatched open quote in list".into());
                    }
                    match b[i] {
                        b'"' => break,
                        b'\\' => i = backslash(b, i, &mut e),
                        _ => {
                            let ch = s[i..].chars().next().unwrap();
                            e.push(ch);
                            i += ch.len_utf8();
                        }
                    }
                }
                i += 1;
                if i < b.len() && !ws(b[i]) {
                    return Err("list element in quotes followed by garbage".into());
                }
                out.push(e);
            }
            _ => {
                let mut e = String::new();
                while i < b.len() && !ws(b[i]) {
                    if b[i] == b'\\' {
                        i = backslash(b, i, &mut e);
                    } else {
                        let ch = s[i..].chars().next().unwrap();
                        e.push(ch);
                        i += ch.len_utf8();
                    }
                }
                out.push(e);
            }
        }
    }
    Ok(out)
}

/// Quote one list element the way Tcl 8.6's `list` does.
pub fn quote_element(s: &str, first: bool) -> String {
    if s.is_empty() {
        return "{}".into();
    }
    let b = s.as_bytes();
    let mut need = false;
    let mut brace = false;
    let mut escape = false;
    if b[0] == b'{' || b[0] == b'"' || (first && b[0] == b'#') {
        need = true;
        brace = true;
    }
    let mut depth: i64 = 0;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth < 0 {
                    escape = true;
                }
            }
            b'[' | b'$' | b';' | b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c => {
                need = true;
                brace = true;
            }
            b']' | b'"' => need = true,
            b'\\' => {
                if i + 1 >= b.len() || b[i + 1] == b'\n' {
                    escape = true;
                } else {
                    need = true;
                    brace = true;
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    if depth != 0 {
        escape = true;
    }
    if !need && !escape {
        return s.to_string();
    }
    if !escape && brace {
        return format!("{{{s}}}");
    }
    let mut out = String::new();
    for (k, ch) in s.chars().enumerate() {
        match ch {
            '{' | '}' | '[' | ']' | '$' | ';' | '"' | '\\' | ' ' => {
                out.push('\\');
                out.push(ch);
            }
            '#' if k == 0 && first => out.push_str("\\#"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\x0b' => out.push_str("\\v"),
            '\x0c' => out.push_str("\\f"),
            _ => out.push(ch),
        }
    }
    out
}

/// Format a list canonically (Tcl's `list`).
pub fn format_list<S: AsRef<str>>(items: &[S]) -> String {
    let mut out = String::new();
    for (k, it) in items.iter().enumerate() {
        if k > 0 {
            out.push(' ');
        }
        out.push_str(&quote_element(it.as_ref(), k == 0));
    }
    out
}

/// Tcl 8.6's string form of a double with `tcl_precision 15`: 15 significant
/// digits, exponential when the decimal exponent is < -4 or > 16, and a
/// trailing `.0` on integral values.
pub fn tcl_double(v: f64) -> String {
    if v.is_nan() {
        return "NaN".into();
    }
    if v.is_infinite() {
        return if v > 0.0 { "Inf" } else { "-Inf" }.into();
    }
    if v == 0.0 {
        return if v.is_sign_negative() { "-0.0" } else { "0.0" }.into();
    }
    let s = format!("{:.14e}", v.abs());
    let (mant, exp) = s.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let mut digits: String = mant.chars().filter(|c| *c != '.').collect();
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }
    let sign = if v < 0.0 { "-" } else { "" };
    if !(-4..=16).contains(&exp) {
        let m = if digits.len() > 1 {
            format!("{}.{}", &digits[..1], &digits[1..])
        } else {
            digits.clone()
        };
        let es = if exp < 0 { '-' } else { '+' };
        return format!("{sign}{m}e{es}{:02}", exp.abs());
    }
    if exp >= 0 {
        let e = exp as usize;
        let (int, frac) = if digits.len() > e + 1 {
            (digits[..e + 1].to_string(), digits[e + 1..].to_string())
        } else {
            (format!("{digits:0<width$}", width = e + 1), String::new())
        };
        if frac.is_empty() {
            format!("{sign}{int}.0")
        } else {
            format!("{sign}{int}.{frac}")
        }
    } else {
        let zeros = "0".repeat((-exp - 1) as usize);
        format!("{sign}0.{zeros}{digits}")
    }
}

/// Tcl's `string match` glob: `*`, `?`, `[...]` sets, `\x` escapes.
pub fn glob_match(pat: &str, s: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = s.chars().collect();
    fn go(p: &[char], t: &[char]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        match p[0] {
            '*' => {
                let rest = &p[1..];
                (0..=t.len()).any(|k| go(rest, &t[k..]))
            }
            '?' => !t.is_empty() && go(&p[1..], &t[1..]),
            '[' => {
                if t.is_empty() {
                    return false;
                }
                let mut k = 1;
                let mut ok = false;
                while k < p.len() && p[k] != ']' {
                    if k + 2 < p.len() && p[k + 1] == '-' && p[k + 2] != ']' {
                        let (lo, hi) = if p[k] <= p[k + 2] {
                            (p[k], p[k + 2])
                        } else {
                            (p[k + 2], p[k])
                        };
                        ok |= t[0] >= lo && t[0] <= hi;
                        k += 3;
                    } else {
                        ok |= p[k] == t[0];
                        k += 1;
                    }
                }
                ok && go(p.get(k + 1..).unwrap_or(&[]), &t[1..])
            }
            '\\' if p.len() > 1 => !t.is_empty() && p[1] == t[0] && go(&p[2..], &t[1..]),
            c => !t.is_empty() && c == t[0] && go(&p[1..], &t[1..]),
        }
    }
    go(&p, &t)
}

/// The tester's `fpnum_compare` fallback: whitespace-separated tokens; numbers
/// may differ in their trailing digits beyond 15 significant ones (and in the
/// width of their exponent).
pub fn fpnum_equal(a: &str, b: &str) -> bool {
    let ta: Vec<&str> = a.split_whitespace().collect();
    let tb: Vec<&str> = b.split_whitespace().collect();
    if ta.len() != tb.len() {
        return false;
    }
    ta.iter().zip(&tb).all(|(x, y)| {
        if x == y {
            return true;
        }
        let looks_float = |s: &str| {
            s.contains(['.', 'e', 'E'])
                && s.trim_start_matches('-')
                    .starts_with(|c: char| c.is_ascii_digit())
        };
        match (x.parse::<f64>(), y.parse::<f64>()) {
            (Ok(p), Ok(q)) if looks_float(x) && looks_float(y) => {
                tcl_double(p) == tcl_double(q)
                    || format!("{p:.14e}") == format!("{q:.14e}")
                    || (p - q).abs() <= 1e-15 * p.abs().max(q.abs())
            }
            _ => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_roundtrip() {
        for s in [
            "", "a", "a b", "a\"b", "a]b", "{", "}", "a\\", "a\\\nb", "#x", "{a}", "x\ny", "a{b}c",
        ] {
            let l = format_list(&[s, s]);
            assert_eq!(parse_list(&l).unwrap(), vec![s, s], "{l}");
        }
    }

    #[test]
    fn doubles() {
        assert_eq!(tcl_double(1e20), "1e+20");
        assert_eq!(tcl_double(1.0 / 3.0), "0.333333333333333");
        assert_eq!(tcl_double(2.0), "2.0");
        assert_eq!(tcl_double(1e-5), "1e-05");
        assert_eq!(tcl_double(123456789012345678.0), "1.23456789012346e+17");
        assert_eq!(tcl_double(1e15), "1000000000000000.0");
        assert_eq!(tcl_double(0.5), "0.5");
        assert_eq!(tcl_double(-12.25), "-12.25");
    }
}
