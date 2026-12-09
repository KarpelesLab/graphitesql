//! The harness's data model: a test file becomes an ordered list of
//! [`Case`]s (setup steps are cases without an expectation), each a sequence
//! of [`Action`]s whose last result is compared with the expectation the way
//! `tester.tcl`'s `do_test` compares — plus the corpus file format the
//! extracted, oracle-verified cases are committed in.

use super::tcl;

/// One thing a case does to the database connection.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// `execsql {SQL}` / `db eval {SQL}`: run every statement, collecting all
    /// result values; an error aborts the case (a Tcl error).
    Exec(String),
    /// The tester's `execsql2`: column-name/value pairs.
    Exec2(String),
    /// `catchsql {SQL}`: like `Exec`, but the result is `{0 {values}}` or
    /// `{1 {errmsg}}`.
    Catch(String),
    /// `catch {execsql2 {SQL}}`: `Catch` over `execsql2`'s pairs.
    Catch2(String),
    /// `db nullvalue TEXT`.
    NullValue(String),
    /// `lsort` the result so far.
    Sort,
    /// `db close; sqlite3 db test.db`.
    Reopen,
    /// `reset_db`: close, delete `test.db`, open a fresh one.
    Reset,
    /// `sqlite3 db :memory:`.
    Memory,
    /// `forcedelete test.db` (the open connection is left alone).
    Delete,
}

/// How a case's result is checked.
#[derive(Debug, Clone, PartialEq)]
pub enum Expect {
    /// Compared as a Tcl list, element by element.
    List(String),
    /// `*GLOB*` against the canonical string form of the result.
    Glob(String),
    /// A large expectation, kept as `<fnv1a-64 hex> <element count>` of the
    /// exact result elements (see [`Outcome::digest`]).
    Hash(String),
}

/// What the harness does with a case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The oracle agrees with the expectation and graphitesql must too.
    Check,
    /// The oracle agrees with the expectation but graphitesql does not (a
    /// known divergence): run, reported if it starts passing.
    Fail,
    /// Run for its side effects only (setup, an expectation the harness
    /// cannot evaluate, or one the oracle itself disagrees with).
    Run,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Check => "check",
            Status::Fail => "fail",
            Status::Run => "run",
        }
    }
    fn parse(s: &str) -> Option<Status> {
        Some(match s {
            "check" => Status::Check,
            "fail" => Status::Fail,
            "run" => Status::Run,
            _ => return None,
        })
    }
}

/// One `do_*` assertion (or setup step) from a test file.
#[derive(Debug, Clone)]
pub struct Case {
    pub name: String,
    pub actions: Vec<Action>,
    pub expect: Option<Expect>,
    pub status: Status,
}

/// A case's result, shaped like the Tcl value `do_test` would compare.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The values `execsql` returned.
    Values(Vec<String>),
    /// `catchsql` succeeded with these values.
    Caught0(Vec<String>),
    /// `catchsql` failed with this message.
    Caught1(String),
    /// A Tcl error (an `execsql` failed): never matches.
    Error(String),
}

impl Outcome {
    /// The Tcl string form of the result.
    pub fn tcl_string(&self) -> String {
        match self {
            Outcome::Values(v) => tcl::format_list(v),
            Outcome::Caught0(v) => tcl::format_list(&["0".to_string(), tcl::format_list(v)]),
            Outcome::Caught1(m) => tcl::format_list(&["1", m.as_str()]),
            Outcome::Error(m) => format!("<error: {m}>"),
        }
    }

    /// Serialize (one line) for the worker protocol.
    pub fn encode(&self) -> String {
        let mut v: Vec<String> = Vec::new();
        match self {
            Outcome::Values(x) => {
                v.push("V".into());
                v.extend(x.iter().cloned());
            }
            Outcome::Caught0(x) => {
                v.push("C0".into());
                v.extend(x.iter().cloned());
            }
            Outcome::Caught1(m) => {
                v.push("C1".into());
                v.push(m.clone());
            }
            Outcome::Error(m) => {
                v.push("E".into());
                v.push(m.clone());
            }
        }
        escape_line(&tcl::format_list(&v))
    }

    pub fn decode(s: &str) -> Option<Outcome> {
        let mut v = tcl::parse_list(&unescape_line(s)).ok()?;
        if v.is_empty() {
            return None;
        }
        let tag = v.remove(0);
        Some(match tag.as_str() {
            "V" => Outcome::Values(v),
            "C0" => Outcome::Caught0(v),
            "C1" => Outcome::Caught1(v.into_iter().next()?),
            "E" => Outcome::Error(v.into_iter().next()?),
            _ => return None,
        })
    }

    /// The result's elements, flattened (`{0 {a b}}` → `0 a b`).
    fn flat(&self) -> Vec<&str> {
        match self {
            Outcome::Values(v) => v.iter().map(String::as_str).collect(),
            Outcome::Caught0(v) => core::iter::once("0")
                .chain(v.iter().map(String::as_str))
                .collect(),
            Outcome::Caught1(m) => vec!["1", m.as_str()],
            Outcome::Error(m) => vec!["<error>", m.as_str()],
        }
    }

    /// The `Expect::Hash` digest of this result.
    pub fn digest(&self) -> String {
        let f = self.flat();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for e in &f {
            for &b in e.as_bytes().iter().chain(&[0xffu8]) {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x100_0000_01b3);
            }
        }
        format!("{h:016x} {}", f.len())
    }

    /// Whether this result equals the list expectation `raw` exactly
    /// (without the floating-point leniency of [`matches`](Self::matches)).
    pub fn equals_exactly(&self, raw: &str) -> bool {
        let Ok(exp) = tcl::parse_list(raw) else {
            return false;
        };
        match self {
            Outcome::Values(v) => &exp == v,
            Outcome::Caught0(v) => {
                exp.len() == 2 && exp[0] == "0" && tcl::parse_list(&exp[1]).is_ok_and(|i| &i == v)
            }
            Outcome::Caught1(m) => exp.len() == 2 && exp[0] == "1" && &exp[1] == m,
            Outcome::Error(_) => false,
        }
    }

    /// Whether this result satisfies `expect` (as `do_test` would judge).
    pub fn matches(&self, expect: &Expect) -> bool {
        if let Outcome::Error(_) = self {
            return false;
        }
        match expect {
            Expect::Hash(h) => &self.digest() == h,
            Expect::Glob(g) => tcl::glob_match(g, &self.tcl_string()),
            Expect::List(raw) => {
                let Ok(exp) = tcl::parse_list(raw) else {
                    return false;
                };
                let lists_eq = |e: &[String], got: &[String]| {
                    e == got || tcl::fpnum_equal(&tcl::format_list(e), &tcl::format_list(got))
                };
                match self {
                    Outcome::Values(v) => lists_eq(&exp, v),
                    Outcome::Caught0(v) => {
                        exp.len() == 2
                            && exp[0] == "0"
                            && tcl::parse_list(&exp[1]).is_ok_and(|inner| lists_eq(&inner, v))
                    }
                    Outcome::Caught1(m) => exp.len() == 2 && exp[0] == "1" && &exp[1] == m,
                    Outcome::Error(_) => false,
                }
            }
        }
    }
}

fn escape_line(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn unescape_line(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(o) => out.push(o),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

// --- corpus file format -------------------------------------------------------
//
//   # header comment lines
//   @case <status> <name>
//   @exec | @catch          followed by SQL payload lines
//   @reopen | @reset | @memory | @delete
//   @expect list | @expect glob   followed by the raw expected payload
//   @end
//
// Payload lines that begin with `@` are written with one extra `@`.

fn push_payload(out: &mut String, text: &str) {
    for line in text.trim_end_matches('\n').split('\n') {
        if line.starts_with('@') {
            out.push('@');
        }
        out.push_str(line);
        out.push('\n');
    }
}

/// Serialize cases into the corpus format (after `header`).
pub fn write_corpus(header: &str, cases: &[Case]) -> String {
    let mut out = String::new();
    for line in header.lines() {
        out.push_str("# ");
        out.push_str(line);
        out.push('\n');
    }
    for c in cases {
        let name = if c.name.is_empty() { "-" } else { &c.name };
        out.push_str(&format!(
            "@case {} {}\n",
            c.status.as_str(),
            name.replace('\n', " ")
        ));
        for a in &c.actions {
            match a {
                Action::Exec(s) => {
                    out.push_str("@exec\n");
                    push_payload(&mut out, s);
                }
                Action::Exec2(s) => {
                    out.push_str("@exec2\n");
                    push_payload(&mut out, s);
                }
                Action::Catch(s) => {
                    out.push_str("@catch\n");
                    push_payload(&mut out, s);
                }
                Action::Catch2(s) => {
                    out.push_str("@catch2\n");
                    push_payload(&mut out, s);
                }
                Action::Sort => out.push_str("@sort\n"),
                Action::NullValue(n) => {
                    out.push_str("@nullvalue\n");
                    push_payload(&mut out, n);
                }
                Action::Reopen => out.push_str("@reopen\n"),
                Action::Reset => out.push_str("@reset\n"),
                Action::Memory => out.push_str("@memory\n"),
                Action::Delete => out.push_str("@delete\n"),
            }
        }
        if c.status != Status::Run {
            match &c.expect {
                Some(Expect::List(s)) => {
                    out.push_str("@expect list\n");
                    push_payload(&mut out, s);
                }
                Some(Expect::Glob(s)) => {
                    out.push_str("@expect glob\n");
                    push_payload(&mut out, s);
                }
                Some(Expect::Hash(s)) => {
                    out.push_str("@expect hash\n");
                    push_payload(&mut out, s);
                }
                None => {}
            }
        }
        out.push_str("@end\n");
    }
    out
}

/// Parse the corpus format back into cases.
pub fn read_corpus(text: &str) -> Result<Vec<Case>, String> {
    enum Slot {
        None,
        Exec,
        Exec2,
        Catch,
        Catch2,
        Null,
        ExpList,
        ExpGlob,
        ExpHash,
    }
    let mut cases = Vec::new();
    let mut cur: Option<Case> = None;
    let mut slot = Slot::None;
    let mut buf = String::new();
    let flush = |cur: &mut Option<Case>, slot: &mut Slot, buf: &mut String| {
        if let Some(c) = cur.as_mut() {
            let mut text = std::mem::take(buf);
            if text.ends_with('\n') {
                text.pop();
            }
            match slot {
                Slot::Exec => c.actions.push(Action::Exec(text)),
                Slot::Exec2 => c.actions.push(Action::Exec2(text)),
                Slot::Catch => c.actions.push(Action::Catch(text)),
                Slot::Catch2 => c.actions.push(Action::Catch2(text)),
                Slot::Null => c.actions.push(Action::NullValue(text)),
                Slot::ExpList => c.expect = Some(Expect::List(text)),
                Slot::ExpGlob => c.expect = Some(Expect::Glob(text)),
                Slot::ExpHash => c.expect = Some(Expect::Hash(text)),
                Slot::None => {}
            }
        }
        *slot = Slot::None;
        buf.clear();
    };
    for (lineno, line) in text.lines().enumerate() {
        let directive = line.starts_with('@') && !line.starts_with("@@");
        if !directive {
            if cur.is_none() {
                if line.starts_with('#') || line.trim().is_empty() {
                    continue;
                }
                return Err(format!("line {}: payload outside a case", lineno + 1));
            }
            let l = line.strip_prefix('@').unwrap_or(line);
            buf.push_str(l);
            buf.push('\n');
            continue;
        }
        flush(&mut cur, &mut slot, &mut buf);
        let (d, rest) = line.split_once(' ').unwrap_or((line, ""));
        match d {
            "@case" => {
                let (st, name) = rest.split_once(' ').unwrap_or((rest, "-"));
                let status = Status::parse(st).ok_or(format!("line {}: bad status", lineno + 1))?;
                cur = Some(Case {
                    name: name.to_string(),
                    actions: Vec::new(),
                    expect: None,
                    status,
                });
            }
            "@exec" => slot = Slot::Exec,
            "@exec2" => slot = Slot::Exec2,
            "@catch" => slot = Slot::Catch,
            "@catch2" => slot = Slot::Catch2,
            "@nullvalue" => slot = Slot::Null,
            "@reopen" | "@reset" | "@memory" | "@delete" | "@sort" => {
                let a = match d {
                    "@sort" => Action::Sort,
                    "@reopen" => Action::Reopen,
                    "@reset" => Action::Reset,
                    "@memory" => Action::Memory,
                    _ => Action::Delete,
                };
                cur.as_mut().ok_or("action outside a case")?.actions.push(a);
            }
            "@expect" => {
                slot = match rest {
                    "glob" => Slot::ExpGlob,
                    "hash" => Slot::ExpHash,
                    _ => Slot::ExpList,
                }
            }
            "@end" => {
                if let Some(c) = cur.take() {
                    cases.push(c);
                }
            }
            _ => return Err(format!("line {}: unknown directive {d}", lineno + 1)),
        }
    }
    if cur.is_some() {
        return Err("unterminated case".into());
    }
    Ok(cases)
}
