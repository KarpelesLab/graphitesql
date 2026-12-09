//! Turn a SQLite `.test` script into [`Case`]s without a Tcl interpreter.
//!
//! Recognized: `do_execsql_test`, `do_catchsql_test`, `do_test` whose body is
//! a sequence of `execsql`/`catchsql`/`db eval` (plus the
//! `set v [catch {execsql …} msg]; lappend v $msg` idiom and simple
//! close/reopen), `integrity_check`, top-level `execsql`/`catchsql`/`db eval`
//! setup, `ifcapable` (resolved against the oracle build's options), literal
//! `set`, `reset_db`, `db close` + `sqlite3 db test.db`, `forcedelete`.
//! Everything else is skipped: both engines see the same skipped stream, and
//! the oracle pass weeds out any case the skipping invalidated.

use super::model::{Action, Case, Expect, Status};
use super::tcl::{self, Command, WordKind, word_value};
use std::collections::HashMap;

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
    /// `do_*` assertions seen (recognized or not).
    pub assertions: usize,
    /// Assertions skipped as unsupported.
    pub unsupported: usize,
}

struct Extractor {
    vars: HashMap<String, String>,
    prefix: Option<String>,
    cases: Vec<Case>,
    stats: ExtractStats,
    stopped: bool,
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
    };
    x.vars.insert("testdir".into(), "test".into());
    x.script(script);
    (x.cases, x.stats)
}

fn is_test_db(f: &str) -> bool {
    matches!(f, "test.db" | "./test.db")
}

/// The SQL of a `db eval`/`execsql` argument list, or `None` when it binds
/// Tcl variables or targets another connection.
fn sql_ok(sql: &str) -> bool {
    // Tcl variables are bound by `db eval` as `$x`, `:x`, `@x`; skip any SQL
    // that names one outside a string literal.
    let b = sql.as_bytes();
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
                    return false;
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
            b'$' | b'@' => return false,
            b':' if b
                .get(i + 1)
                .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_') =>
            {
                return false;
            }
            _ => {}
        }
        i += 1;
    }
    // Other database files would be created relative to the process's
    // working directory (the crate root under `cargo test`): skip them.
    let lower = sql.to_ascii_lowercase();
    !(lower.contains("attach")
        || lower.contains("vacuum into")
        || lower.contains("readfile")
        || lower.contains("writefile"))
}

impl Extractor {
    fn val(&self, w: &tcl::Word) -> Result<String, String> {
        word_value(w, &self.vars)
    }

    fn script(&mut self, src: &str) {
        let cmds = match tcl::parse_script(src) {
            Ok(c) => c,
            Err(_) => {
                self.stopped = true;
                return;
            }
        };
        for c in &cmds {
            if self.stopped {
                return;
            }
            self.command(c);
        }
    }

    fn fix_name(&self, name: &str) -> String {
        match &self.prefix {
            Some(p) if name.starts_with(|c: char| c.is_ascii_digit()) => format!("{p}-{name}"),
            _ => name.to_string(),
        }
    }

    fn push(&mut self, name: String, actions: Vec<Action>, expect: Option<Expect>) {
        self.cases.push(Case {
            name,
            actions,
            expect,
            status: Status::Run,
        });
    }

    fn command(&mut self, c: &Command) {
        let Ok(head) = self.val(&c[0]) else {
            return;
        };
        let args = &c[1..];
        match head.as_str() {
            "set" if args.len() == 2 => {
                let Ok(name) = self.val(&args[0]) else { return };
                match self.val(&args[1]) {
                    Ok(v) => {
                        if name == "testprefix" {
                            self.prefix = Some(v.clone());
                        }
                        self.vars.insert(name, v);
                    }
                    Err(_) => {
                        self.vars.remove(&name);
                    }
                }
            }
            "source" | "puts" | "breakpoint" | "unset" | "proc" | "sqlite3_shutdown" => {}
            "finish_test" | "return" => self.stopped = true,
            "ifcapable" => self.ifcapable(args),
            // fts5_common.tcl: run the body once per detail mode / once with
            // the default tokenizer (the origintext one is a test-only
            // registration), each on a fresh database.
            "foreach_detail_mode" | "foreach_tokenizer_mode" if args.len() == 2 => {
                let (Ok(prefix), Ok(body)) = (self.val(&args[0]), self.val(&args[1])) else {
                    return;
                };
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
                        self.vars.insert("detail".into(), (*mode).into());
                        body.replace("%DETAIL%", mode)
                    } else {
                        body.replace("%TOKENIZER%", "")
                    };
                    let p = format!("{prefix}{suffix}");
                    self.vars.insert("testprefix".into(), p.clone());
                    self.prefix = Some(p);
                    self.push(String::new(), vec![Action::Reset], None);
                    self.script(&script);
                }
                if head == "foreach_detail_mode" {
                    self.vars.remove("detail");
                }
                if let Some(p) = &saved {
                    self.vars.insert("testprefix".into(), p.clone());
                }
                self.prefix = saved;
            }
            "do_execsql_test" => self.do_execsql(args),
            "do_catchsql_test" => self.do_catchsql(args),
            "do_test" => self.do_test(args),
            "integrity_check" if !args.is_empty() => {
                self.stats.assertions += 1;
                let Ok(name) = self.val(&args[0]) else {
                    self.stats.unsupported += 1;
                    return;
                };
                if args.len() > 1 {
                    self.stats.unsupported += 1;
                    return;
                }
                let name = self.fix_name(&name);
                self.push(
                    name,
                    vec![Action::Exec("PRAGMA integrity_check".into())],
                    Some(Expect::List("ok".into())),
                );
            }
            "do_eqp_test"
            | "do_eqp_execsql_test"
            | "do_timed_execsql_test"
            | "do_select_tests"
            | "do_faultsim_test" => {
                self.stats.assertions += 1;
                self.stats.unsupported += 1;
            }
            "execsql" | "catchsql" | "db" | "sqlite3" | "reset_db" | "forcedelete"
            | "delete_file" => {
                if head == "db" && args.len() == 1 && args[0].text == "close" {
                    // Paired with a following `sqlite3 db test.db`.
                    return;
                }
                if let Some(actions) = self.actions_of(std::slice::from_ref(c)) {
                    self.push(String::new(), actions, None);
                } else if head == "sqlite3" && args.first().is_some_and(|w| w.text == "db") {
                    // A connection the harness cannot model: nothing that
                    // follows is meaningful.
                    self.stopped = true;
                }
            }
            _ => {
                if head.starts_with("do_") && head.ends_with("_test") {
                    self.stats.assertions += 1;
                    self.stats.unsupported += 1;
                }
            }
        }
    }

    fn ifcapable(&mut self, args: &[tcl::Word]) {
        if args.len() < 2 {
            return;
        }
        let Ok(expr) = self.val(&args[0]) else { return };
        let Some(yes) = eval_caps(&expr) else { return };
        let body = if yes {
            Some(&args[1])
        } else if args.len() >= 4 && args[2].text == "else" {
            Some(&args[3])
        } else {
            None
        };
        if let Some(b) = body
            && let Ok(src) = self.val(b)
        {
            self.script(&src);
        }
    }

    /// Parse an expectation word (`normalize` = `do_execsql_test`'s
    /// `[list {*}$result]`).
    fn expectation(&self, w: Option<&tcl::Word>, normalize: bool) -> Option<Expect> {
        let raw = match w {
            Some(w) => self.val(w).ok()?,
            None => String::new(),
        };
        let raw = if normalize {
            tcl::format_list(&tcl::parse_list(&raw).ok()?)
        } else {
            raw
        };
        let bytes = raw.as_bytes();
        // `/regexp/`, `~/…/`, `#/…/`: not evaluated.
        if bytes.len() >= 2 && raw.ends_with('/') {
            let s = raw.trim_start_matches(['~', '#']);
            if s.starts_with('/') && s.len() >= 2 {
                return None;
            }
        }
        if raw.len() >= 2 && raw.starts_with('*') && raw.ends_with('*') {
            return Some(Expect::Glob(raw));
        }
        if raw.starts_with("~*") && raw.ends_with('*') {
            return None;
        }
        tcl::parse_list(&raw).ok()?;
        Some(Expect::List(raw))
    }

    fn do_execsql(&mut self, args: &[tcl::Word]) {
        self.stats.assertions += 1;
        let mut args = args;
        if args.len() >= 2 && args[0].text == "-db" {
            if args[1].text != "db" {
                self.stats.unsupported += 1;
                return;
            }
            args = &args[2..];
        }
        if !(2..=3).contains(&args.len()) {
            self.stats.unsupported += 1;
            return;
        }
        let (Ok(name), Ok(sql)) = (self.val(&args[0]), self.val(&args[1])) else {
            self.stats.unsupported += 1;
            return;
        };
        if !sql_ok(&sql) {
            self.stats.unsupported += 1;
            return;
        }
        let expect = self.expectation(args.get(2), true);
        if expect.is_none() {
            self.stats.unsupported += 1;
        }
        let name = self.fix_name(&name);
        self.push(name, vec![Action::Exec(sql)], expect);
    }

    fn do_catchsql(&mut self, args: &[tcl::Word]) {
        self.stats.assertions += 1;
        if args.len() != 3 {
            self.stats.unsupported += 1;
            return;
        }
        let (Ok(name), Ok(sql)) = (self.val(&args[0]), self.val(&args[1])) else {
            self.stats.unsupported += 1;
            return;
        };
        if !sql_ok(&sql) {
            self.stats.unsupported += 1;
            return;
        }
        let expect = self.expectation(args.get(2), false);
        if expect.is_none() {
            self.stats.unsupported += 1;
        }
        let name = self.fix_name(&name);
        self.push(name, vec![Action::Catch(sql)], expect);
    }

    fn do_test(&mut self, args: &[tcl::Word]) {
        self.stats.assertions += 1;
        if args.len() != 3 {
            self.stats.unsupported += 1;
            return;
        }
        let (Ok(name), Ok(body)) = (self.val(&args[0]), self.val(&args[1])) else {
            self.stats.unsupported += 1;
            return;
        };
        let Ok(cmds) = tcl::parse_script(&body) else {
            self.stats.unsupported += 1;
            return;
        };
        let Some(actions) = self.actions_of(&cmds) else {
            self.stats.unsupported += 1;
            if std::env::var_os("TCL_SLICE_DEBUG").is_some() {
                eprintln!(
                    "unsupported do_test {name}: {}",
                    body.trim().lines().next().unwrap_or("")
                );
            }
            return;
        };
        if !matches!(
            actions.last(),
            Some(
                Action::Exec(_)
                    | Action::Exec2(_)
                    | Action::Catch(_)
                    | Action::Catch2(_)
                    | Action::Sort
            )
        ) {
            self.stats.unsupported += 1;
            return;
        }
        let expect = self.expectation(Some(&args[2]), false);
        if expect.is_none() {
            self.stats.unsupported += 1;
        }
        let name = self.fix_name(&name);
        self.push(name, actions, expect);
    }

    /// The actions of a body made only of recognized commands.
    fn actions_of(&self, cmds: &[Command]) -> Option<Vec<Action>> {
        let mut out = Vec::new();
        let mut closed = false;
        let mut i = 0;
        while i < cmds.len() {
            let c = &cmds[i];
            let head = self.val(&c[0]).ok()?;
            if head == "set"
                && c.len() == 3
                && c[2].kind == WordKind::Bare
                && c[2].text.starts_with('[')
            {
                // set V [catch {execsql {SQL}} M] ; lappend V $M
                let w = &c[2].text;
                let inner = w.strip_prefix('[')?.strip_suffix(']')?;
                let ic = tcl::parse_script(inner).ok()?;
                if ic.len() != 1 || ic[0].len() != 3 || ic[0][0].text != "catch" {
                    return None;
                }
                let v = &c[1].text;
                let m = self.val(&ic[0][2]).ok()?;
                let next = cmds.get(i + 1)?;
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
                let body = self.val(&ic[0][1]).ok()?;
                let bc = tcl::parse_script(&body).ok()?;
                let acts = self.actions_of(&bc)?;
                match acts.as_slice() {
                    [Action::Exec(sql)] => out.push(Action::Catch(sql.clone())),
                    [Action::Exec2(sql)] => out.push(Action::Catch2(sql.clone())),
                    _ => return None,
                }
                if sorted {
                    out.push(Action::Sort);
                }
                i += 2;
                continue;
            }
            if head == "lsort" && c.len() == 2 && c[1].kind == WordKind::Bare {
                // lsort [execsql {SQL}]
                let inner = c[1].text.strip_prefix('[')?.strip_suffix(']')?;
                let ic = tcl::parse_script(inner).ok()?;
                let acts = self.actions_of(&ic)?;
                let [a @ (Action::Exec(_) | Action::Exec2(_))] = acts.as_slice() else {
                    return None;
                };
                out.push(a.clone());
                out.push(Action::Sort);
                i += 1;
                continue;
            }
            let words: Vec<String> = c[1..]
                .iter()
                .map(|w| self.val(w))
                .collect::<Result<_, _>>()
                .ok()?;
            match head.as_str() {
                "execsql2" if words.len() == 1 => {
                    if !sql_ok(&words[0]) {
                        return None;
                    }
                    out.push(Action::Exec2(words[0].clone()));
                }
                "execsql" | "catchsql" => {
                    if words.is_empty() || words.len() > 2 || (words.len() == 2 && words[1] != "db")
                    {
                        return None;
                    }
                    if !sql_ok(&words[0]) {
                        return None;
                    }
                    out.push(if head == "execsql" {
                        Action::Exec(words[0].clone())
                    } else {
                        Action::Catch(words[0].clone())
                    });
                }
                "db" => match words.first().map(String::as_str) {
                    Some("eval") if words.len() == 2 => {
                        if !sql_ok(&words[1]) {
                            return None;
                        }
                        out.push(Action::Exec(words[1].clone()));
                    }
                    Some("close") if words.len() == 1 => closed = true,
                    Some("nullvalue") if words.len() == 2 && !words[1].contains('\n') => {
                        out.push(Action::NullValue(words[1].clone()));
                    }
                    _ => return None,
                },
                "sqlite3" if words.len() == 2 && words[0] == "db" => {
                    if is_test_db(&words[1]) {
                        out.push(Action::Reopen);
                    } else if words[1] == ":memory:" {
                        out.push(Action::Memory);
                    } else {
                        return None;
                    }
                    closed = false;
                }
                "reset_db" if words.is_empty() => {
                    out.push(Action::Reset);
                    closed = false;
                }
                "forcedelete" | "delete_file" => {
                    if words.iter().any(|w| is_test_db(w)) {
                        out.push(Action::Delete);
                    }
                }
                _ => return None,
            }
            i += 1;
        }
        if closed {
            return None;
        }
        Some(out)
    }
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
