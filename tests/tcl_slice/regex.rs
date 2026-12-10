//! A small backtracking regular-expression matcher for the `/PATTERN/`
//! expectations of `tester.tcl`'s `do_test` (Tcl's `regexp`, unanchored).
//! It covers the subset the test scripts use: literals, `.`, bracket
//! classes, `\d \w \s` (and negations), `\y` word boundaries, anchors,
//! groups with alternation, and greedy `* + ? {m,n}`. Anything else fails to
//! compile, and the caller skips the case.

#[derive(Debug, Clone)]
enum Atom {
    Char(char),
    Any,
    Class(Vec<(char, char)>, bool),
    Start,
    End,
    WordBoundary,
    Group(Vec<Vec<Piece>>),
}

#[derive(Debug, Clone)]
struct Piece {
    atom: Atom,
    min: usize,
    max: usize,
}

/// A compiled pattern.
#[derive(Debug, Clone)]
pub struct Regex {
    alts: Vec<Vec<Piece>>,
}

struct P<'a> {
    c: &'a [char],
    i: usize,
}

fn class_escape(c: char) -> Option<(Vec<(char, char)>, bool)> {
    let digit = vec![('0', '9')];
    let word = vec![('0', '9'), ('a', 'z'), ('A', 'Z'), ('_', '_')];
    let space = vec![(' ', ' '), ('\t', '\r')];
    Some(match c {
        'd' => (digit, false),
        'D' => (digit, true),
        'w' => (word, false),
        'W' => (word, true),
        's' => (space, false),
        'S' => (space, true),
        _ => return None,
    })
}

fn literal_escape(c: char) -> Result<char, String> {
    Ok(match c {
        'n' => '\n',
        't' => '\t',
        'r' => '\r',
        c if !c.is_ascii_alphanumeric() => c,
        c => return Err(format!("regex: unsupported escape \\{c}")),
    })
}

impl P<'_> {
    fn alts(&mut self) -> Result<Vec<Vec<Piece>>, String> {
        let mut alts = vec![self.seq()?];
        while self.c.get(self.i) == Some(&'|') {
            self.i += 1;
            alts.push(self.seq()?);
        }
        Ok(alts)
    }

    fn seq(&mut self) -> Result<Vec<Piece>, String> {
        let mut out = Vec::new();
        while let Some(&c) = self.c.get(self.i) {
            if c == '|' || c == ')' {
                break;
            }
            let atom = self.atom()?;
            let (mut min, mut max) = (1, 1);
            match self.c.get(self.i) {
                Some('*') => {
                    (min, max) = (0, usize::MAX);
                    self.i += 1;
                }
                Some('+') => {
                    (min, max) = (1, usize::MAX);
                    self.i += 1;
                }
                Some('?') => {
                    (min, max) = (0, 1);
                    self.i += 1;
                }
                Some('{') => {
                    let s: String = self.c[self.i + 1..].iter().collect();
                    let end = s.find('}').ok_or("regex: unterminated {")?;
                    let spec = &s[..end];
                    let (a, b) = match spec.split_once(',') {
                        Some((a, b)) => (
                            a.parse().map_err(|_| "regex: bad bound")?,
                            if b.is_empty() {
                                usize::MAX
                            } else {
                                b.parse().map_err(|_| "regex: bad bound")?
                            },
                        ),
                        None => {
                            let n = spec.parse().map_err(|_| "regex: bad bound")?;
                            (n, n)
                        }
                    };
                    (min, max) = (a, b);
                    self.i += end + 2;
                }
                _ => {}
            }
            if matches!(self.c.get(self.i), Some('?' | '*' | '+')) {
                return Err("regex: non-greedy/possessive quantifier".into());
            }
            out.push(Piece { atom, min, max });
        }
        Ok(out)
    }

    fn atom(&mut self) -> Result<Atom, String> {
        let c = self.c[self.i];
        self.i += 1;
        Ok(match c {
            '.' => Atom::Any,
            '^' => Atom::Start,
            '$' => Atom::End,
            '(' => {
                if self.c.get(self.i) == Some(&'?') {
                    if self.c.get(self.i + 1) == Some(&':') {
                        self.i += 2;
                    } else {
                        return Err("regex: (? construct".into());
                    }
                }
                let a = self.alts()?;
                if self.c.get(self.i) != Some(&')') {
                    return Err("regex: missing )".into());
                }
                self.i += 1;
                Atom::Group(a)
            }
            '[' => {
                let mut neg = false;
                if self.c.get(self.i) == Some(&'^') {
                    neg = true;
                    self.i += 1;
                }
                let mut ranges = Vec::new();
                let mut first = true;
                loop {
                    let Some(&c) = self.c.get(self.i) else {
                        return Err("regex: unterminated [".into());
                    };
                    if c == ']' && !first {
                        self.i += 1;
                        break;
                    }
                    first = false;
                    self.i += 1;
                    let lo = if c == '\\' {
                        let e = *self.c.get(self.i).ok_or("regex: trailing \\")?;
                        self.i += 1;
                        if let Some((r, false)) = class_escape(e) {
                            ranges.extend(r);
                            continue;
                        }
                        literal_escape(e)?
                    } else if c == '[' && self.c.get(self.i) == Some(&':') {
                        return Err("regex: [: class".into());
                    } else {
                        c
                    };
                    if self.c.get(self.i) == Some(&'-')
                        && self.c.get(self.i + 1).is_some_and(|x| *x != ']')
                    {
                        let hi = self.c[self.i + 1];
                        self.i += 2;
                        ranges.push((lo, hi));
                    } else {
                        ranges.push((lo, lo));
                    }
                }
                Atom::Class(ranges, neg)
            }
            '\\' => {
                let e = *self.c.get(self.i).ok_or("regex: trailing \\")?;
                self.i += 1;
                if let Some((r, neg)) = class_escape(e) {
                    Atom::Class(r, neg)
                } else if e == 'y' {
                    Atom::WordBoundary
                } else {
                    Atom::Char(literal_escape(e)?)
                }
            }
            '*' | '+' | '?' | '{' => return Err("regex: quantifier without operand".into()),
            c => Atom::Char(c),
        })
    }
}

impl Regex {
    pub fn new(pat: &str) -> Result<Regex, String> {
        let c: Vec<char> = pat.chars().collect();
        let mut p = P { c: &c, i: 0 };
        let alts = p.alts()?;
        if p.i != c.len() {
            return Err("regex: unbalanced )".into());
        }
        Ok(Regex { alts })
    }

    /// Whether the pattern matches anywhere in `text`.
    pub fn is_match(&self, text: &str) -> bool {
        let t: Vec<char> = text.chars().collect();
        let mut steps = 0usize;
        (0..=t.len()).any(|s| m_alts(&self.alts, &t, s, &mut steps, &mut |_, _| true))
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Match one atom at `i`; calls `k` with the end position(s).
fn m_atom(
    a: &Atom,
    t: &[char],
    i: usize,
    steps: &mut usize,
    k: &mut dyn FnMut(usize, &mut usize) -> bool,
) -> bool {
    *steps += 1;
    if *steps > 2_000_000 {
        return false;
    }
    match a {
        Atom::Char(c) => t.get(i) == Some(c) && k(i + 1, steps),
        Atom::Any => i < t.len() && k(i + 1, steps),
        Atom::Class(r, neg) => {
            t.get(i)
                .is_some_and(|c| r.iter().any(|(lo, hi)| c >= lo && c <= hi) != *neg)
                && k(i + 1, steps)
        }
        Atom::Start => i == 0 && k(i, steps),
        Atom::End => i == t.len() && k(i, steps),
        Atom::WordBoundary => {
            let before = i > 0 && is_word(t[i - 1]);
            let after = i < t.len() && is_word(t[i]);
            before != after && k(i, steps)
        }
        Atom::Group(alts) => m_alts(alts, t, i, steps, k),
    }
}

fn m_alts(
    alts: &[Vec<Piece>],
    t: &[char],
    i: usize,
    steps: &mut usize,
    k: &mut dyn FnMut(usize, &mut usize) -> bool,
) -> bool {
    alts.iter().any(|seq| m_seq(seq, t, i, steps, k))
}

fn m_seq(
    seq: &[Piece],
    t: &[char],
    i: usize,
    steps: &mut usize,
    k: &mut dyn FnMut(usize, &mut usize) -> bool,
) -> bool {
    match seq.split_first() {
        None => k(i, steps),
        Some((p, rest)) => m_rep(p, 0, rest, t, i, steps, k),
    }
}

/// Greedy repetition of `p` (already matched `n` times), then `rest`.
fn m_rep(
    p: &Piece,
    n: usize,
    rest: &[Piece],
    t: &[char],
    i: usize,
    steps: &mut usize,
    k: &mut dyn FnMut(usize, &mut usize) -> bool,
) -> bool {
    if n < p.max {
        let more = m_atom(&p.atom, t, i, steps, &mut |j, st| {
            // An empty iteration cannot make progress.
            (j != i || p.max != usize::MAX) && m_rep(p, n + 1, rest, t, j, st, k)
        });
        if more {
            return true;
        }
    }
    n >= p.min && m_seq(rest, t, i, steps, k)
}

#[cfg(test)]
mod tests {
    use super::Regex;

    #[test]
    fn basics() {
        let m = |p: &str, t: &str| Regex::new(p).unwrap().is_match(t);
        assert!(m("a.c", "xxabcxx"));
        assert!(m("^abc$", "abc"));
        assert!(!m("^abc$", "abcd"));
        assert!(m("SCAN t1( USING|$)", "1 0 0 {SCAN t1 USING INDEX}"));
        assert!(m("[-0-9.]+ rows", "about 12.5 rows"));
        assert!(m("(ab)+c", "ababc"));
        assert!(m("x{2,3}", "axxb"));
        assert!(!m("x{3}", "axxb"));
        assert!(m("\\d+\\s\\w", "12 a"));
        assert!(m("\\yfoo\\y", "a foo b"));
        assert!(!m("\\yfoo\\y", "afoob"));
    }
}
