//! Turn a SQLite `.test` script into [`Case`]s without a real Tcl
//! interpreter.
//!
//! A tiny interpreter walks the script: `set`/`incr`/`append`/`lappend`/
//! `unset`, `foreach`/`for`/`while`/`if` (unrolled, with a budget), `expr`
//! (see `texpr.rs`), `[command]` substitution of pure commands (`list`,
//! `string`, `format`, `lindex`, …), `ifcapable` (resolved against the
//! oracle build's options), and the tester's SQL commands: `do_execsql_test`,
//! `do_catchsql_test`, `do_eqp_test`, `do_test` whose body is made of the
//! above plus `execsql`/`catchsql`/`db eval`/`db one` (and the
//! `set v [catch {execsql …} msg]; lappend v $msg` idiom, simple
//! close/reopen), `integrity_check`, `reset_db`, `forcedelete`. Tcl
//! variables named in SQL (`$x`, `:x`, `@x`) are bound as `tclsqlite` binds
//! them ([`Action::Bind`]).
//!
//! Everything else is skipped: both engines see the same skipped stream, and
//! the oracle pass weeds out any case the skipping invalidated.

use super::model::{Action, Bind, Case, Expect, Status};
use super::tcl::{self, Command, Resolver, TVal, Word, WordKind};
use super::texpr;
use std::collections::{BTreeMap, HashMap};

/// Capabilities the oracle (`sqlite3` 3.55.0 CLI build) lacks; every other
/// `ifcapable` name is taken as present (the tester's `sqlite_options`
/// defaults, minus the OMIT/ENABLE options of that build).
const MISSING_CAPS: &[&str] = &[
    "icu",
    "stat4",
    "stat3",
    "update_delete_limit",
    "crashtest",
    "tclvar",
    "memorymanage",
    "snapshot",
    "fts4_deferred",
    "ordered_set_aggregates",
    "columnmetadata",
    "unlock_notify",
    "sqllog",
    "cursorhints",
    "secure_delete",
    "atomicwrite",
    "zipvfs",
    "rbu",
    "oversize_cell_check",
    "lock_proxy_pragmas",
    "prefer_proxy_locking",
    "mem3",
    "mem5",
    "fts3_tokenizer",
    "fts3_parenthesis",
    "normalize",
    "have_zlib",
    "hiddencolumns",
    "rowid32",
    "small_stack",
    "debug",
    "case_sensitive_like",
    "qpsg",
    "null_trim",
    "sorter_reference",
    "rtree_int_only",
    "multiplex",
    "async",
    "quota",
    "mutex_noop",
    "reverse_unordered_selects",
    "setlk",
    "8_3_names",
    "enable_persist_wal",
    "allow_rowid_in_view",
    "tclvar",
];

/// Statistics about what the extractor recognized.
#[derive(Debug, Default, Clone)]
pub struct ExtractStats {
    /// `do_*` assertions seen (recognized or not; each loop iteration
    /// counts).
    pub assertions: usize,
    /// Assertions skipped as unsupported.
    pub unsupported: usize,
    /// Why assertions were skipped (first error, abbreviated) → count.
    pub reasons: BTreeMap<String, usize>,
    /// The file hit the per-file case budget and was cut short.
    pub capped: bool,
}

/// What a command evaluated to.
enum R {
    /// A Tcl value known statically.
    Val(TVal),
    /// The result of the last SQL action.
    Db,
    /// Something the harness cannot know (e.g. `catch`'s return code).
    Unknown,
}

/// The most actions one case (a `do_test` body, or a run of setup
/// statements) may hold.
const MAX_ACTIONS: usize = 3000;
/// The most loop iterations unrolled per file.
const MAX_ITERATIONS: usize = 20_000;
/// The most cases extracted per file: past it (a loop generating thousands
/// of assertions) the rest of the file is dropped.
const MAX_CASES: usize = 1500;
/// The largest SQL text + bound values one action may carry.
const MAX_PAYLOAD: usize = 16 * 1024;
/// The most SQL text + bound values one file may carry.
const MAX_FILE_PAYLOAD: usize = 512 * 1024;

struct Extractor {
    vars: HashMap<String, TVal>,
    prefix: Option<String>,
    cases: Vec<Case>,
    stats: ExtractStats,
    stopped: bool,
    /// Inside a `do_test` body: the actions collected so far.
    body: Option<Vec<Action>>,
    /// Top-level setup actions not yet turned into a case.
    pending: Vec<Action>,
    /// Inside `[command]` substitution: SQL is not allowed.
    static_only: usize,
    /// Inside `catch {…}`: SQL errors do not propagate.
    catching: usize,
    /// `db close` seen without a reopen.
    closed: bool,
    iterations: usize,
    depth: usize,
    /// Inside a loop: setup statements coalesce into one case.
    in_loop: usize,
    /// Assertion sites seen → whether one was ever extracted.
    sites: HashMap<String, bool>,
    /// Procs the script defined: parameter specs and body.
    procs: HashMap<String, (Vec<String>, String)>,
    /// Active proc calls, innermost last (the globals are `vars`).
    frames: Vec<Frame>,
    /// A `return` value unwinding the current proc.
    ret: Option<TVal>,
    /// SQL text + bound values extracted so far.
    payload: usize,
}

/// One proc call's variables.
#[derive(Default, Clone)]
struct Frame {
    locals: HashMap<String, TVal>,
    /// Names `global` linked to the global variables.
    linked: std::collections::HashSet<String>,
}

/// Extract the cases of one test script. The first case resets the database
/// (the tester's initial `reset_db`).
pub fn extract(script: &str) -> (Vec<Case>, ExtractStats) {
    let mut x = Extractor {
        vars: HashMap::new(),
        prefix: None,
        cases: vec![Case {
            name: String::new(),
            actions: vec![Action::Reset],
            expect: None,
            status: Status::Run,
        }],
        stats: ExtractStats::default(),
        stopped: false,
        body: None,
        pending: Vec::new(),
        static_only: 0,
        catching: 0,
        closed: false,
        iterations: 0,
        depth: 0,
        in_loop: 0,
        sites: HashMap::new(),
        procs: HashMap::new(),
        frames: Vec::new(),
        ret: None,
        payload: 0,
    };
    x.vars.insert("testdir".into(), TVal::Str("test".into()));
    let _ = x.script(script);
    x.flush();
    x.stats.assertions = x.sites.len();
    x.stats.unsupported = x.sites.values().filter(|ok| !**ok).count();
    (x.cases, x.stats)
}

fn is_test_db(f: &str) -> bool {
    matches!(f, "test.db" | "./test.db")
}

/// The Tcl variables a SQL text names as parameters (`$x`, `:x`, `@x`, with
/// their sigil), or `Err` when the SQL would touch other database files
/// (created relative to the working directory) or names an array element.
fn sql_params(sql: &str) -> Result<Vec<String>, String> {
    let b = sql.as_bytes();
    let idc = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80;
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' | b'`' => {
                let q = b[i];
                let start = i + 1;
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                // A literal naming a database file (ATTACH, VACUUM INTO, …)
                // would be created relative to the working directory.
                let lit = sql[start..i.min(b.len())].to_ascii_lowercase();
                if lit.contains(".db")
                    || lit.starts_with("file:")
                    || lit.contains("test") && lit.contains('.')
                {
                    return Err("SQL names a database file".into());
                }
            }
            b'[' => {
                while i < b.len() && b[i] != b']' {
                    i += 1;
                }
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            c @ (b'$' | b'@' | b':') if i == 0 || !idc(b[i - 1]) => {
                let s = i;
                let mut j = i + 1;
                loop {
                    if j < b.len() && idc(b[j]) && !(c != b'$' && b[j] == b'$') {
                        j += 1;
                    } else if c == b'$' && b.get(j) == Some(&b':') && b.get(j + 1) == Some(&b':') {
                        j += 2;
                    } else {
                        break;
                    }
                }
                if j > s + 1 {
                    if c == b'$' && b.get(j) == Some(&b'(') {
                        return Err("SQL binds an array element".into());
                    }
                    let name = sql[s..j].to_string();
                    if !out.contains(&name) {
                        out.push(name);
                    }
                    i = j;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let lower = sql.to_ascii_lowercase();
    if lower.contains("attach")
        || vacuum_into(&lower)
        || lower.contains("readfile")
        || lower.contains("writefile")
    {
        return Err("SQL touches other files".into());
    }
    Ok(out)
}

/// Whether SQL has a `VACUUM [schema] INTO` (whose target, even `:memory:`,
/// may land in the working directory).
fn vacuum_into(lower: &str) -> bool {
    let t: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || c == ';')
        .filter(|s| !s.is_empty())
        .collect();
    t.iter().enumerate().any(|(k, w)| {
        *w == "vacuum" && (t.get(k + 1) == Some(&"into") || t.get(k + 2) == Some(&"into"))
    })
}

/// `lindex`/`string index` style index: `N`, `end`, `end-N`, `end+N`.
fn tcl_index(s: &str, len: usize) -> Result<i64, String> {
    let s = s.trim();
    let len = len as i64;
    if let Some(r) = s.strip_prefix("end") {
        if r.is_empty() {
            return Ok(len - 1);
        }
        let n: i64 = r[1..].parse().map_err(|_| format!("bad index {s}"))?;
        return Ok(if r.starts_with('-') {
            len - 1 - n
        } else {
            len - 1 + n
        });
    }
    if let Some((a, b)) = s.split_once(['+', '-']) {
        let (x, y): (i64, i64) = (
            a.parse().map_err(|_| format!("bad index {s}"))?,
            b.parse().map_err(|_| format!("bad index {s}"))?,
        );
        return Ok(if s.contains('+') { x + y } else { x - y });
    }
    s.parse().map_err(|_| format!("bad index {s}"))
}

fn int_arg(s: &str) -> Result<i64, String> {
    match texpr::to_number(s) {
        Some(TVal::Int(i)) => Ok(i),
        _ => Err(format!("expected integer but got {s:?}")),
    }
}

/// Tcl's `format` for the common conversions.
fn tcl_format(fmt: &str, args: &[String]) -> Result<String, String> {
    let mut out = String::new();
    let mut it = args.iter();
    let c: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    while i < c.len() {
        if c[i] != '%' {
            out.push(c[i]);
            i += 1;
            continue;
        }
        i += 1;
        if c.get(i) == Some(&'%') {
            out.push('%');
            i += 1;
            continue;
        }
        let (mut left, mut zero, mut plus, mut space) = (false, false, false, false);
        while let Some(&f) = c.get(i) {
            match f {
                '-' => left = true,
                '0' => zero = true,
                '+' => plus = true,
                ' ' => space = true,
                _ => break,
            }
            i += 1;
        }
        let mut width = 0usize;
        while let Some(d) = c.get(i).and_then(|x| x.to_digit(10)) {
            width = width * 10 + d as usize;
            i += 1;
        }
        let mut prec: Option<usize> = None;
        if c.get(i) == Some(&'.') {
            i += 1;
            let mut p = 0;
            while let Some(d) = c.get(i).and_then(|x| x.to_digit(10)) {
                p = p * 10 + d as usize;
                i += 1;
            }
            prec = Some(p);
        }
        // Size modifiers are irrelevant for 64-bit values.
        while matches!(c.get(i), Some('l' | 'h')) {
            i += 1;
        }
        let Some(&conv) = c.get(i) else {
            return Err("format: truncated spec".into());
        };
        i += 1;
        let arg = it.next().ok_or("format: not enough arguments")?;
        let sign = |neg: bool| {
            if neg {
                "-"
            } else if plus {
                "+"
            } else if space {
                " "
            } else {
                ""
            }
        };
        let (body, numeric_sign) = match conv {
            'd' | 'i' | 'u' => {
                let v = int_arg(arg)?;
                (v.unsigned_abs().to_string(), Some(sign(v < 0)))
            }
            'x' | 'X' | 'o' => {
                let v = int_arg(arg)?;
                let s = match conv {
                    'x' => format!("{v:x}"),
                    'X' => format!("{v:X}"),
                    _ => format!("{v:o}"),
                };
                (s, Some(""))
            }
            'c' => {
                let v = int_arg(arg)?;
                (
                    char::from_u32(v as u32)
                        .ok_or("format: bad char")?
                        .to_string(),
                    None,
                )
            }
            's' => {
                let s = match prec {
                    Some(p) => arg.chars().take(p).collect(),
                    None => arg.clone(),
                };
                (s, None)
            }
            'f' | 'e' | 'E' => {
                let v = match texpr::to_number(arg) {
                    Some(TVal::Int(n)) => n as f64,
                    Some(TVal::Dbl(d)) => d,
                    _ => return Err(format!("format: expected number, got {arg:?}")),
                };
                let p = prec.unwrap_or(6);
                let s = if conv == 'f' {
                    format!("{:.*}", p, v.abs())
                } else {
                    let s = format!("{:.*e}", p, v.abs());
                    let (m, e) = s.split_once('e').unwrap();
                    let e: i32 = e.parse().unwrap();
                    let es = if e < 0 { '-' } else { '+' };
                    let r = format!("{m}e{es}{:02}", e.abs());
                    if conv == 'E' { r.to_uppercase() } else { r }
                };
                (s, Some(sign(v.is_sign_negative() && v != 0.0)))
            }
            _ => return Err(format!("format: %{conv}")),
        };
        let sgn = numeric_sign.unwrap_or("");
        let len = sgn.chars().count() + body.chars().count();
        if len >= width {
            out.push_str(sgn);
            out.push_str(&body);
        } else if left {
            out.push_str(sgn);
            out.push_str(&body);
            out.push_str(&" ".repeat(width - len));
        } else if zero && numeric_sign.is_some() {
            out.push_str(sgn);
            out.push_str(&"0".repeat(width - len));
            out.push_str(&body);
        } else {
            out.push_str(&" ".repeat(width - len));
            out.push_str(sgn);
            out.push_str(&body);
        }
    }
    Ok(out)
}

/// The pure Tcl commands, over already-substituted arguments.
fn builtin(head: &str, a: &[String]) -> Option<Result<TVal, String>> {
    let s = |v: String| Ok(TVal::Str(v));
    let list = |x: &str| tcl::parse_list(x);
    Some(match (head, a.len()) {
        ("list", _) => s(tcl::format_list(a)),
        ("llength", 1) => list(&a[0]).map(|l| TVal::Int(l.len() as i64)),
        ("lindex", 1) => s(a[0].clone()),
        ("lindex", 2) => list(&a[0]).and_then(|l| {
            let k = tcl_index(&a[1], l.len())?;
            Ok(TVal::Str(
                usize::try_from(k)
                    .ok()
                    .and_then(|k| l.get(k).cloned())
                    .unwrap_or_default(),
            ))
        }),
        ("lrange", 3) => list(&a[0]).and_then(|l| {
            let f = tcl_index(&a[1], l.len())?.max(0) as usize;
            let t = tcl_index(&a[2], l.len())?;
            if t < 0 || f > t as usize || f >= l.len() {
                return Ok(TVal::Str(String::new()));
            }
            let t = (t as usize).min(l.len() - 1);
            Ok(TVal::Str(tcl::format_list(&l[f..=t])))
        }),
        ("lreverse", 1) => list(&a[0]).map(|mut l| {
            l.reverse();
            TVal::Str(tcl::format_list(&l))
        }),
        ("concat", _) => s(a
            .iter()
            .map(|x| x.trim())
            .filter(|x| !x.is_empty())
            .collect::<Vec<_>>()
            .join(" ")),
        ("join", 1 | 2) => list(&a[0]).map(|l| TVal::Str(l.join(a.get(1).map_or(" ", |x| x)))),
        ("lsort", n) if n >= 1 => {
            let (opts, l) = a.split_at(n - 1);
            let Ok(mut l) = list(&l[0]) else {
                return Some(Err("lsort: bad list".into()));
            };
            let (mut int, mut real, mut dec, mut uniq) = (false, false, false, false);
            for o in opts {
                match o.as_str() {
                    "-integer" => int = true,
                    "-real" => real = true,
                    "-decreasing" => dec = true,
                    "-increasing" | "-ascii" => {}
                    "-unique" => uniq = true,
                    _ => return Some(Err(format!("lsort {o}"))),
                }
            }
            if int || real {
                let mut keyed = Vec::new();
                for e in l {
                    match e.trim().parse::<f64>() {
                        Ok(v) => keyed.push((v, e)),
                        Err(_) => return Some(Err("lsort: non-numeric".into())),
                    }
                }
                keyed.sort_by(|x, y| x.0.partial_cmp(&y.0).unwrap_or(std::cmp::Ordering::Equal));
                l = keyed.into_iter().map(|x| x.1).collect();
            } else {
                l.sort();
            }
            if dec {
                l.reverse();
            }
            if uniq {
                l.dedup();
            }
            s(tcl::format_list(&l))
        }
        ("format", n) if n >= 1 => tcl_format(&a[0], &a[1..]).map(TVal::Str),
        ("string", n) if n >= 2 => {
            let sub = a[0].as_str();
            let x = &a[1];
            let chars: Vec<char> = x.chars().collect();
            match (sub, n) {
                ("repeat", 3) => match int_arg(&a[2]) {
                    Ok(k) if (0..=10_000_000).contains(&k) => s(x.repeat(k as usize)),
                    Ok(_) => Err("string repeat: count".into()),
                    Err(e) => Err(e),
                },
                ("length", 2) => Ok(TVal::Int(chars.len() as i64)),
                ("toupper", 2) => s(x.to_uppercase()),
                ("tolower", 2) => s(x.to_lowercase()),
                ("trim", 2) => s(x.trim().to_string()),
                ("trimleft", 2) => s(x.trim_start().to_string()),
                ("trimright", 2) => s(x.trim_end().to_string()),
                ("trim", 3) => s(x.trim_matches(|c| a[2].contains(c)).to_string()),
                ("trimleft", 3) => s(x.trim_start_matches(|c| a[2].contains(c)).to_string()),
                ("trimright", 3) => s(x.trim_end_matches(|c| a[2].contains(c)).to_string()),
                ("index", 3) => tcl_index(&a[2], chars.len()).map(|k| {
                    TVal::Str(
                        usize::try_from(k)
                            .ok()
                            .and_then(|k| chars.get(k))
                            .map(|c| c.to_string())
                            .unwrap_or_default(),
                    )
                }),
                ("range", 4) => (|| {
                    let f = tcl_index(&a[2], chars.len())?.max(0) as usize;
                    let t = tcl_index(&a[3], chars.len())?;
                    if t < 0 || f > t as usize || f >= chars.len() {
                        return Ok(TVal::Str(String::new()));
                    }
                    let t = (t as usize).min(chars.len() - 1);
                    Ok(TVal::Str(chars[f..=t].iter().collect()))
                })(),
                ("equal", 3) => Ok(TVal::Int(i64::from(a[1] == a[2]))),
                ("compare", 3) => Ok(TVal::Int(match a[1].cmp(&a[2]) {
                    std::cmp::Ordering::Less => -1,
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => 1,
                })),
                ("match", 3) => Ok(TVal::Int(i64::from(tcl::glob_match(&a[1], &a[2])))),
                ("first", 3) => Ok(TVal::Int(match a[2].find(a[1].as_str()) {
                    Some(k) => a[2][..k].chars().count() as i64,
                    None => -1,
                })),
                ("map", 3) => (|| {
                    let m = tcl::parse_list(&a[1])?;
                    if m.len() % 2 != 0 {
                        return Err("string map: odd list".to_string());
                    }
                    let mut out = String::new();
                    let mut rest = a[2].as_str();
                    'outer: while !rest.is_empty() {
                        for p in m.chunks(2) {
                            if !p[0].is_empty() && rest.starts_with(p[0].as_str()) {
                                out.push_str(&p[1]);
                                rest = &rest[p[0].len()..];
                                continue 'outer;
                            }
                        }
                        let ch = rest.chars().next().unwrap();
                        out.push(ch);
                        rest = &rest[ch.len_utf8()..];
                    }
                    Ok(TVal::Str(out))
                })(),
                _ => Err(format!("string {sub}")),
            }
        }
        _ => return None,
    })
}

impl Resolver for Extractor {
    fn var(&mut self, name: &str) -> Result<TVal, String> {
        self.lookup(name)
            .cloned()
            .ok_or_else(|| format!("unknown variable ${name}"))
    }

    fn cmd(&mut self, script: &str) -> Result<TVal, String> {
        self.static_only += 1;
        let r = self.script(script);
        self.static_only -= 1;
        match r? {
            R::Val(v) => Ok(v),
            _ => Err("command substitution of SQL".into()),
        }
    }
}

impl Extractor {
    fn w(&mut self, w: &Word) -> Result<TVal, String> {
        tcl::word_value(w, self)
    }

    fn ws(&mut self, w: &Word) -> Result<String, String> {
        self.w(w).map(|v| v.to_str())
    }

    fn strict(&self) -> bool {
        self.body.is_some() || self.static_only > 0
    }

    /// Run a script; in a `do_test` body (or a substitution) the first
    /// unsupported command fails the whole thing, elsewhere it is skipped.
    fn script(&mut self, src: &str) -> Result<R, String> {
        if self.depth > 40 {
            return Err("nesting too deep".into());
        }
        let cmds = match tcl::parse_script(src) {
            Ok(c) => c,
            Err(e) => {
                if !self.strict() {
                    self.stopped = true;
                }
                return Err(e);
            }
        };
        self.depth += 1;
        let mut last = R::Val(TVal::Str(String::new()));
        let mut i = 0;
        let mut err = None;
        while i < cmds.len() && !self.stopped {
            let (r, used) = match self.catch_idiom(&cmds[i], cmds.get(i + 1)) {
                Some(r) => (r, 2),
                None => (self.command(&cmds[i]), 1),
            };
            i += used;
            match r {
                Ok(v) => last = v,
                Err(e) if self.strict() => {
                    err = Some(e);
                    break;
                }
                Err(_) => last = R::Unknown,
            }
            if self.in_loop == 0 && self.body.is_none() && self.static_only == 0 {
                self.flush();
            }
            if self.ret.is_some() {
                break;
            }
        }
        self.depth -= 1;
        match err {
            Some(e) => Err(e),
            None => Ok(last),
        }
    }

    fn fix_name(&self, name: &str) -> String {
        match &self.prefix {
            Some(p) if name.starts_with(|c: char| c.is_ascii_digit()) => format!("{p}-{name}"),
            _ => name.to_string(),
        }
    }

    fn flush(&mut self) {
        if !self.pending.is_empty() {
            let actions = std::mem::take(&mut self.pending);
            self.cases.push(Case {
                name: String::new(),
                actions,
                expect: None,
                status: Status::Run,
            });
        }
    }

    fn push_case(&mut self, name: &str, actions: Vec<Action>, expect: Expect) {
        self.flush();
        if self.cases.len() >= MAX_CASES {
            self.stopped = true;
            self.stats.capped = true;
            return;
        }
        let name = self.fix_name(name);
        self.cases.push(Case {
            name,
            actions,
            expect: Some(expect),
            status: Status::Run,
        });
    }

    fn emit(&mut self, a: Action) -> Result<(), String> {
        if self.static_only > 0 {
            return Err("SQL in command substitution".into());
        }
        match &mut self.body {
            Some(b) => {
                if b.len() >= MAX_ACTIONS {
                    return Err("too many actions".into());
                }
                b.push(a);
            }
            None => {
                if self.pending.len() >= MAX_ACTIONS {
                    self.flush();
                }
                self.pending.push(a);
            }
        }
        Ok(())
    }

    /// The actions running `sql` takes: its variable bindings, then the SQL.
    fn sql_actions(
        &mut self,
        sql: String,
        make: fn(String) -> Action,
    ) -> Result<Vec<Action>, String> {
        let names = sql_params(&sql)?;
        let mut binds = Vec::new();
        for n in names {
            let v = self.var(&n[1..])?;
            let b = if n.starts_with('@') {
                Bind::Blob(v.to_str().chars().map(|c| c as u32 as u8).collect())
            } else {
                match v {
                    TVal::Int(i) => Bind::Int(i),
                    TVal::Dbl(d) => Bind::Real(d),
                    TVal::Str(s) => {
                        if s.contains('\0') {
                            return Err("NUL in a bound string".into());
                        }
                        Bind::Text(s)
                    }
                }
            };
            binds.push((n, b));
        }
        // Keep the committed corpus small: no multi-megabyte documents.
        let size = sql.len()
            + binds
                .iter()
                .map(|(_, b)| match b {
                    Bind::Text(t) => t.len(),
                    Bind::Blob(b) => 2 * b.len(),
                    _ => 8,
                })
                .sum::<usize>();
        if size > MAX_PAYLOAD {
            return Err("SQL/bindings too large for the corpus".into());
        }
        self.payload += size;
        if self.payload > MAX_FILE_PAYLOAD {
            // A loop feeding megabytes of documents: drop the rest.
            self.stopped = true;
            self.stats.capped = true;
            return Err("file payload budget exhausted".into());
        }
        let mut a = make(sql);
        if self.catching > 0 {
            a = match a {
                Action::Exec(s) => Action::Catch(s),
                Action::Exec2(s) => Action::Catch2(s),
                other => other,
            };
        }
        let mut out = Vec::new();
        if !binds.is_empty() {
            out.push(Action::Bind(binds));
        }
        out.push(a);
        Ok(out)
    }

    /// `sql_actions` for the tester's `do_*_test` commands, whose SQL runs
    /// (through `do_test`) at the global level: bindings see the globals.
    fn global_sql_actions(
        &mut self,
        sql: String,
        make: fn(String) -> Action,
    ) -> Result<Vec<Action>, String> {
        let saved = std::mem::take(&mut self.frames);
        let r = self.sql_actions(sql, make);
        self.frames = saved;
        r
    }

    fn emit_sql(&mut self, sql: String, make: fn(String) -> Action) -> Result<R, String> {
        if self.static_only > 0 {
            return Err("SQL in command substitution".into());
        }
        for a in self.sql_actions(sql, make)? {
            self.emit(a)?;
        }
        Ok(R::Db)
    }

    fn set_var(&mut self, name: String, v: TVal) {
        let global =
            name.starts_with("::") || self.frames.last().is_none_or(|f| f.linked.contains(&name));
        let name = name.trim_start_matches("::").to_string();
        if global {
            if name == "testprefix" {
                self.prefix = Some(v.to_str());
            }
            self.vars.insert(name, v);
        } else {
            self.frames.last_mut().unwrap().locals.insert(name, v);
        }
    }

    /// A variable in the current scope (`::x` is always global; inside a
    /// proc, only `global`-linked names reach the globals).
    fn lookup(&self, name: &str) -> Option<&TVal> {
        if let Some(n) = name.strip_prefix("::") {
            return self.vars.get(n);
        }
        match self.frames.last() {
            Some(f) if !f.linked.contains(name) => f.locals.get(name),
            _ => self.vars.get(name),
        }
    }

    fn unset_var(&mut self, name: &str) {
        if let Some(n) = name.strip_prefix("::") {
            self.vars.remove(n);
            return;
        }
        match self.frames.last_mut() {
            Some(f) if !f.linked.contains(name) => {
                f.locals.remove(name);
            }
            _ => {
                self.vars.remove(name);
            }
        }
    }

    /// Call a script-defined proc: a new variable frame with its arguments.
    fn call_proc(&mut self, head: &str, args: &[Word]) -> Result<R, String> {
        let (params, body) = self.procs.get(head).cloned().unwrap();
        if self.frames.len() > 20 {
            return Err("proc recursion too deep".into());
        }
        let vals: Vec<TVal> = args.iter().map(|w| self.w(w)).collect::<Result<_, _>>()?;
        let mut f = Frame::default();
        let mut k = 0;
        for (i, p) in params.iter().enumerate() {
            let spec = tcl::parse_list(p)?;
            let name = spec.first().cloned().unwrap_or_default();
            if name == "args" && i + 1 == params.len() {
                let rest: Vec<String> = vals[k.min(vals.len())..]
                    .iter()
                    .map(|v| v.to_str())
                    .collect();
                f.locals.insert(name, TVal::Str(tcl::format_list(&rest)));
                k = vals.len();
                break;
            }
            match (vals.get(k), spec.get(1)) {
                (Some(v), _) => {
                    f.locals.insert(name, v.clone());
                }
                (None, Some(d)) => {
                    f.locals.insert(name, TVal::Str(d.clone()));
                }
                (None, None) => return Err(format!("{head}: missing argument {name}")),
            }
            k += 1;
        }
        if k < vals.len() {
            return Err(format!("{head}: too many arguments"));
        }
        self.frames.push(f);
        let r = self.script(&body);
        self.frames.pop();
        let ret = self.ret.take();
        let r = r?;
        Ok(match ret {
            Some(v) => R::Val(v),
            None => r,
        })
    }

    /// `uplevel ?level? arg…`: run the script in the caller's frame (or the
    /// global one for `#0`).
    fn uplevel(&mut self, args: &[Word]) -> Result<R, String> {
        let mut words: Vec<String> = args.iter().map(|w| self.ws(w)).collect::<Result<_, _>>()?;
        let mut level = 1usize;
        if words.len() > 1 {
            if words[0] == "#0" {
                level = usize::MAX;
                words.remove(0);
            } else if let Ok(n) = words[0].parse::<usize>() {
                level = n;
                words.remove(0);
            }
        }
        let script = words.join(" ");
        let keep = self.frames.len().saturating_sub(level);
        let saved = self.frames.split_off(keep);
        let r = self.script(&script);
        self.frames.extend(saved);
        r
    }

    fn tick(&mut self) -> Result<(), String> {
        self.iterations += 1;
        if self.iterations > MAX_ITERATIONS {
            return Err("loop budget exhausted".into());
        }
        Ok(())
    }

    fn cond(&mut self, src: &str) -> Result<bool, String> {
        let v = texpr::expr(src, self)?;
        texpr::is_true(&v)
    }

    /// `set V [catch {execsql {SQL}} M] ; lappend V $M` (optionally
    /// `[lsort $M]`): a `catchsql`.
    fn catch_idiom(&mut self, c: &Command, next: Option<&Command>) -> Option<Result<R, String>> {
        if !(c.len() == 3
            && c[0].text == "set"
            && c[2].kind == WordKind::Bare
            && c[2].text.starts_with("[catch ")
            && c[2].text.ends_with(']'))
        {
            return None;
        }
        let inner = &c[2].text[1..c[2].text.len() - 1];
        let ic = tcl::parse_script(inner).ok()?;
        if ic.len() != 1 || ic[0].len() != 3 {
            return None;
        }
        let v = &c[1].text;
        let m = &ic[0][2].text;
        let next = next?;
        if next.len() != 3 || next[0].text != "lappend" || &next[1].text != v {
            return None;
        }
        let sorted = if next[2].text == format!("${m}") {
            false
        } else if next[2].text == format!("[lsort ${m}]") {
            true
        } else {
            return None;
        };
        let r = (|| {
            let body = self.ws(&ic[0][1])?;
            let bc = tcl::parse_script(&body)?;
            if bc.len() != 1 {
                return Err("catch idiom: several commands".to_string());
            }
            self.unset_var(v.as_str());
            self.unset_var(m.as_str());
            self.catching += 1;
            let r = self.command(&bc[0]);
            self.catching -= 1;
            match r? {
                R::Db => {}
                _ => return Err("catch idiom: not SQL".into()),
            }
            if sorted {
                self.emit(Action::Sort)?;
            }
            Ok(R::Db)
        })();
        Some(r)
    }

    fn command(&mut self, c: &Command) -> Result<R, String> {
        let head = self.ws(&c[0])?;
        let args = &c[1..];
        let val = |v: TVal| Ok(R::Val(v));
        let empty = || Ok(R::Val(TVal::Str(String::new())));
        match head.as_str() {
            "set" if args.len() == 1 => {
                let name = self.ws(&args[0])?;
                val(self.var(&name)?)
            }
            "set" if args.len() == 2 => {
                let name = self.ws(&args[0])?;
                match self.w(&args[1]) {
                    Ok(v) => {
                        self.set_var(name, v.clone());
                        val(v)
                    }
                    Err(e) => {
                        self.unset_var(&name);
                        Err(e)
                    }
                }
            }
            "incr" if (1..=2).contains(&args.len()) => {
                let name = self.ws(&args[0])?;
                let by = match args.get(1) {
                    Some(w) => int_arg(&self.ws(w)?)?,
                    None => 1,
                };
                let cur = match self.lookup(&name) {
                    Some(v) => int_arg(&v.to_str()),
                    None => Ok(0),
                };
                match cur.and_then(|c| c.checked_add(by).ok_or("incr overflow".into())) {
                    Ok(n) => {
                        self.set_var(name, TVal::Int(n));
                        val(TVal::Int(n))
                    }
                    Err(e) => {
                        self.unset_var(&name);
                        Err(e)
                    }
                }
            }
            "append" | "lappend" if !args.is_empty() => {
                let name = self.ws(&args[0])?;
                let mut items = Vec::new();
                for w in &args[1..] {
                    match self.ws(w) {
                        Ok(s) => items.push(s),
                        Err(e) => {
                            self.unset_var(&name);
                            return Err(e);
                        }
                    }
                }
                let cur = self.lookup(&name).map(|v| v.to_str()).unwrap_or_default();
                let new = if head == "append" {
                    cur + &items.concat()
                } else {
                    // Appending each element's quoted form to the string
                    // keeps it a list without re-parsing (linear in loops).
                    let mut l = cur;
                    for it in &items {
                        let first = l.trim().is_empty();
                        if !first {
                            l.push(' ');
                        }
                        l.push_str(&tcl::quote_element(it, first));
                    }
                    l
                };
                self.set_var(name, TVal::Str(new.clone()));
                val(TVal::Str(new))
            }
            "unset" => {
                for w in args {
                    let n = self.ws(w)?;
                    if !n.starts_with('-') {
                        self.unset_var(&n);
                    }
                }
                empty()
            }
            "foreach" if args.len() == 3 => {
                let names = tcl::parse_list(&self.ws(&args[0])?)?;
                let items = tcl::parse_list(&self.ws(&args[1])?)?;
                let body = self.ws(&args[2])?;
                if names.is_empty() {
                    return Err("foreach: no variables".into());
                }
                self.in_loop += 1;
                let r = self.foreach_body(&names, &items, &body);
                self.in_loop -= 1;
                r?;
                empty()
            }
            "for" if args.len() == 4 => {
                self.in_loop += 1;
                let r = self.for_loop(args);
                self.in_loop -= 1;
                r?;
                empty()
            }
            "while" if args.len() == 2 => {
                self.in_loop += 1;
                let r = self.while_loop(args);
                self.in_loop -= 1;
                r?;
                empty()
            }
            "if" => {
                let mut k = 0;
                loop {
                    let cond = self.ws(args.get(k).ok_or("if: missing condition")?)?;
                    k += 1;
                    if args.get(k).is_some_and(|w| w.text == "then") {
                        k += 1;
                    }
                    let body = args.get(k).ok_or("if: missing body")?;
                    k += 1;
                    if self.cond(&cond)? {
                        let b = self.ws(body)?;
                        return self.script(&b);
                    }
                    match args.get(k).map(|w| w.text.as_str()) {
                        None => return empty(),
                        Some("elseif") => k += 1,
                        Some("else") => {
                            let b = self.ws(args.get(k + 1).ok_or("if: missing else body")?)?;
                            return self.script(&b);
                        }
                        Some(_) => {
                            // `if c b1 b2`: an implicit else.
                            let b = self.ws(&args[k])?;
                            return self.script(&b);
                        }
                    }
                }
            }
            "expr" if !args.is_empty() => {
                let parts: Vec<String> =
                    args.iter().map(|w| self.ws(w)).collect::<Result<_, _>>()?;
                val(texpr::expr(&parts.join(" "), self)?)
            }
            "subst" if args.len() == 1 => {
                let t = self.ws(&args[0])?;
                val(TVal::Str(tcl::substitute(&t, self)?))
            }
            "sqlite3_mprintf_int" | "sqlite3_mprintf_str" | "sqlite3_mprintf_double"
                if args.len() >= 2 =>
            {
                // testfixture's mprintf wrappers, as SQL printf().
                let w: Vec<String> = args.iter().map(|w| self.ws(w)).collect::<Result<_, _>>()?;
                let (fmt, rest) = w.split_first().unwrap();
                if fmt.contains('\0') {
                    return Err("NUL in format".into());
                }
                let int32 = |s: &str| match texpr::to_number(s) {
                    Some(TVal::Int(i)) if i32::try_from(i).is_ok() => Ok(i.to_string()),
                    _ => Err(format!("mprintf: not an int: {s:?}")),
                };
                let mut sqlargs = Vec::new();
                match head.as_str() {
                    "sqlite3_mprintf_int" if rest.len() == 3 => {
                        for a in rest {
                            sqlargs.push(int32(a)?);
                        }
                    }
                    "sqlite3_mprintf_str" if (2..=3).contains(&rest.len()) => {
                        sqlargs.push(int32(&rest[0])?);
                        sqlargs.push(int32(&rest[1])?);
                        match rest.get(2) {
                            Some(s) if !s.contains('\0') => {
                                sqlargs.push(format!("'{}'", s.replace('\'', "''")))
                            }
                            Some(_) => return Err("NUL in string".into()),
                            None => sqlargs.push("NULL".into()),
                        }
                    }
                    "sqlite3_mprintf_double" if rest.len() == 3 => {
                        sqlargs.push(int32(&rest[0])?);
                        sqlargs.push(int32(&rest[1])?);
                        let d = match texpr::to_number(&rest[2]) {
                            Some(TVal::Int(i)) => i as f64,
                            Some(TVal::Dbl(d)) => d,
                            _ => return Err("mprintf: not a double".into()),
                        };
                        if !d.is_finite() {
                            return Err("mprintf: non-finite double".into());
                        }
                        sqlargs.push(format!("{d:?}"));
                    }
                    _ => return Err(format!("{head}: arguments")),
                }
                let sql = format!(
                    "SELECT printf('{}', {})",
                    fmt.replace('\'', "''"),
                    sqlargs.join(", ")
                );
                if self.static_only > 0 {
                    return Err("SQL in command substitution".into());
                }
                self.emit(Action::One(sql))?;
                Ok(R::Db)
            }
            "info" if args.len() == 2 && args[0].text == "exists" => {
                let n = self.ws(&args[1])?;
                val(TVal::Int(i64::from(self.lookup(&n).is_some())))
            }
            "ifcapable" => self.ifcapable(args),
            "foreach_detail_mode" | "foreach_tokenizer_mode" if args.len() == 2 => {
                self.fts5_modes(&head, args)
            }
            "do_execsql_test"
            | "do_catchsql_test"
            | "do_test"
            | "do_eqp_test"
            | "do_eqp_execsql_test"
            | "integrity_check" => {
                if self.strict() {
                    return Err("nested assertion".into());
                }
                if head == "integrity_check" && args.is_empty() {
                    return Err("integrity_check: no name".into());
                }
                self.assertion(&head, args);
                empty()
            }
            "proc" if args.len() == 3 => {
                let name = self.ws(&args[0])?;
                let params = tcl::parse_list(&self.ws(&args[1])?)?;
                let body = self.ws(&args[2])?;
                self.procs
                    .insert(name.trim_start_matches("::").to_string(), (params, body));
                empty()
            }
            "global" => {
                for w in args {
                    let n = self.ws(w)?;
                    if let Some(f) = self.frames.last_mut() {
                        f.linked.insert(n);
                    }
                }
                empty()
            }
            "uplevel" if !args.is_empty() => self.uplevel(args),
            "return" if !self.frames.is_empty() => {
                let v = match args {
                    [] => TVal::Str(String::new()),
                    [w] => self.w(w)?,
                    _ => return Err("return options".into()),
                };
                self.ret = Some(v.clone());
                val(v)
            }
            "source" | "puts" | "breakpoint" | "proc" | "sqlite3_shutdown" => empty(),
            "finish_test" | "return" => {
                if self.strict() {
                    return Err(format!("{head} in a body"));
                }
                self.stopped = true;
                empty()
            }
            "lsort"
                if args.len() == 1
                    && args[0].kind == WordKind::Bare
                    && args[0].text.starts_with('[')
                    && args[0].text.ends_with(']')
                    && self.static_only == 0 =>
            {
                // `lsort [execsql {SQL}]`
                let inner = &args[0].text[1..args[0].text.len() - 1];
                let ic = tcl::parse_script(inner)?;
                if ic.len() == 1 {
                    let h = self.ws(&ic[0][0])?;
                    if matches!(h.as_str(), "execsql" | "execsql2" | "db") {
                        match self.command(&ic[0])? {
                            R::Db => {
                                self.emit(Action::Sort)?;
                                return Ok(R::Db);
                            }
                            _ => return Err("lsort of non-SQL".into()),
                        }
                    }
                }
                let a = vec![self.ws(&args[0])?];
                val(builtin("lsort", &a).unwrap()?)
            }
            "execsql" | "catchsql" | "execsql2" => {
                let words: Vec<String> =
                    args.iter().map(|w| self.ws(w)).collect::<Result<_, _>>()?;
                let ok = match head.as_str() {
                    "execsql2" => words.len() == 1,
                    _ => words.len() == 1 || (words.len() == 2 && words[1] == "db"),
                };
                if !ok {
                    return Err(format!("{head}: other connection"));
                }
                let sql = words.into_iter().next().unwrap();
                self.emit_sql(
                    sql,
                    match head.as_str() {
                        "execsql" => Action::Exec,
                        "execsql2" => Action::Exec2,
                        _ => Action::Catch,
                    },
                )
            }
            "db" => self.db_command(args),
            "sqlite3" => {
                let words: Vec<String> =
                    args.iter().map(|w| self.ws(w)).collect::<Result<_, _>>()?;
                if words.first().map(String::as_str) != Some("db") {
                    return Err("sqlite3: other connection".into());
                }
                let a = match words.as_slice() {
                    [_, f] if is_test_db(f) => Action::Reopen,
                    [_, f] if f == ":memory:" => Action::Memory,
                    _ => {
                        // A connection the harness cannot model: nothing
                        // that follows is meaningful.
                        if !self.strict() {
                            self.stopped = true;
                        }
                        return Err("sqlite3: unsupported database".into());
                    }
                };
                self.emit(a)?;
                self.closed = false;
                Ok(R::Db)
            }
            "reset_db" if args.is_empty() => {
                self.emit(Action::Reset)?;
                self.closed = false;
                Ok(R::Db)
            }
            "forcedelete" | "delete_file" => {
                let words: Vec<String> =
                    args.iter().map(|w| self.ws(w)).collect::<Result<_, _>>()?;
                if words.iter().any(|w| is_test_db(w)) {
                    self.emit(Action::Delete)?;
                }
                empty()
            }
            "catch" if (1..=2).contains(&args.len()) => {
                // `catch {single SQL command} ?var?`: its result (the return
                // code) is unknown, but the SQL runs.
                let body = self.ws(&args[0])?;
                let bc = tcl::parse_script(&body)?;
                if let Some(v) = args.get(1) {
                    let v = self.ws(v)?;
                    self.unset_var(&v);
                }
                if bc.len() != 1 {
                    return Err("catch: several commands".into());
                }
                self.catching += 1;
                let r = self.command(&bc[0]);
                self.catching -= 1;
                r?;
                Ok(R::Unknown)
            }
            _ if self.procs.contains_key(head.as_str()) => {
                let site = head.starts_with("do_") && head.ends_with("_test") && !self.strict();
                let before = self.cases.len();
                let r = self.call_proc(&head, args);
                if site {
                    let why = if self.cases.len() > before {
                        None
                    } else {
                        Some(match &r {
                            Err(e) => format!("proc {head}: {e}"),
                            Ok(_) => format!("proc {head}: no case"),
                        })
                    };
                    self.note_site(&head, args, why.as_deref());
                }
                r
            }
            _ => {
                if builtin_name(&head) {
                    let words: Vec<String> =
                        args.iter().map(|w| self.ws(w)).collect::<Result<_, _>>()?;
                    if let Some(r) = builtin(&head, &words) {
                        return r.map(R::Val);
                    }
                }
                if head.starts_with("do_") && head.ends_with("_test") && !self.strict() {
                    self.note_site(&head, args, Some(&format!("command {head}")));
                }
                Err(format!("unknown command {head}"))
            }
        }
    }

    fn foreach_body(
        &mut self,
        names: &[String],
        items: &[String],
        body: &str,
    ) -> Result<(), String> {
        for chunk in items.chunks(names.len()) {
            self.tick()?;
            for (k, n) in names.iter().enumerate() {
                let v = chunk.get(k).cloned().unwrap_or_default();
                self.set_var(n.clone(), TVal::Str(v));
            }
            self.script(body)?;
            if self.stopped || self.ret.is_some() {
                break;
            }
        }
        Ok(())
    }

    /// Run a `for` init/next script (pure Tcl: no SQL).
    fn pure(&mut self, src: &str) -> Result<(), String> {
        self.static_only += 1;
        let r = self.script(src);
        self.static_only -= 1;
        r.map(|_| ())
    }

    fn for_loop(&mut self, args: &[Word]) -> Result<(), String> {
        let init = self.ws(&args[0])?;
        let cond = self.ws(&args[1])?;
        let next = self.ws(&args[2])?;
        let body = self.ws(&args[3])?;
        self.pure(&init)?;
        while self.cond(&cond)? {
            self.tick()?;
            self.script(&body)?;
            if self.stopped || self.ret.is_some() {
                break;
            }
            self.pure(&next)?;
        }
        Ok(())
    }

    fn while_loop(&mut self, args: &[Word]) -> Result<(), String> {
        let cond = self.ws(&args[0])?;
        let body = self.ws(&args[1])?;
        while self.cond(&cond)? {
            self.tick()?;
            self.script(&body)?;
            if self.stopped || self.ret.is_some() {
                break;
            }
        }
        Ok(())
    }

    fn db_command(&mut self, args: &[Word]) -> Result<R, String> {
        let sub = self.ws(args.first().ok_or("db: no subcommand")?)?;
        match (sub.as_str(), args.len()) {
            ("eval", 2) => {
                let sql = self.ws(&args[1])?;
                self.emit_sql(sql, Action::Exec)
            }
            ("one", 2) => {
                let sql = self.ws(&args[1])?;
                self.emit_sql(sql, Action::One)
            }
            ("changes" | "total_changes" | "last_insert_rowid", 1) => {
                self.emit_sql(format!("SELECT {sub}()"), Action::One)
            }
            ("close", 1) => {
                self.closed = true;
                Ok(R::Val(TVal::Str(String::new())))
            }
            ("nullvalue", 2) => {
                let n = self.ws(&args[1])?;
                if n.contains('\n') {
                    return Err("db nullvalue: newline".into());
                }
                self.emit(Action::NullValue(n))?;
                Ok(R::Db)
            }
            // Registrations the harness cannot replicate: later SQL using
            // them fails on both engines, and the oracle pass drops it.
            ("func" | "function" | "collate" | "cache" | "timeout" | "busy", _) => {
                Ok(R::Val(TVal::Str(String::new())))
            }
            _ => Err(format!("db {sub}")),
        }
    }

    /// Record an assertion site's outcome. Sites are counted once however
    /// often a loop runs them (unsupported = never extracted).
    fn note_site(&mut self, head: &str, args: &[Word], why: Option<&str>) {
        let mut key = head.to_string();
        for w in args {
            key.push('\u{1}');
            key.push_str(&w.text);
        }
        if let Some(why) = why
            && !self.sites.contains_key(&key)
        {
            let r: String = why.chars().take(56).collect();
            *self.stats.reasons.entry(r).or_default() += 1;
        }
        let ok = why.is_none();
        let e = self.sites.entry(key).or_insert(false);
        *e |= ok;
    }

    fn assertion(&mut self, head: &str, args: &[Word]) {
        let r = match head {
            "do_execsql_test" => self.do_execsql(args),
            "do_catchsql_test" => self.do_catchsql(args),
            "do_test" => self.do_test(args),
            "do_eqp_test" => self.do_eqp(args),
            "do_eqp_execsql_test" => self.do_eqp_execsql(args),
            _ => self.integrity(args),
        };
        let why = r.err().map(|e| format!("{head}: {e}"));
        self.note_site(head, args, why.as_deref());
    }

    fn ifcapable(&mut self, args: &[Word]) -> Result<R, String> {
        if args.len() < 2 {
            return Err("ifcapable: arguments".into());
        }
        let expr = self.ws(&args[0])?;
        let yes = eval_caps(&expr).ok_or("ifcapable: bad expression")?;
        let body = if yes {
            Some(&args[1])
        } else if args.len() >= 4 && args[2].text == "else" {
            Some(&args[3])
        } else {
            None
        };
        match body {
            Some(b) => {
                let src = self.ws(b)?;
                self.script(&src)
            }
            None => Ok(R::Val(TVal::Str(String::new()))),
        }
    }

    /// fts5_common.tcl: run the body once per detail mode / once with the
    /// default tokenizer (the origintext one is a test-only registration),
    /// each on a fresh database.
    fn fts5_modes(&mut self, head: &str, args: &[Word]) -> Result<R, String> {
        if self.strict() {
            return Err(format!("{head} in a body"));
        }
        let prefix = self.ws(&args[0])?;
        let body = self.ws(&args[1])?;
        let saved = self.prefix.clone();
        let modes: &[(&str, &str)] = if head == "foreach_detail_mode" {
            &[("full", "-full"), ("col", "-col"), ("none", "-none")]
        } else {
            &[("", "")]
        };
        for (mode, suffix) in modes {
            if self.stopped {
                break;
            }
            let script = if head == "foreach_detail_mode" {
                self.vars.insert("detail".into(), TVal::Str((*mode).into()));
                body.replace("%DETAIL%", mode)
            } else {
                body.replace("%TOKENIZER%", "")
            };
            let p = format!("{prefix}{suffix}");
            self.vars.insert("testprefix".into(), TVal::Str(p.clone()));
            self.prefix = Some(p);
            self.flush();
            self.pending.push(Action::Reset);
            self.flush();
            let _ = self.script(&script);
        }
        if head == "foreach_detail_mode" {
            self.vars.remove("detail");
        }
        if let Some(p) = &saved {
            self.vars.insert("testprefix".into(), TVal::Str(p.clone()));
        }
        self.prefix = saved;
        Ok(R::Val(TVal::Str(String::new())))
    }

    /// Parse an expectation word (`normalize` = `do_execsql_test`'s
    /// `[list {*}$result]`).
    fn expectation(&mut self, w: Option<&Word>, normalize: bool) -> Result<Expect, String> {
        let raw = match w {
            Some(w) => self.ws(w)?,
            None => String::new(),
        };
        let raw = if normalize {
            tcl::format_list(&tcl::parse_list(&raw)?)
        } else {
            raw
        };
        expect_of(raw)
    }

    fn integrity(&mut self, args: &[Word]) -> Result<(), String> {
        let name = self.ws(&args[0])?;
        if args.len() > 1 {
            return Err("integrity_check: extra arguments".into());
        }
        self.push_case(
            &name,
            vec![Action::Exec("PRAGMA integrity_check".into())],
            Expect::List("ok".into()),
        );
        Ok(())
    }

    fn do_execsql(&mut self, args: &[Word]) -> Result<(), String> {
        let mut args = args;
        if args.len() >= 2 && args[0].text == "-db" {
            if self.ws(&args[1])? != "db" {
                return Err("-db other connection".into());
            }
            args = &args[2..];
        }
        if !(2..=3).contains(&args.len()) {
            return Err("arguments".into());
        }
        let name = self.ws(&args[0])?;
        let sql = self.ws(&args[1])?;
        let expect = self.expectation(args.get(2), true)?;
        let acts = self.global_sql_actions(sql, Action::Exec)?;
        self.push_case(&name, acts, expect);
        Ok(())
    }

    fn do_catchsql(&mut self, args: &[Word]) -> Result<(), String> {
        if args.len() != 3 {
            return Err("arguments".into());
        }
        let name = self.ws(&args[0])?;
        let sql = self.ws(&args[1])?;
        let expect = self.expectation(args.get(2), false)?;
        let acts = self.global_sql_actions(sql, Action::Catch)?;
        self.push_case(&name, acts, expect);
        Ok(())
    }

    /// `do_eqp_test NAME SQL RES`: a `QUERY PLAN` tree compared as a list, or
    /// a fragment globbed against the plain `EXPLAIN QUERY PLAN` rows.
    fn eqp_case(&mut self, name: &str, sql: String, res: &str) -> Result<(), String> {
        let tree = {
            let t = res.trim_start_matches([' ', '\t', '\n', '\r']);
            t.len() < res.len() && t.starts_with("QUERY PLAN\n")
        };
        if tree {
            if !sql_params(&sql)?.is_empty() {
                // query_plan_graph's `db eval` runs inside a proc: the
                // test's variables are not visible to it.
                return Err("eqp with parameters".into());
            }
            let exp = tcl::format_list(&tcl::parse_list(res)?);
            self.push_case(name, vec![Action::Eqp(sql)], Expect::List(exp));
            return Ok(());
        }
        let res = if res.starts_with('/') {
            res.to_string()
        } else {
            format!("/*{res}*/")
        };
        let raw = tcl::format_list(&tcl::parse_list(&res)?);
        let expect = expect_of(raw)?;
        let acts = self.global_sql_actions(format!("EXPLAIN QUERY PLAN {sql}"), Action::Exec)?;
        self.push_case(name, acts, expect);
        Ok(())
    }

    fn do_eqp(&mut self, args: &[Word]) -> Result<(), String> {
        if args.len() != 3 {
            return Err("arguments".into());
        }
        let name = self.ws(&args[0])?;
        let sql = self.ws(&args[1])?;
        let res = self.ws(&args[2])?;
        self.eqp_case(&name, sql, &res)
    }

    fn do_eqp_execsql(&mut self, args: &[Word]) -> Result<(), String> {
        if args.len() != 4 {
            return Err("arguments".into());
        }
        let name = self.ws(&args[0])?;
        let sql = self.ws(&args[1])?;
        let res1 = self.ws(&args[2])?;
        let t = res1.trim_start_matches([' ', '\t', '\n', '\r']);
        if t.len() < res1.len() && t.starts_with("QUERY PLAN\n") {
            self.eqp_case(&format!("{name}a"), sql.clone(), &res1)?;
        }
        let expect = self.expectation(Some(&args[3]), true)?;
        let acts = self.global_sql_actions(sql, Action::Exec)?;
        self.push_case(&format!("{name}b"), acts, expect);
        Ok(())
    }

    fn do_test(&mut self, args: &[Word]) -> Result<(), String> {
        if args.len() != 3 {
            return Err("arguments".into());
        }
        let name = self.ws(&args[0])?;
        let body = self.ws(&args[1])?;
        let saved_body = self.body.replace(Vec::new());
        let saved_closed = std::mem::replace(&mut self.closed, false);
        // `do_test` runs its body with `uplevel #0`.
        let saved_frames = std::mem::take(&mut self.frames);
        let r = self.script(&body);
        self.frames = saved_frames;
        let acts = std::mem::replace(&mut self.body, saved_body).unwrap_or_default();
        let closed = std::mem::replace(&mut self.closed, saved_closed);
        let r = r?;
        if std::env::var_os("TCL_SLICE_DEBUG").is_some() && !matches!(r, R::Db) {
            eprintln!(
                "do_test {name}: result not from SQL: {}",
                body.trim().lines().next().unwrap_or("")
            );
        }
        if closed {
            return Err("body leaves the database closed".into());
        }
        if !matches!(r, R::Db) {
            return Err("result is not from SQL".into());
        }
        if !matches!(
            acts.last(),
            Some(
                Action::Exec(_)
                    | Action::Exec2(_)
                    | Action::Catch(_)
                    | Action::Catch2(_)
                    | Action::Sort
                    | Action::One(_)
                    | Action::Eqp(_)
            )
        ) {
            return Err("result is not from SQL".into());
        }
        let expect = self.expectation(Some(&args[2]), false)?;
        self.push_case(&name, acts, expect);
        Ok(())
    }
}

fn builtin_name(h: &str) -> bool {
    matches!(
        h,
        "list"
            | "llength"
            | "lindex"
            | "lrange"
            | "lreverse"
            | "concat"
            | "join"
            | "lsort"
            | "format"
            | "string"
    )
}

/// An expectation string as an [`Expect`]: `*glob*`, `/*glob*/`, or a list.
fn expect_of(raw: String) -> Result<Expect, String> {
    // do_test: `^[~#]?/.*/$` is a pattern; `#/…/` a numeric range (not
    // evaluated), `~/…/` negated; one starting with `*` is a glob, else a
    // regexp with `#` standing for a number.
    let (prefix, s) = match raw.as_bytes().first() {
        Some(b'~') => (Some('~'), &raw[1..]),
        Some(b'#') => (Some('#'), &raw[1..]),
        _ => (None, raw.as_str()),
    };
    if s.len() >= 2 && s.starts_with('/') && s.ends_with('/') {
        let re = &s[1..s.len() - 1];
        if prefix == Some('#') {
            return Err("numeric-range expectation".into());
        }
        if re.starts_with('*') {
            if prefix.is_some() {
                return Err("negated glob expectation".into());
            }
            return Ok(Expect::Glob(re.to_string()));
        }
        let re = re.replace('#', "[-0-9.]+");
        super::regex::Regex::new(&re)?;
        return Ok(if prefix.is_some() {
            Expect::NotRegex(re)
        } else {
            Expect::Regex(re)
        });
    }
    if raw.len() >= 2 && raw.starts_with('*') && raw.ends_with('*') {
        return Ok(Expect::Glob(raw));
    }
    if raw.starts_with("~*") && raw.ends_with('*') {
        return Err("negated glob expectation".into());
    }
    tcl::parse_list(&raw)?;
    Ok(Expect::List(raw))
}

/// Evaluate an `ifcapable` expression (`a&&!b||(c)`), `None` if malformed.
pub fn eval_caps(expr: &str) -> Option<bool> {
    let toks: Vec<String> = {
        let mut v = Vec::new();
        let b = expr.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            if c.is_ascii_whitespace() {
                i += 1;
            } else if c.is_ascii_alphanumeric() || c == b'_' {
                let s = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                v.push(expr[s..i].to_string());
            } else if (c == b'&' || c == b'|') && b.get(i + 1) == Some(&c) {
                v.push(expr[i..i + 2].to_string());
                i += 2;
            } else if matches!(c, b'!' | b'(' | b')') {
                v.push((c as char).to_string());
                i += 1;
            } else {
                return None;
            }
        }
        v
    };
    fn or(t: &[String], i: &mut usize) -> Option<bool> {
        let mut v = and(t, i)?;
        while t.get(*i).map(String::as_str) == Some("||") {
            *i += 1;
            v |= and(t, i)?;
        }
        Some(v)
    }
    fn and(t: &[String], i: &mut usize) -> Option<bool> {
        let mut v = not(t, i)?;
        while t.get(*i).map(String::as_str) == Some("&&") {
            *i += 1;
            v &= not(t, i)?;
        }
        Some(v)
    }
    fn not(t: &[String], i: &mut usize) -> Option<bool> {
        match t.get(*i)?.as_str() {
            "!" => {
                *i += 1;
                Some(!not(t, i)?)
            }
            "(" => {
                *i += 1;
                let v = or(t, i)?;
                if t.get(*i)?.as_str() != ")" {
                    return None;
                }
                *i += 1;
                Some(v)
            }
            name => {
                *i += 1;
                Some(!MISSING_CAPS.contains(&name))
            }
        }
    }
    let mut i = 0;
    let v = or(&toks, &mut i)?;
    (i == toks.len()).then_some(v)
}
