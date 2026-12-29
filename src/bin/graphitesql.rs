//! `graphitesql` — an interactive shell over the graphitesql engine, modeled on
//! the `sqlite3` command-line tool (version 3.55).
//!
//! Usage:
//!
//! ```text
//! graphitesql [OPTIONS] [FILE] [SQL|.CMD|SCRIPT.sql ...]
//! ```
//!
//! Input lines ending a complete statement (per `sqlite3_incomplete()`) run as
//! one group; lines starting with `.` are dot-commands. Every query result is
//! rendered by a port of SQLite's Query Result Formatter (`qrf`), configured by
//! `.mode` and friends exactly as in the C shell, so output matches `sqlite3`
//! byte-for-byte.

#[path = "graphitesql/qrf.rs"]
mod qrf;

use graphitesql::{Connection, QueryResult, Value};
use std::cell::RefCell;
use std::fs::File;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};

// --- Output capture (`cli_output_capture`) ----------------------------------
//
// Between `.testcase` and `.check`, everything the shell writes to stdout or
// stderr is captured instead of printed. All console output in this program
// goes through `cli_stdout`/`cli_stderr` (the `println!`/`eprintln!` family is
// shadowed below) so that capture works uniformly.

thread_local! {
    static CAPTURE: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

/// Append to the capture buffer if active; returns whether it was captured.
fn capture(b: &[u8]) -> bool {
    CAPTURE.with(|c| match c.borrow_mut().as_mut() {
        Some(v) => {
            v.extend_from_slice(b);
            true
        }
        None => false,
    })
}

thread_local! {
    /// Standard output's buffer: like C stdio, stdout is fully buffered
    /// when it is not a terminal (and line-buffered when it is), while
    /// stderr is not buffered. The shell flushes it where `shell.c` calls
    /// `fflush` (before each input line, `.echo`, at exit), so output and
    /// errors interleave as they do with `sqlite3` when both go to the same
    /// file or pipe.
    static OUTBUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// The stdio block size of a non-terminal stdout (`st_blksize` of a pipe or
/// regular file).
const STDOUT_BLOCK: usize = 4096;

fn stdout_is_tty() -> bool {
    static TTY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TTY.get_or_init(|| io::stdout().is_terminal())
}

/// Write to standard output through the stdio-like buffer (no capture).
fn cli_stdout_raw(b: &[u8]) {
    if stdout_is_tty() {
        let mut o = io::stdout().lock();
        let _ = o.write_all(b);
        let _ = o.flush();
        return;
    }
    OUTBUF.with(|ob| {
        let mut ob = ob.borrow_mut();
        ob.extend_from_slice(b);
        if ob.len() >= STDOUT_BLOCK {
            // A full buffer is written out in whole blocks.
            let n = ob.len() / STDOUT_BLOCK * STDOUT_BLOCK;
            let mut o = io::stdout().lock();
            let _ = o.write_all(&ob[..n]);
            let _ = o.flush();
            ob.drain(..n);
        }
    });
}

/// `fflush(stdout)`.
fn cli_stdout_flush() {
    OUTBUF.with(|ob| {
        let mut ob = ob.borrow_mut();
        let mut o = io::stdout().lock();
        if !ob.is_empty() {
            let _ = o.write_all(&ob);
            ob.clear();
        }
        let _ = o.flush();
    });
}

/// `exit(rc)`: stdio flushes standard output on the way out.
fn cli_exit(code: i32) -> ! {
    cli_stdout_flush();
    std::process::exit(code)
}

fn cli_stdout(b: &[u8]) {
    if !capture(b) {
        cli_stdout_raw(b);
    }
}

fn cli_stderr(b: &[u8]) {
    if !capture(b) {
        let _ = io::stderr().write_all(b);
    }
}

macro_rules! println {
    () => { $crate::cli_stdout(b"\n") };
    ($($t:tt)*) => { $crate::cli_stdout(format!("{}\n", format_args!($($t)*)).as_bytes()) };
}
macro_rules! eprintln {
    () => { $crate::cli_stderr(b"\n") };
    ($($t:tt)*) => { $crate::cli_stderr(format!("{}\n", format_args!($($t)*)).as_bytes()) };
}

#[path = "graphitesql/archive.rs"]
mod archive;
#[path = "graphitesql/cmds.rs"]
mod cmds;
#[path = "graphitesql/ext.rs"]
mod ext;
#[path = "graphitesql/funcs.rs"]
mod funcs;
#[path = "graphitesql/help.rs"]
mod help;
#[path = "graphitesql/hooks.rs"]
mod hooks;
#[path = "graphitesql/recover.rs"]
mod recover;
#[path = "graphitesql/shellfuncs.rs"]
mod shellfuncs;
#[path = "graphitesql/zipfuncs.rs"]
mod zipfuncs;

// --- Display modes (`aModeInfo`) ---------------------------------------------

const MODE_ASCII: u8 = 0;
const MODE_BOX: u8 = 1;
const MODE_COLUMN: u8 = 3;
const MODE_CSV: u8 = 5;
const MODE_HTML: u8 = 6;
const MODE_INSERT: u8 = 7;
const MODE_JSON: u8 = 10;
const MODE_LINE: u8 = 11;
const MODE_LIST: u8 = 12;
const MODE_MARKDOWN: u8 = 13;
const MODE_PSQL: u8 = 15;
const MODE_QBOX: u8 = 16;
const MODE_QUOTE: u8 = 17;
const MODE_SPLIT: u8 = 18;
const MODE_TABLE: u8 = 19;
const MODE_TABS: u8 = 20;
const MODE_BATCH: u8 = 50;
const MODE_TTY: u8 = 51;
const MODE_USER: u8 = 75;
const MODE_N_USER: usize = 25;

const MFLG_ECHO: u8 = 0x01;
const MFLG_HDR: u8 = 0x04;

const DFLT_CHAR_LIMIT: i32 = 300;
const DFLT_LINE_LIMIT: i32 = 5;
const DFLT_TITLE_LIMIT: i32 = 20;
const DFLT_MULTI_INSERT: u32 = 3000;

/// `aModeStr`: separator / NULL strings referenced by index from the table.
const MODE_STR: [Option<&str>; 14] = [
    None,
    Some("\n"),
    Some("|"),
    Some(" "),
    Some(","),
    Some("\r\n"),
    Some("\x1e"),
    Some("\x1f"),
    Some("\t"),
    Some(""),
    Some("NULL"),
    Some("null"),
    Some("\"\""),
    Some(": "),
];

/// One row of `aModeInfo`.
struct ModeInfo {
    name: &'static str,
    csep: u8,
    rsep: u8,
    null: u8,
    text: u8,
    hdr: u8,
    blob: u8,
    b_hdr: u8,
    style: u8,
    cx: u8,
    flg: u8,
}

macro_rules! mi {
    ($n:expr, $c:expr, $r:expr, $nl:expr, $t:expr, $h:expr, $b:expr, $bh:expr, $s:expr, $cx:expr, $f:expr) => {
        ModeInfo {
            name: $n,
            csep: $c,
            rsep: $r,
            null: $nl,
            text: $t,
            hdr: $h,
            blob: $b,
            b_hdr: $bh,
            style: $s,
            cx: $cx,
            flg: $f,
        }
    };
}

const MODE_INFO: [ModeInfo; 23] = [
    mi!("ascii", 7, 6, 9, 1, 1, 0, 1, 12, 0, 0),
    mi!("box", 0, 0, 9, 1, 1, 0, 3, 1, 2, 0),
    mi!("c", 4, 1, 10, 5, 5, 4, 1, 12, 0, 0),
    mi!("column", 0, 0, 9, 1, 1, 0, 3, 2, 2, 0),
    mi!("count", 0, 0, 0, 0, 0, 0, 0, 3, 0, 0),
    mi!("csv", 4, 5, 9, 3, 3, 0, 1, 12, 0, 0),
    mi!("html", 0, 0, 11, 4, 4, 0, 3, 7, 0, 0),
    mi!("insert", 0, 0, 10, 2, 2, 0, 1, 8, 0, 0),
    mi!("jatom", 4, 1, 11, 6, 6, 0, 1, 12, 0, 0),
    mi!("jobject", 0, 1, 11, 6, 6, 0, 0, 10, 0, 0),
    mi!("json", 0, 0, 11, 6, 6, 0, 0, 9, 0, 0),
    mi!("line", 13, 1, 9, 1, 1, 0, 0, 11, 1, 0),
    mi!("list", 2, 1, 9, 1, 1, 0, 1, 12, 0, 0),
    mi!("markdown", 0, 0, 9, 1, 1, 0, 3, 13, 2, 0),
    mi!("off", 0, 0, 0, 0, 0, 0, 0, 14, 0, 0),
    mi!("psql", 0, 0, 9, 1, 1, 0, 3, 19, 2, 5),
    mi!("qbox", 0, 0, 10, 2, 1, 0, 3, 1, 2, 0),
    mi!("quote", 4, 1, 10, 2, 2, 0, 1, 12, 0, 0),
    mi!("split", 0, 0, 9, 1, 1, 0, 1, 2, 2, 2),
    mi!("table", 0, 0, 9, 1, 1, 0, 3, 19, 2, 0),
    mi!("tabs", 8, 1, 9, 3, 3, 0, 1, 12, 0, 0),
    mi!("tcl", 3, 1, 12, 5, 5, 4, 1, 12, 0, 0),
    mi!("www", 0, 0, 11, 4, 4, 0, 3, 7, 0, 0),
];

const ESC_NAMES: [&str; 4] = ["auto", "off", "ascii", "symbol"];
const QUOTE_NAMES: [&str; 8] = ["off", "off", "sql", "csv", "html", "tcl", "json", "relaxed"];

/// All the parameters that determine how query results render (`Mode`).
#[derive(Clone, Default)]
struct ModeState {
    auto_explain: bool,
    /// `.eqp` level (`AUTOEQP_*`).
    auto_eqp: u8,
    auto_screen_width: bool,
    m_flags: u8,
    e_mode: u8,
    spec: qrf::Spec,
}

impl ModeState {
    /// `modeFree`: reset everything except `autoExplain`.
    fn reset(&mut self) {
        let ae = self.auto_explain;
        *self = ModeState::default();
        self.auto_explain = ae;
    }
}

/// `pickStr`: the index of `arg` among `choices`, or an error message listing
/// them (`should be a, b, or c`).
fn pick_str(arg: &str, choices: &[&str]) -> Result<usize, String> {
    if let Some(i) = choices.iter().position(|c| *c == arg) {
        return Ok(i);
    }
    let mut msg = String::from("should be");
    let n = choices.len();
    for (i, c) in choices.iter().enumerate() {
        if i + 1 == n && n > 1 {
            msg.push_str(", or");
        } else if i > 0 {
            msg.push(',');
        }
        msg.push(' ');
        msg.push_str(c);
    }
    Err(msg)
}

/// `optionMatch`: `-opt` or `--opt`.
fn option_match(z: &str, opt: &str) -> bool {
    let Some(z) = z.strip_prefix('-') else {
        return false;
    };
    z.strip_prefix('-').unwrap_or(z) == opt
}

/// `integerValue`: decimal/hex integer with an optional KiB/MB/... suffix.
fn integer_value(z: &str) -> i64 {
    let mut s = z.as_bytes();
    let mut neg = false;
    if let Some(r) = s.strip_prefix(b"-") {
        neg = true;
        s = r;
    } else if let Some(r) = s.strip_prefix(b"+") {
        s = r;
    }
    let mut v: u64 = 0;
    let mut i = 0;
    let mut overflow = false;
    if s.starts_with(b"0x") {
        i = 2;
        while i < s.len() && s[i].is_ascii_hexdigit() {
            if v > 0x0fff_ffff_ffff_ffff {
                overflow = true;
                break;
            }
            v = (v << 4) + (s[i] as char).to_digit(16).unwrap() as u64;
            i += 1;
        }
    } else {
        while i < s.len() && s[i].is_ascii_digit() {
            if v >= 922337203685477580 && (v > 922337203685477580 || s[i] >= b'8') {
                overflow = true;
                break;
            }
            v = v * 10 + (s[i] - b'0') as u64;
            i += 1;
        }
    }
    if overflow {
        return if neg { i64::MIN } else { i64::MAX };
    }
    let rest = std::str::from_utf8(&s[i..]).unwrap_or("");
    const MULT: [(&str, u64); 9] = [
        ("KiB", 1024),
        ("MiB", 1024 * 1024),
        ("GiB", 1024 * 1024 * 1024),
        ("KB", 1000),
        ("MB", 1_000_000),
        ("GB", 1_000_000_000),
        ("K", 1000),
        ("M", 1_000_000),
        ("G", 1_000_000_000),
    ];
    for (suf, m) in MULT {
        if rest.eq_ignore_ascii_case(suf) {
            if u64::MAX / m < v || v * m > i64::MAX as u64 {
                return if neg { i64::MIN } else { i64::MAX };
            }
            v *= m;
            break;
        }
    }
    if v > i64::MAX as u64 {
        return if neg { i64::MIN } else { i64::MAX };
    }
    if neg { -(v as i64) } else { v as i64 }
}

/// `booleanValue`.
fn boolean_value(z: &str) -> bool {
    let b = z.as_bytes();
    let i = if b.starts_with(b"0x") {
        2 + b[2..].iter().take_while(|c| c.is_ascii_hexdigit()).count()
    } else {
        b.iter().take_while(|c| c.is_ascii_digit()).count()
    };
    if i > 0 && i == b.len() {
        return (integer_value(z) & 0xffff_ffff) != 0;
    }
    if z.eq_ignore_ascii_case("on") || z.eq_ignore_ascii_case("yes") {
        return true;
    }
    if z.eq_ignore_ascii_case("off") || z.eq_ignore_ascii_case("no") {
        return false;
    }
    eprintln!("ERROR: Not a boolean value: \"{z}\". Assuming \"no\".");
    false
}

/// SQLite's `%r` ordinal: `1st`, `2nd`, `3rd`, `4th`, `11th`, `21st`, ...
fn ordinal(n: i64) -> String {
    let suffix = if (n % 100) / 10 == 1 {
        "th"
    } else {
        match n % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        }
    };
    format!("{n}{suffix}")
}

/// `quoteChar`: whether an identifier needs double quotes.
fn needs_quote(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() || !(b[0].is_ascii_alphabetic() || b[0] == b'_') {
        return true;
    }
    if !b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_') {
        return true;
    }
    qrf::is_keyword(name)
}

/// The attached schema names (`PRAGMA database_list`).
fn database_names(conn: &Connection) -> Vec<String> {
    conn.query("PRAGMA database_list")
        .map(|r| r.rows.iter().map(|row| text_of(row.get(1))).collect())
        .unwrap_or_else(|_| vec![String::from("main")])
}

/// Always double-quote an identifier.
fn quote_ident_dq(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `appendText(..., quoteChar(name))`.
fn quote_ident_auto(name: &str) -> String {
    if needs_quote(name) {
        format!("\"{}\"", name.replace('"', "\"\""))
    } else {
        name.to_string()
    }
}

/// `appendCompletion`: the text needed to complete `base` (`0x01`: include
/// the final `;`, `0x04`: assume a trailing newline).
fn append_completion(out: &mut String, base: &str, flags: u32) {
    let r = graphitesql::util::complete::incomplete(base.as_bytes());
    let cc = ((r >> 16) & 0xff) as u8;
    let n_paren = (r >> 32) as i32;
    let e_semi = (r >> 8) & 0xff;
    let e_stat = r & 0xff;
    let b_semi = flags & 0x01 != 0;
    match cc {
        0 => {}
        b'-' => {
            if flags & 0x04 == 0 {
                out.push('\n');
            }
        }
        b'/' => out.push_str("*/"),
        c => out.push(c as char),
    }
    for _ in 0..n_paren.max(0) {
        out.push(')');
    }
    if e_stat == 0 || e_stat == 16 {
        return;
    }
    match e_semi {
        1 => {
            if b_semi {
                out.push(';');
            }
        }
        2 => out.push_str(if b_semi { "END;" } else { "END" }),
        3 => out.push_str(if b_semi { ";END;" } else { ";END" }),
        _ => {}
    }
}

/// `firstStatementLen`: bytes in the first complete statement of `z` (with its
/// `;`), and whether such a complete prefix exists.
fn first_statement_len(z: &str) -> (usize, bool) {
    let b = z.as_bytes();
    let mut pos = 0;
    while let Some(off) = b[pos..].iter().position(|&c| c == b';') {
        let end = pos + off + 1;
        if graphitesql::util::complete::complete(&b[..end]) {
            return (end, true);
        }
        pos = end;
    }
    (b.len(), false)
}

/// `wsToEol`: only whitespace (or a `--` comment) up to the end of the line.
fn ws_to_eol(z: &[u8]) -> bool {
    for (i, &c) in z.iter().enumerate() {
        if c == b'\n' {
            return true;
        }
        if c.is_ascii_whitespace() {
            continue;
        }
        return c == b'-' && z.get(i + 1) == Some(&b'-');
    }
    true
}

/// `shell_format_schema(SQL, FLAGS)` (`shellFormatSchema`): with bit 0x01 set,
/// the `.schema --indent` pretty-printing — whitespace collapsed, then (for a
/// statement of 79+ bytes) one column definition per line and each `AND` of a
/// partial index's `WHERE` on its own line.
fn format_schema(sql: &str, flags: i64) -> String {
    if flags & 0x01 == 0 {
        return sql.to_string();
    }
    if sql.is_empty() {
        return String::new();
    }
    let starts = |p: &str| {
        sql.len() >= p.len() && sql.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes())
    };
    if starts("CREATE VIEW") || starts("CREATE TRIG") {
        return sql.to_string();
    }
    let is_index = starts("CREATE INDEX") || starts("CREATE UNIQUE INDEX");
    let is_space = |c: u8| c.is_ascii_whitespace() || c == 0x0b;
    // Collapse runs of whitespace (and whitespace around parentheses).
    let src = sql.as_bytes();
    let mut z: Vec<u8> = Vec::with_capacity(src.len());
    let mut i = 0;
    while i < src.len() && is_space(src[i]) {
        i += 1;
    }
    for &c in &src[i..] {
        if is_space(c) {
            if let Some(last) = z.last_mut() {
                if *last == b'\r' {
                    *last = b'\n';
                }
                if is_space(*last) || *last == b'(' {
                    continue;
                }
            }
        } else if (c == b'(' || c == b')') && z.last().is_some_and(|&l| is_space(l)) {
            z.pop();
        }
        z.push(c);
    }
    while z.last().is_some_and(|&l| is_space(l)) {
        z.pop();
    }
    let mut out: Vec<u8> = Vec::new();
    if z.len() >= 79 {
        let mut buf: Vec<u8> = Vec::new();
        let (mut n_paren, mut n_line) = (0i32, 0);
        let mut c_end = 0u8;
        let mut is_where = false;
        let at = |k: usize| z.get(k).copied().unwrap_or(0);
        let word = |k: usize, w: &str| {
            z.len() >= k + w.len()
                && z[k..k + w.len()].eq_ignore_ascii_case(w.as_bytes())
                && !(at(k + w.len()).is_ascii_alphanumeric() || at(k + w.len()) == b'_')
        };
        let mut i = 0;
        while i < z.len() {
            let c = z[i];
            if c == c_end {
                c_end = 0;
            } else if c_end != 0 {
            } else if c == b'"' || c == b'\'' || c == b'`' {
                c_end = c;
            } else if c == b'[' {
                c_end = b']';
            } else if c == b'-' && at(i + 1) == b'-' {
                c_end = b'\n';
            } else if c == b'(' {
                n_paren += 1;
            } else if c == b')' {
                n_paren -= 1;
                if n_line > 0 && n_paren == 0 && !buf.is_empty() && !is_where {
                    out.append(&mut buf);
                    out.push(b'\n');
                }
            } else if (c == b'w' || c == b'W') && n_paren == 0 && is_index && word(i, "WHERE") {
                is_where = true;
            } else if is_where && (c == b'A' || c == b'a') && n_paren == 0 && word(i, "AND") {
                out.append(&mut buf);
                out.extend_from_slice(b"\n    ");
            }
            buf.push(c);
            if n_paren == 1
                && c_end == 0
                && (c == b'(' || c == b'\n' || (c == b',' && !ws_to_eol(&z[i + 1..])))
                && !is_where
            {
                if c == b'\n' {
                    buf.pop();
                }
                out.append(&mut buf);
                out.extend_from_slice(b"\n  ");
                n_line += 1;
                while i + 1 < z.len() && is_space(z[i + 1]) {
                    i += 1;
                }
            }
            i += 1;
        }
        out.append(&mut buf);
    } else {
        out = z;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// `shell_complete_sql(SQL, FLAGS)`.
fn complete_sql(sql: &str, flags: u32) -> String {
    let flags = flags & 0xf;
    if flags & 0x08 != 0 {
        let (mut n, complete) = first_statement_len(sql);
        if complete && flags & 0x01 == 0 {
            n -= 1;
        }
        let first = &sql[..n];
        let mut out = String::new();
        if flags & 0x02 == 0 {
            out.push_str(first);
        }
        append_completion(&mut out, first, flags & 0x05);
        out
    } else {
        let mut out = String::new();
        if flags & 0x02 == 0 {
            out.push_str(sql);
        }
        append_completion(&mut out, sql, flags & 0x05);
        out
    }
}

/// `line_is_complete`: complete SQL, or complete SQL followed by whitespace.
fn line_is_complete(sql: &str) -> bool {
    let x = graphitesql::util::complete::incomplete(sql.as_bytes());
    if x == 0 || x == 0x10 {
        return true;
    }
    if x == 0x2d0001 {
        let mut s = String::from(sql);
        s.push('\n');
        let x = graphitesql::util::complete::incomplete(s.as_bytes());
        return x == 0 || x == 0x10;
    }
    false
}

/// `line_is_all_whitespace`: only whitespace and comments.
fn line_is_all_whitespace(z: &str) -> bool {
    let b = z.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() || c == 0x0b {
            i += 1;
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                i += 1;
            }
            if i >= b.len() {
                return false;
            }
            i += 2;
            continue;
        }
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            if i >= b.len() {
                return true;
            }
            i += 1;
            continue;
        }
        return false;
    }
    true
}

/// `isScriptFile`: an existing `*.sql`/`*.txt`/`*.clitest` that is not a
/// database file.
fn is_script_file(z: &str) -> bool {
    let Ok(md) = std::fs::metadata(z) else {
        return false;
    };
    if !md.is_file() || md.len() == 0 {
        return false;
    }
    if md.len() % 512 == 0
        && let Ok(mut f) = File::open(z)
    {
        let mut hdr = [0u8; 16];
        if std::io::Read::read_exact(&mut f, &mut hdr).is_ok() && &hdr == b"SQLite format 3\0" {
            return false;
        }
    }
    let lower = z.to_ascii_lowercase();
    lower.ends_with(".sql") || lower.ends_with(".txt") || lower.ends_with(".clitest")
}

/// `isHereDoc`: `<<MARK`.
fn is_here_doc(z: &str) -> bool {
    z.len() > 2 && z.starts_with("<<")
}

thread_local! {
    /// `-screenwidth N` (`stdout_tty_width`); 0 means "ask the terminal".
    static SCREEN_WIDTH: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
    /// The terminal width, queried once.
    static TTY_WIDTH: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

/// `shellScreenWidth`: the `-screenwidth` value, else the width of the
/// terminal on stdin/stdout/stderr, else 80. Without an ioctl (no `unsafe`),
/// the terminal is asked via `stty size` on `/dev/tty`, then `$COLUMNS`.
fn screen_width() -> i32 {
    let w = SCREEN_WIDTH.with(|w| w.get());
    if w > 0 {
        return w;
    }
    if !(io::stdin().is_terminal() || io::stdout().is_terminal() || io::stderr().is_terminal()) {
        return 80;
    }
    if let Some(w) = TTY_WIDTH.with(|w| w.get()) {
        return w;
    }
    let w = tty_columns().unwrap_or(80);
    TTY_WIDTH.with(|c| c.set(Some(w)));
    w
}

/// The controlling terminal's column count.
fn tty_columns() -> Option<i32> {
    if let Ok(tty) = File::open("/dev/tty")
        && let Ok(out) = std::process::Command::new("stty")
            .arg("size")
            .stdin(tty)
            .stderr(std::process::Stdio::null())
            .output()
        && let Some(c) = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<i32>().ok())
        && c > 0
    {
        return Some(c);
    }
    std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .filter(|&w| w > 0)
}

/// `sqlite3_stmt_isexplain()` from the statement text: 2 for `EXPLAIN QUERY
/// PLAN`, 1 for `EXPLAIN`, else 0.
fn explain_kind(sql: &str) -> u8 {
    let mut words = sql
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty());
    if !words
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("explain"))
    {
        return 0;
    }
    if words
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("query"))
        && words.next().is_some_and(|w| w.eq_ignore_ascii_case("plan"))
    {
        2
    } else {
        1
    }
}

/// `resolve_backslashes` for a double-quoted dot-command argument.
fn resolve_backslashes(z: &str) -> String {
    let b = z.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'\\' && i + 1 < b.len() {
            i += 1;
            let c = b[i];
            match c {
                b'a' => out.push(7),
                b'b' => out.push(8),
                b't' => out.push(b'\t'),
                b'n' => out.push(b'\n'),
                b'v' => out.push(0x0b),
                b'f' => out.push(0x0c),
                b'r' => out.push(b'\r'),
                b'"' => out.push(b'"'),
                b'\'' => out.push(b'\''),
                b'\\' => out.push(b'\\'),
                b'x' => {
                    let mut v = 0u8;
                    let mut k = 0;
                    while k < 2 && i + 1 < b.len() && b[i + 1].is_ascii_hexdigit() {
                        i += 1;
                        v = v * 16 + (b[i] as char).to_digit(16).unwrap() as u8;
                        k += 1;
                    }
                    out.push(v);
                }
                b'0'..=b'7' => {
                    let mut v = (c - b'0') as u32;
                    let mut k = 1;
                    while k < 3 && i + 1 < b.len() && (b'0'..=b'7').contains(&b[i + 1]) {
                        i += 1;
                        v = v * 8 + (b[i] - b'0') as u32;
                        k += 1;
                    }
                    out.push(v as u8);
                }
                _ => {
                    out.push(b'\\');
                    out.push(c);
                }
            }
            i += 1;
        } else {
            out.push(c);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A parsed dot-command line (`p->dot`).
#[derive(Default)]
struct DotArgs {
    orig: String,
    args: Vec<String>,
    ofst: Vec<usize>,
}

/// `parseDotCmdArgs`: split a dot-command into arguments (skipping the leading
/// `.`; a trailing `;` is dropped; `'…'`/`"…"` quoting, with backslash escapes
/// in double quotes).
fn parse_dot_args(line: &str) -> DotArgs {
    let mut z = line.trim_end_matches(|c: char| c.is_ascii_whitespace());
    if let Some(s) = z.strip_suffix(';') {
        z = s.trim_end_matches(|c: char| c.is_ascii_whitespace());
    }
    let b = z.as_bytes();
    let mut h = 1usize;
    let mut d = DotArgs {
        orig: line.to_string(),
        ..Default::default()
    };
    while h < b.len() {
        while h < b.len() && b[h].is_ascii_whitespace() {
            h += 1;
        }
        if h >= b.len() {
            break;
        }
        if b[h] == b'\'' || b[h] == b'"' {
            let delim = b[h];
            h += 1;
            let start = h;
            while h < b.len() && b[h] != delim {
                if b[h] == b'\\' && delim == b'"' && h + 1 < b.len() {
                    h += 1;
                }
                h += 1;
            }
            let raw = &z[start..h.min(b.len())];
            d.args.push(if delim == b'"' {
                resolve_backslashes(raw)
            } else {
                raw.to_string()
            });
            d.ofst.push(start);
            if h < b.len() {
                h += 1;
            }
        } else {
            let start = h;
            while h < b.len() && !b[h].is_ascii_whitespace() {
                h += 1;
            }
            d.args.push(z[start..h].to_string());
            d.ofst.push(start);
            if h < b.len() {
                h += 1;
            }
        }
    }
    d
}

fn main() {
    let argv: Vec<String> = std::env::args().collect();
    let mut stdin_interactive = io::stdin().is_terminal();
    let stdout_console = io::stdout().is_terminal();

    // First pass: find the database name, the commands, and the options that
    // must be known before the database opens.
    let mut db_name: Option<String> = None;
    let mut cmds: Vec<(String, usize)> = Vec::new();
    let mut opts_end = argv.len();
    let mut bail = false;
    let mut read_stdin = true;
    let mut verbose = false;
    let mut test_mode = false;
    let mut no_init = false;
    let mut init_file: Option<String> = None;
    let mut force_batch = false;
    let mut shell = Shell::new();
    let mut i = 1;
    let opt_value = |i: usize| -> String {
        match argv.get(i) {
            Some(v) => v.clone(),
            None => {
                eprintln!("{}: Error: missing argument to {}", argv[0], argv[i - 1]);
                cli_exit(1);
            }
        }
    };
    while i < argv.len() {
        let z = &argv[i];
        if !z.starts_with('-') || i > opts_end {
            let b = z.as_bytes();
            if db_name.is_none()
                && !test_mode
                && (b.first() != Some(&b'.') || !b.get(1).is_some_and(|c| c.is_ascii_lowercase()))
                && !is_script_file(z)
            {
                db_name = Some(z.clone());
            } else {
                read_stdin = false;
                stdin_interactive = false;
                cmds.push((z.clone(), i));
            }
            i += 1;
            continue;
        }
        let o = z.strip_prefix("--").map(|s| format!("-{s}"));
        let o = o.as_deref().unwrap_or(z);
        match o {
            "-" => opts_end = i,
            "-separator" | "-nullvalue" | "-newline" | "-cmd" => {
                i += 1;
                opt_value(i);
            }
            "-init" => {
                i += 1;
                init_file = Some(opt_value(i));
            }
            "-batch" => {
                stdin_interactive = false;
                force_batch = true;
            }
            "-screenwidth" => {
                i += 1;
                let n = leading_int(opt_value(i).trim()).unwrap_or(0);
                if n < 2 {
                    eprintln!("minimum --screenwidth is 2");
                    cli_exit(1);
                }
                SCREEN_WIDTH.with(|w| w.set(n as i32));
            }
            "-heap" | "-mmap" | "-vfs" => {
                i += 1;
                let v = opt_value(i);
                if o == "-vfs" && !matches!(v.as_str(), "unix" | "unix-none" | "unix-dotfile") {
                    eprintln!("no such VFS: \"{v}\"");
                    cli_exit(1);
                }
            }
            "-pagecache" | "-lookaside" | "-threadsafe" => {
                i += 1;
                opt_value(i);
                if o != "-threadsafe" {
                    i += 1;
                    opt_value(i);
                }
            }
            "-zip" => shell.open.mode = ext::OPEN_ZIPFILE,
            "-append" => shell.open.mode = ext::OPEN_APPENDVFS,
            "-deserialize" => shell.open.mode = ext::OPEN_DESERIALIZE,
            "-maxsize" if i + 1 < argv.len() => {
                i += 1;
                shell.open.sz_max = integer_value(&argv[i]);
            }
            "-readonly" => shell.open.readonly = true,
            "-nofollow" => shell.open.nofollow = true,
            "-noinit" => no_init = true,
            "-ifexists" => shell.open.no_create = true,
            "-bail" => bail = true,
            "-v" => verbose = true,
            "-nonce" => {
                i += 1;
                shell.nonce = Some(opt_value(i));
            }
            "-unsafe-testing" | "-unsafe" => {
                shell.testing_mode = true;
                // The database may be opened before the second pass.
                if o == "-unsafe-testing" {
                    UNSAFE_TESTING.with(|u| u.set(true));
                }
            }
            "-safe" => {
                no_init = true;
                SAFE_MODE.with(|s| s.set(true));
                shell.safe_mode = true;
                shell.safe_mode_persist = true;
            }
            "-escape" if i + 1 < argv.len() => i += 1,
            "-cmdline-edit" => {
                i += 1;
                opt_value(i);
            }
            "-runtests" => test_mode = true,
            "-test-argv" => {
                for (k, a) in argv.iter().enumerate() {
                    println!("argv[{k}] = \"{a}\"");
                }
                return;
            }
            _ if o.starts_with("-A") => break,
            _ => {}
        }
        i += 1;
    }

    if test_mode {
        let mut n_err = 0;
        let mut n_test = 0;
        let mut n_script = 0;
        for (c, _) in &cmds {
            run_test_script(&argv[0], c, &mut n_err, &mut n_test);
            n_script += 1;
        }
        cli_stdout(
            format!(
                "{:<24} tests {:5}   errors {:5}   scripts {:5}\n",
                "TOTAL", n_test, n_err, n_script
            )
            .as_bytes(),
        );
        cli_exit((n_err > 0) as i32);
    }

    let warn_inmemory = db_name.is_none() && argv.len() == 1;
    let path = db_name.unwrap_or_else(|| String::from(":memory:"));
    shell.bail = bail;
    shell.verbose = verbose;
    shell.filename = path.clone();
    shell.mode.auto_explain = true;
    shell.mode_default(!force_batch && (stdin_interactive || stdout_console));

    // Open the database now if the file exists; otherwise defer the open (so a
    // mistyped name does not create an empty file) until something needs it.
    let mut conn = Connection::open_memory().expect("in-memory database");
    // Like the sqlite3 shell (built with SQLITE_DQS=0, SQLITE_CONFIG_URI on).
    conn.set_uri_filenames(true);
    conn.set_dqs_dml(false);
    conn.set_dqs_ddl(false);
    if std::path::Path::new(&path).exists() {
        shell.open_db(&mut conn, false);
    }

    // The initialization file (`-init FILE`, else ~/.sqliterc).
    if !no_init {
        shell.process_sqliterc(&mut conn, init_file.as_deref(), stdin_interactive);
    }

    // Second pass: apply the remaining options in order.
    let mut i = 1;
    let mut rc = 0;
    while i < argv.len() {
        let z = &argv[i];
        if !z.starts_with('-') || i >= opts_end {
            i += 1;
            continue;
        }
        let o = z.strip_prefix("--").map(|s| format!("-{s}"));
        let o = o.as_deref().unwrap_or(z).to_string();
        let next = |i: &mut usize| -> String {
            *i += 1;
            match argv.get(*i) {
                Some(v) => v.clone(),
                None => {
                    eprintln!("{}: Error: missing argument to {}", argv[0], argv[*i - 1]);
                    cli_exit(1);
                }
            }
        };
        match o.as_str() {
            "-init" => i += 1,
            "-html" => shell.mode_change(MODE_HTML),
            "-list" => shell.mode_change(MODE_LIST),
            "-quote" => shell.mode_change(MODE_QUOTE),
            "-line" => shell.mode_change(MODE_LINE),
            "-column" => shell.mode_change(MODE_COLUMN),
            "-json" => shell.mode_change(MODE_JSON),
            "-markdown" => shell.mode_change(MODE_MARKDOWN),
            "-table" => shell.mode_change(MODE_TABLE),
            "-psql" => shell.mode_change(MODE_PSQL),
            "-box" => shell.mode_change(MODE_BOX),
            "-csv" => {
                shell.mode_change(MODE_CSV);
                shell.mode_set_limit(Some("off"));
            }
            "-ascii" => shell.mode_change(MODE_ASCII),
            "-tabs" => shell.mode_change(MODE_TABS),
            "-escape" if i + 1 < argv.len() => {
                i += 1;
                let e = &argv[i];
                match ESC_NAMES.iter().position(|n| n.eq_ignore_ascii_case(e)) {
                    Some(k) => shell.mode.spec.esc = k as u8,
                    None => {
                        eprintln!(
                            "unknown control character escape mode \"{e}\" - choices: auto off ascii symbol"
                        );
                        cli_exit(1);
                    }
                }
            }
            "-separator" => shell.mode.spec.col_sep = Some(next(&mut i)),
            "-newline" => shell.mode.spec.row_sep = Some(next(&mut i)),
            "-nullvalue" => shell.mode.spec.null = Some(next(&mut i)),
            "-header" => {
                shell.mode.spec.titles = qrf::ALWAYS;
                shell.mode.m_flags |= MFLG_HDR;
            }
            "-noheader" => {
                shell.mode.spec.titles = qrf::NO;
                shell.mode.m_flags |= MFLG_HDR;
            }
            "-echo" => shell.mode.m_flags |= MFLG_ECHO,
            "-eqp" => shell.mode.auto_eqp = ext::AUTOEQP_ON,
            "-eqpfull" => shell.mode.auto_eqp = ext::AUTOEQP_FULL,
            "-stats" => shell.m_stats = 1,
            "-scanstats" => shell.scanstats = 1,
            "-backslash" => shell.backslash = true,
            "-zip" => shell.open.mode = ext::OPEN_ZIPFILE,
            "-append" => shell.open.mode = ext::OPEN_APPENDVFS,
            "-deserialize" => shell.open.mode = ext::OPEN_DESERIALIZE,
            "-maxsize" if i + 1 < argv.len() => i += 1,
            "-readonly" => shell.open.readonly = true,
            "-nofollow" => shell.open.nofollow = true,
            "-ifexists" => shell.open.no_create = true,
            "-interactive" => stdin_interactive = true,
            "-bail" | "-batch" | "-noinit" | "-v" | "-utf8" | "-no-utf8" | "-no-rowid-in-view"
            | "-exclusive" | "-unsafe" | "-runtests" | "-test-parse" => {}
            "-unsafe-testing" => UNSAFE_TESTING.with(|u| u.set(true)),
            "-safe" => {
                SAFE_MODE.with(|s| s.set(true));
                shell.safe_mode = true;
                shell.safe_mode_persist = true;
            }
            "-screenwidth" | "-heap" | "-mmap" | "-memtrace" | "-pcachetrace" | "-vfs"
            | "-vfstrace" | "-maxsize" => i += 1,
            "-pagecache" | "-lookaside" | "-threadsafe" | "-nonce" | "-cmdline-edit" => i += 2,
            "-version" => {
                println!(
                    "{} {} (64-bit)",
                    graphitesql::TARGET_SQLITE_VERSION,
                    graphitesql::TARGET_SQLITE_SOURCE_ID
                );
                return;
            }
            "-help" => {
                eprintln!(
                    "Usage: {} [OPTIONS] [FILENAME [SQL...]]\nFILENAME is the name of an SQLite database. A new database is created\nif the file does not previously exist. Defaults to :memory:.\nOPTIONS include:\n{}",
                    argv[0],
                    help::OPTIONS.trim_end_matches('\n')
                );
                cli_exit(0);
            }
            "-cmd" => {
                if i == argv.len() - 1 {
                    break;
                }
                let c = next(&mut i);
                shell.in_file = Some(String::from("cmdline"));
                if c.starts_with('.') {
                    let r = shell.do_meta_command(&mut conn, &c);
                    if r == 2 {
                        cli_exit(0);
                    }
                    if r != 0 && shell.bail {
                        cli_exit(r);
                    }
                } else {
                    let r = shell.run_one_sql_line(&mut conn, &c, i);
                    shell.pop_once();
                    shell.pop_output();
                    if r != 0 && shell.bail {
                        cli_exit(1);
                    }
                }
            }
            _ if o.starts_with("-A") => {
                if !cmds.is_empty() {
                    eprintln!("Error: cannot mix regular SQL or dot-commands with \"{z}\"");
                    cli_exit(1);
                }
                // open_db(&data, OPEN_DB_ZIPFILE)
                if !shell.db_open
                    && shell.open.mode == ext::OPEN_UNSPEC
                    && !shell.filename.is_empty()
                {
                    shell.open.mode = archive::deduce_database_type(&shell.filename, true);
                }
                shell.open_db(&mut conn, false);
                let mut args: Vec<String> = vec![String::from("-A")];
                if z.len() > 2 {
                    args.push(z[2..].to_string());
                }
                args.extend(argv[i + 1..].iter().cloned());
                rc = shell.ar_dot_command(&mut conn, true, &args);
                read_stdin = false;
                stdin_interactive = false;
                let _ = stdin_interactive;
                break;
            }
            _ => {
                eprintln!("{}: Error: unknown option: {}", argv[0], z);
                eprintln!("Use -help for a list of options.");
                cli_exit(1);
            }
        }
        i += 1;
    }

    if !read_stdin {
        for (c, idx) in &cmds {
            shell.echo_group_input(c);
            if is_script_file(c) {
                let res = match File::open(c) {
                    Ok(f) => {
                        let r = Box::new(BufReader::new(f));
                        shell.process_input(&mut conn, r, c, false)
                    }
                    Err(_) => 1,
                };
                if res != 0 && shell.bail {
                    break;
                }
                if shell.exit_requested {
                    break;
                }
            } else if c.starts_with('.') {
                shell.in_file = Some(String::from("<cmdline>"));
                shell.err_prefix = Some(format!("argv[{idx}]:"));
                let r = shell.do_meta_command(&mut conn, c);
                shell.err_prefix = None;
                if r != 0 {
                    rc = if r == 2 { 0 } else { r };
                    break;
                }
            } else {
                shell.in_file = Some(String::from("cmdline"));
                let r = shell.run_one_sql_line(&mut conn, c, *idx);
                shell.pop_once();
                if r != 0 {
                    rc = r;
                    break;
                }
            }
            shell.pop_output();
        }
    } else if stdin_interactive {
        println!(
            "SQLite version {} {} (graphitesql)\nEnter \".help\" for usage hints.",
            graphitesql::TARGET_SQLITE_VERSION,
            &graphitesql::TARGET_SQLITE_SOURCE_ID[..19]
        );
        if warn_inmemory {
            println!(
                "Connected to a transient in-memory database.\nUse \".open FILENAME\" to reopen on a persistent database."
            );
        }
        rc = shell.process_input(&mut conn, Box::new(io::stdin().lock()), "<stdin>", true);
    } else {
        rc = shell.process_input(&mut conn, Box::new(io::stdin().lock()), "<stdin>", false);
    }
    shell.pop_output();
    if shell.n_test_run > 0 {
        let (n, e) = (shell.n_test_run, shell.n_test_err);
        cli_stdout(
            format!(
                "{n} test{} run with {e} error{}\n",
                if n == 1 { "" } else { "s" },
                if e == 1 { "" } else { "s" }
            )
            .as_bytes(),
        );
        rc = (e > 0) as i32;
    }
    shell.close_all();
    // `close_db` before `exit`: closing the last connection of a WAL
    // database checkpoints and deletes its `-wal`.
    drop(conn);
    drop(shell);
    cli_exit(rc);
}

/// `runShellSubprocess` for `--runtests`: run one test script in a child
/// shell and tally the `N tests run with M errors` summary it prints.
fn run_test_script(argv0: &str, script: &str, n_err: &mut i64, n_test: &mut i64) {
    let tail = script.rsplit('/').next().unwrap_or(script);
    cli_stdout(format!("{tail:<24} ").as_bytes());
    if !is_script_file(script) {
        cli_stdout(b"not an SQL script\n");
        *n_err += 1;
        return;
    }
    let out = std::process::Command::new(argv0)
        .arg(script)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(o) = out else {
        cli_stdout(b"cannot start subprocess\n");
        *n_err += 1;
        return;
    };
    let text = String::from_utf8_lossy(&o.stdout);
    for line in text.lines() {
        let Some(p) = line.find(" run with ") else {
            continue;
        };
        let rest = &line[p + 10..];
        if !line.starts_with(|c: char| c.is_ascii_digit())
            || !rest.starts_with(|c: char| c.is_ascii_digit())
        {
            continue;
        }
        let n = leading_int(line).unwrap_or(0);
        let m = leading_int(rest).unwrap_or(0);
        if m == 0 {
            cli_stdout(format!("tests {n:5}\n").as_bytes());
        } else {
            cli_stdout(format!("tests {n:5}   errors {m:5}\n").as_bytes());
        }
        *n_err += m;
        *n_test += n;
        return;
    }
    cli_stdout(b"did not complete\n");
    *n_err += 1;
}

thread_local! {
    /// Set by `--unsafe-testing`: open connections without defensive mode.
    static UNSAFE_TESTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Where a shell writes query output. `.output FILE`/`.once FILE` redirect here.
enum Sink {
    /// The default: the process's standard output (subject to capture).
    Stdout,
    /// A file opened by `.output FILE`/`.once FILE` (or `/dev/null` for
    /// `.output off`).
    File(File),
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Sink::Stdout => {
                cli_stdout(buf);
                Ok(buf.len())
            }
            Sink::File(f) => f.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Sink::Stdout => {
                cli_stdout_flush();
                Ok(())
            }
            Sink::File(f) => f.flush(),
        }
    }
}

const MX_IF: usize = 10;

struct Shell {
    /// The current display mode.
    mode: ModeState,
    /// `.mode --once`: settings to restore after the next SQL.
    mode_stack: Vec<ModeState>,
    n_pop_mode: bool,
    /// `.mode --tag NAME` saved modes.
    saved_modes: Vec<(String, ModeState)>,
    /// `.changes on`.
    count_changes: bool,
    bail: bool,
    verbose: bool,
    total_changes: u64,
    last_changes: u64,
    /// The current output sink; `.output`/`.once` redirect it.
    out: Sink,
    /// A `.once` redirect is pending reset.
    n_pop_output: bool,
    out_name: String,
    filename: String,
    /// The current input source name (`p->zInFile`).
    in_file: Option<String>,
    lineno: i64,
    err_prefix: Option<String>,
    exit_requested: bool,
    // `.if` state.
    m_if: u32,
    m_else: u32,
    m_if_true: u32,
    n_if_level: usize,
    n_if_at_start: usize,
    ln_if: [i64; MX_IF],
    ln_else: [i64; MX_IF],
    // Safe mode.
    safe_mode: bool,
    safe_mode_persist: bool,
    // `.testcase` / `.check`.
    testcase: String,
    n_test_run: i64,
    n_test_err: i64,
    /// The stack of active input sources (innermost last).
    readers: Vec<Box<dyn BufRead>>,
    dot: DotArgs,
    /// How the database opens (`openMode`/`openFlags`/`szMax`).
    open: ext::OpenOpts,
    /// Whether `conn` is the opened database (open is deferred until first use
    /// when the file does not exist yet).
    db_open: bool,
    /// `.parameter` bindings, sorted by key (the `temp.sqlite_parameters` table).
    params: Vec<(String, Value)>,
    /// `.timer`: 0 off, 1 once, 2 on.
    enable_timer: u8,
    timer_begin: Option<(f64, (f64, f64))>,
    /// Wall-clock seconds of the last timed statement (`$TIMER`).
    prev_timer: f64,
    /// `.eqp ... OUTPUTFILE`.
    eqp_file: Option<String>,
    /// A dot-command is running (suppresses `.eqp`).
    in_dot_cmd: bool,
    /// `-nonce STRING` / `.nonce`.
    nonce: Option<String>,
    /// `.stats` setting.
    m_stats: u8,
    /// `.scanstats` setting.
    scanstats: u8,
    /// `-unsafe-testing`.
    testing_mode: bool,
    /// `-backslash`: resolve C escapes in SQL input.
    backslash: bool,
    /// `.crlf`.
    crlf: bool,
    /// `.log` destination.
    log_out: Option<hooks::HookOut>,
    /// `.trace` destination, event mask (of the active connection) and
    /// `--expanded`.
    trace_out: Option<hooks::HookOut>,
    trace_mask: u32,
    trace_expanded: bool,
    /// The running statement's trace text, its start (ms), and whether its
    /// `SQLITE_TRACE_STMT` line was written.
    trace_pending: Option<String>,
    trace_started: Option<i64>,
    trace_stmt_done: bool,
    /// Whether the last statement [`Shell::run_one`] ran failed at prepare
    /// (see [`prepare_failed`]).
    last_prepare_failed: bool,
    /// `.auth on` is installed on the active connection.
    auth_on: bool,
    /// `.connection` slots (the active one's entry is a placeholder).
    aux: Vec<hooks::AuxSlot>,
    aux_active: usize,
    /// `temp.sqlite_parameters` exists (`.parameter set`/`init`).
    params_table: bool,
    /// `.dbconfig` settings changed from their defaults.
    dbconfig: Vec<(String, bool)>,
}

impl Shell {
    fn new() -> Self {
        Shell {
            mode: ModeState::default(),
            mode_stack: Vec::new(),
            n_pop_mode: false,
            saved_modes: Vec::new(),
            count_changes: false,
            bail: false,
            verbose: false,
            total_changes: 0,
            last_changes: 0,
            out: Sink::Stdout,
            n_pop_output: false,
            out_name: String::new(),
            filename: String::from(":memory:"),
            in_file: None,
            lineno: 0,
            err_prefix: None,
            exit_requested: false,
            m_if: 0,
            m_else: 0,
            m_if_true: 0,
            n_if_level: 0,
            n_if_at_start: 0,
            ln_if: [0; MX_IF],
            ln_else: [0; MX_IF],
            safe_mode: false,
            safe_mode_persist: false,
            testcase: String::new(),
            n_test_run: 0,
            n_test_err: 0,
            readers: Vec::new(),
            dot: DotArgs::default(),
            open: ext::OpenOpts::default(),
            db_open: false,
            params: Vec::new(),
            enable_timer: 0,
            timer_begin: None,
            prev_timer: 0.0,
            eqp_file: None,
            in_dot_cmd: false,
            nonce: None,
            m_stats: 0,
            scanstats: 0,
            testing_mode: false,
            backslash: false,
            crlf: false,
            log_out: None,
            trace_out: None,
            trace_mask: 0,
            trace_expanded: false,
            trace_pending: None,
            trace_started: None,
            trace_stmt_done: false,
            last_prepare_failed: false,
            auth_on: false,
            aux: Vec::new(),
            aux_active: 0,
            params_table: false,
            dbconfig: Vec::new(),
        }
    }

    /// `modeChange`.
    fn mode_change(&mut self, e_mode: u8) {
        if (e_mode as usize) < MODE_INFO.len() {
            let pi = &MODE_INFO[e_mode as usize];
            let m = &mut self.mode;
            m.e_mode = e_mode;
            if pi.csep != 0 {
                m.spec.col_sep = MODE_STR[pi.csep as usize].map(String::from);
            }
            if pi.rsep != 0 {
                m.spec.row_sep = MODE_STR[pi.rsep as usize].map(String::from);
            }
            if pi.null != 0 {
                m.spec.null = MODE_STR[pi.null as usize].map(String::from);
            }
            m.spec.text = pi.text;
            m.spec.blob = pi.blob;
            if m.m_flags & MFLG_HDR == 0 {
                m.spec.titles = pi.b_hdr;
            }
            m.spec.title = pi.hdr;
            m.spec.border = if pi.flg & 1 != 0 { qrf::NO } else { qrf::AUTO };
            if pi.flg & 2 != 0 {
                m.spec.split_column = qrf::YES;
                m.auto_screen_width = true;
            } else {
                m.spec.split_column = qrf::NO;
            }
            m.spec.row_count = if pi.flg & 4 != 0 { qrf::YES } else { qrf::NO };
        } else if e_mode >= MODE_USER && ((e_mode - MODE_USER) as usize) < self.saved_modes.len() {
            self.mode = self.saved_modes[(e_mode - MODE_USER) as usize].1.clone();
        } else if e_mode == MODE_BATCH {
            let f = self.mode.m_flags;
            self.mode.reset();
            self.mode_change(MODE_LIST);
            self.mode_set_limit(Some("off"));
            self.mode.m_flags = f;
        } else if e_mode == MODE_TTY {
            let f = self.mode.m_flags;
            self.mode.reset();
            self.mode_change(MODE_QBOX);
            let m = &mut self.mode;
            m.auto_screen_width = true;
            m.spec.text = qrf::TEXT_RELAXED;
            m.spec.char_limit = DFLT_CHAR_LIMIT;
            m.spec.line_limit = DFLT_LINE_LIMIT;
            m.spec.text_jsonb = qrf::YES;
            m.spec.title_limit = DFLT_TITLE_LIMIT;
            m.spec.multi_insert = DFLT_MULTI_INSERT;
            m.m_flags = f;
        }
    }

    /// `modeDefault`: TTY mode for an interactive session, else batch.
    fn mode_default(&mut self, tty: bool) {
        self.mode.auto_explain = true;
        self.mode_change(if tty { MODE_TTY } else { MODE_BATCH });
    }

    /// `modeFind`.
    fn mode_find(&self, name: &str) -> Option<u8> {
        if let Some(i) = MODE_INFO.iter().position(|m| m.name == name) {
            return Some(i as u8);
        }
        if let Some(i) = self.saved_modes.iter().position(|(t, _)| t == name) {
            return Some(MODE_USER + i as u8);
        }
        match name {
            "batch" => Some(MODE_BATCH),
            "tty" => Some(MODE_TTY),
            _ => None,
        }
    }

    /// `modeSetLimit`: `on`, `off`, or `L,C[,T]`. Returns false if malformed.
    fn mode_set_limit(&mut self, arg: Option<&str>) -> bool {
        let s = &mut self.mode.spec;
        match arg {
            Some("on") => {
                s.line_limit = DFLT_LINE_LIMIT;
                s.char_limit = DFLT_CHAR_LIMIT;
                s.title_limit = DFLT_TITLE_LIMIT;
            }
            None | Some("off") => {
                s.line_limit = 0;
                s.char_limit = 0;
                s.title_limit = 0;
            }
            Some(z) => {
                let parts: Vec<&str> = z.split(',').collect();
                let mut nums = Vec::new();
                for p in parts.iter().take(3) {
                    match leading_int(p) {
                        Some(v) => nums.push(v),
                        None => break,
                    }
                }
                if nums.len() < 2 || nums.iter().any(|&v| v < 0) {
                    return false;
                }
                s.line_limit = nums[0].min(0x7fff) as i32;
                s.char_limit = nums[1].min(i32::MAX as i64) as i32;
                if nums.len() == 3 {
                    s.title_limit = nums[2].min(0x7fff) as i32;
                }
            }
        }
        true
    }

    /// Undo a `.mode --once` after the SQL it covered.
    fn pop_once(&mut self) {
        if self.n_pop_mode {
            if let Some(m) = self.mode_stack.pop() {
                self.mode = m;
            }
            self.n_pop_mode = false;
        }
    }

    /// `output_reset` for a pending `.once`.
    fn pop_output(&mut self) {
        if self.n_pop_output {
            self.out = Sink::Stdout;
            self.out_name.clear();
            self.n_pop_output = false;
        }
    }

    /// `echo_group_input`: echo input when `.echo on` (never captured).
    fn echo_group_input(&mut self, z: &str) {
        if self.mode.m_flags & MFLG_ECHO != 0 {
            let saved = CAPTURE.with(|c| c.borrow_mut().take());
            let _ = self.out.write_all(format!("{z}\n").as_bytes());
            let _ = self.out.flush();
            CAPTURE.with(|c| *c.borrow_mut() = saved);
        }
    }

    /// Register the SQL functions the C shell adds to every connection.
    fn register_functions(&self, conn: &mut Connection) {
        // sqlite3_completion_init, and sqlite3_fileio_init's fsdir unless
        // --safe.
        conn.register_shell_modules(!self.safe_mode);
        let mut names = std::collections::HashSet::new();
        for q in [
            "PRAGMA compile_options",
            "PRAGMA module_list",
            "PRAGMA function_list",
        ] {
            if let Ok(r) = conn.query(q) {
                for row in &r.rows {
                    names.insert(text_of(row.first()).to_ascii_lowercase());
                }
            }
        }
        conn.register_function("capable", move |args| {
            if args.len() != 1 {
                return Err(graphitesql::Error::Error(
                    "wrong number of arguments to function capable()".into(),
                ));
            }
            Ok(match &args[0] {
                Value::Null => Value::Null,
                v => Value::Integer(capable_check(&qrf_text(v), &names) as i64),
            })
        });
        let filename = self.filename.clone();
        conn.register_function("shell_prompt_test", move |args| {
            if args.is_empty() {
                return Ok(Value::Null);
            }
            let prior = args
                .get(1)
                .filter(|v| !matches!(v, Value::Null))
                .map(qrf_text)
                .filter(|s| !s.is_empty());
            let raw = |cont: bool| -> String {
                if let Some(p) = PROMPTS.with(|x| x.borrow()[cont as usize].clone()) {
                    return p;
                }
                let env = if cont { "SQLITE_PS2" } else { "SQLITE_PS1" };
                std::env::var(env).unwrap_or_else(|_| default_prompt(cont).to_string())
            };
            let prompt = match &args[0] {
                Value::Null => raw(prior.is_some()),
                v => qrf_text(v),
            };
            let fname = match args.get(2) {
                Some(Value::Null) | None => filename.clone(),
                Some(v) => qrf_text(v),
            };
            let main = raw(false);
            let ctx = PromptCtx {
                filename: &fname,
                in_txn: false,
                main_prompt: &main,
            };
            Ok(Value::Text(
                expand_prompt(&ctx, prior.as_deref(), &prompt).into(),
            ))
        });
        conn.register_function("dualrep", |args| {
            if args.len() != 1 {
                return Err(graphitesql::Error::Error(
                    "wrong number of arguments to function dualrep()".into(),
                ));
            }
            Ok(dualrep(&args[0]))
        });
        conn.register_function("shell_format_schema", |args| match args {
            [v, f] => {
                let flags = match f {
                    Value::Integer(i) => *i,
                    Value::Real(r) => *r as i64,
                    Value::Text(t) => leading_int(t.as_str()).unwrap_or(0),
                    _ => 0,
                };
                if flags & 1 == 0 {
                    return Ok(v.clone());
                }
                // A NULL `sql` (an automatic index) formats as '' — which
                // `.schema --indent` then prints as an empty line.
                let text = if matches!(v, Value::Null) {
                    String::new()
                } else {
                    qrf_text(v)
                };
                Ok(Value::Text(format_schema(&text, flags).into()))
            }
            _ => Err(graphitesql::Error::Error(
                "wrong number of arguments to function shell_format_schema()".into(),
            )),
        });
        conn.register_function("shell_complete_sql", |args| match args {
            [Value::Null] | [Value::Null, _] => Ok(Value::Null),
            [v] => Ok(Value::Text(complete_sql(&qrf_text(v), 0).into())),
            [v, f] => {
                let flags = match f {
                    Value::Integer(i) => *i as u32,
                    Value::Real(r) => *r as i64 as u32,
                    Value::Text(t) => leading_int(t.as_str()).unwrap_or(0) as u32,
                    _ => 0,
                };
                Ok(Value::Text(complete_sql(&qrf_text(v), flags).into()))
            }
            _ => Err(graphitesql::Error::Error(
                "wrong number of arguments to function shell_complete_sql()".into(),
            )),
        });
        funcs::register(conn, self.safe_mode);
        shellfuncs::register(
            conn,
            !self.filename.is_empty() && self.filename != ":memory:",
            self.safe_mode,
        );
        zipfuncs::register(conn, self.safe_mode);
    }

    /// Read input from `reader` and process it (`process_input`). Returns 1 if
    /// any error occurred.
    fn process_input(
        &mut self,
        conn: &mut Connection,
        reader: Box<dyn BufRead>,
        src: &str,
        interactive: bool,
    ) -> i32 {
        self.readers.push(reader);
        let saved_in_file = self.in_file.replace(src.to_string());
        let saved_lineno = self.lineno;
        self.lineno = 0;
        let saved_if_start = self.n_if_at_start;
        self.n_if_at_start = self.n_if_level;
        let mut err_cnt = 0;
        let mut sql = String::new();
        let mut startline = 0i64;
        let mut has_semi = false;
        loop {
            if !(err_cnt == 0 || !self.bail || interactive) {
                break;
            }
            let _ = self.out.flush();
            if interactive {
                let p = self.prompt(conn, &sql);
                cli_stdout_raw(p.as_bytes());
                cli_stdout_flush();
            }
            let Some(line) = self.read_line() else {
                if interactive {
                    println!();
                }
                break;
            };
            self.lineno += 1;
            if sql.is_empty() && line_is_all_whitespace(&line) {
                self.echo_group_input(&line);
                continue;
            }
            if sql.is_empty() && (line.starts_with('.') || line.starts_with('#')) {
                self.echo_group_input(&line);
                if line.starts_with('.') && (self.m_if == 0 || always_run(&line)) {
                    let rc = self.do_meta_command(conn, &line);
                    if rc == 2 {
                        self.n_if_level = self.n_if_at_start;
                        self.exit_requested = true;
                        break;
                    } else if rc != 0 {
                        err_cnt += 1;
                    }
                    if self.exit_requested {
                        break;
                    }
                }
                continue;
            }
            if line.contains(';') {
                has_semi = true;
            }
            if sql.is_empty() {
                sql.push_str(line.trim_start_matches(|c: char| c.is_ascii_whitespace()));
                startline = self.lineno;
            } else {
                sql.push('\n');
                sql.push_str(&line);
            }
            if !sql.is_empty() && has_semi && line_is_complete(&sql) {
                let group = std::mem::take(&mut sql);
                self.echo_group_input(&group);
                if self.m_if == 0 {
                    err_cnt += self.run_one_sql_line(conn, &group, startline as usize);
                }
                self.pop_output();
                self.pop_once();
                self.safe_mode = self.safe_mode_persist;
                has_semi = false;
            } else if !sql.is_empty() && line_is_all_whitespace(&sql) {
                let group = std::mem::take(&mut sql);
                self.echo_group_input(&group);
            }
        }
        if !sql.is_empty() && !self.exit_requested {
            self.echo_group_input(&sql.clone());
            if self.m_if == 0 {
                err_cnt += self.run_one_sql_line(conn, &sql, startline as usize);
            }
            self.pop_once();
        }
        while self.n_if_level > self.n_if_at_start {
            self.n_if_level -= 1;
            let ii = self.n_if_level;
            eprintln!("{}:{}: unterminated .if", src, self.ln_if[ii]);
            self.m_if &= !(1 << ii);
            self.m_else &= !(1 << ii);
            self.m_if_true &= !(1 << ii);
            err_cnt += 1;
        }
        self.in_file = saved_in_file;
        self.lineno = saved_lineno;
        self.n_if_at_start = saved_if_start;
        self.readers.pop();
        (err_cnt > 0) as i32
    }

    /// One input line without its line terminator, or `None` at EOF.
    fn read_line(&mut self) -> Option<String> {
        let reader = self.readers.last_mut()?;
        let mut buf = Vec::new();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => None,
            Ok(_) => {
                if buf.last() == Some(&b'\n') {
                    buf.pop();
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                }
                Some(String::from_utf8_lossy(&buf).into_owned())
            }
            Err(_) => None,
        }
    }

    /// The raw prompt string (`prompt_string`).
    fn prompt_string(&self, continuation: bool) -> String {
        let idx = continuation as usize;
        if let Some(p) = PROMPTS.with(|x| x.borrow()[idx].clone()) {
            return p;
        }
        let env = if continuation {
            "SQLITE_PS2"
        } else {
            "SQLITE_PS1"
        };
        if let Ok(p) = std::env::var(env) {
            return p;
        }
        default_prompt(continuation).to_string()
    }

    /// The expanded interactive prompt; `prior` is the pending input.
    fn prompt(&self, conn: &Connection, prior: &str) -> String {
        let main = self.prompt_string(false);
        let ctx = PromptCtx {
            filename: &self.filename,
            in_txn: !conn.is_autocommit(),
            main_prompt: &main,
        };
        if prior.is_empty() {
            expand_prompt(&ctx, None, &main)
        } else {
            expand_prompt(&ctx, Some(prior), &self.prompt_string(true))
        }
    }

    /// `runOneSqlLine`: run a group of SQL text; report any error with the
    /// location prefix for the current input source. Returns 1 on error.
    fn run_one_sql_line(&mut self, conn: &mut Connection, sql: &str, startline: usize) -> i32 {
        self.open_db(conn, false);
        let resolved;
        let sql = if self.backslash {
            resolved = resolve_backslashes(sql);
            resolved.as_str()
        } else {
            sql
        };
        ext::SAFE_NOW.with(|s| s.set(self.safe_mode));
        self.begin_timer();
        let res = self.shell_exec(conn, sql);
        self.end_timer();
        if let Some(msg) = ext::SAFE_VIOLATION.with(|v| v.borrow_mut().take()) {
            eprintln!("{} {msg}", self.error_location());
            cli_exit(1);
        }
        match res {
            Ok(()) => {
                if self.count_changes {
                    println!(
                        "changes: {}   total_changes: {}",
                        self.last_changes, self.total_changes
                    );
                }
                0
            }
            Err((ty, tail)) => {
                let src = self.in_file.clone();
                let prefix = match src.as_deref() {
                    Some("cmdline") => {
                        format!(
                            "{ty} in {} command line argument:",
                            ordinal(startline as i64)
                        )
                    }
                    Some("<stdin>") | None => format!("{ty} near line {startline}:"),
                    Some(f) => format!("{ty} near line {startline} of {f}:"),
                };
                eprintln!("{prefix} {tail}");
                1
            }
        }
    }

    /// `shell_exec`: run each statement of `sql`, rendering results. On error
    /// returns `(error type, message with any source context)`.
    fn shell_exec(&mut self, conn: &mut Connection, sql: &str) -> Result<(), (String, String)> {
        let mut search_from = 0usize;
        for stmt_raw in split_statements(sql) {
            let stmt = stmt_raw.trim();
            if !has_sql_content(stmt) {
                continue;
            }
            let off = sql[search_from..]
                .find(stmt)
                .map(|p| search_from + p)
                .unwrap_or(search_from);
            search_from = off + stmt.len();
            if let Err(e) = self.run_one(conn, stmt) {
                let rest = &sql[off..];
                let prepare = self.last_prepare_failed;
                self.log_error(&e, prepare, rest, stmt);
                return Err(classify_error(rest, &e, prepare));
            }
        }
        Ok(())
    }

    fn run_one(&mut self, conn: &mut Connection, sql: &str) -> graphitesql::Result<()> {
        self.trace_begin(conn, sql);
        shellfuncs::statement_start();
        if self.scanstats != 0 {
            conn.clear_last_scan_status();
        }
        // `.scanstats vm` lists the program that runs: compiled before the
        // statement changes the schema it compiles against.
        let vm_listing = (self.scanstats == 3).then(|| scan_stats_vm_listing(conn, sql));
        let r = self.run_one_inner(conn, sql);
        self.flush_puts();
        self.last_prepare_failed = match &r {
            Ok(()) => false,
            Err(e) => prepare_failed(conn, e, sql),
        };
        let ran = !self.last_prepare_failed;
        // `.scanstats on|est`: the loop counters of the statement, after its
        // results (shell_exec's QRF_STYLE_Stats pass).
        if ran
            && matches!(self.scanstats, 1 | 2)
            && let Some(report) = conn.last_scan_status()
        {
            let bytes = qrf::scan_stats(&report, self.scanstats == 2);
            let _ = self.out.write_all(&bytes);
        }
        // `.scanstats vm`: the statement's bytecode with the run count of
        // each instruction (QRF_STYLE_StatsVm).
        if ran && let Some(Some((listing, explain))) = vm_listing {
            let report = conn
                .last_scan_status()
                .filter(|_| !explain)
                .unwrap_or_else(|| graphitesql::ScanStatusReport {
                    entries: Vec::new(),
                    total_cycles: 0,
                    n_exec: Vec::new(),
                });
            let bytes = qrf::scan_stats_vm(&report, &listing);
            let _ = self.out.write_all(&bytes);
        }
        self.trace_end(ran);
        r
    }

    fn run_one_inner(&mut self, conn: &mut Connection, sql: &str) -> graphitesql::Result<()> {
        let params = self.bind_params(sql);
        self.auto_eqp(conn, sql, &params);
        // A `PRAGMA name = value` setter must go through `execute`; see the
        // routing notes on `returns_rows`/`is_pragma_setter`.
        if returns_rows(sql) && !is_pragma_setter(sql) {
            match self.stream_query(conn, sql, &params) {
                Ok(()) => {}
                Err(graphitesql::Error::Unsupported(m)) if m.contains("use execute()") => {
                    if is_pragma(sql) {
                        // A pragma that writes: its rows come from the run.
                        let result = conn.execute_pragma(sql, &params)?;
                        self.emit_result(conn, sql, &result);
                    } else if has_returning(sql) || m.contains("SELECT whose virtual table writes")
                    {
                        // RETURNING, or a SELECT whose virtual table writes
                        // (FTS3 `optimize()`): run on the write path, its
                        // rows shown among the authorizer lines of the
                        // steps that made them.
                        let chunks = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
                        let sink = std::rc::Rc::clone(&chunks);
                        conn.set_row_hook(Some(Box::new(move || {
                            sink.borrow_mut().push(hooks::take_auth_out());
                        })));
                        let r = conn.execute_returning(sql, &params);
                        conn.set_row_hook(None);
                        let result = r?;
                        let chunks = std::mem::take(&mut *chunks.borrow_mut());
                        self.emit_result_stepped(conn, sql, &result, &chunks);
                    } else {
                        let n = conn.execute_params(sql, &params)?;
                        self.record_changes(n);
                    }
                }
                Err(e) => return Err(e),
            }
        } else if has_returning(sql) {
            // Its rows shown among the authorizer lines of the steps that
            // made them, before those of its commit (an FTS table's flush).
            let chunks = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let sink = std::rc::Rc::clone(&chunks);
            conn.set_row_hook(Some(Box::new(move || {
                sink.borrow_mut().push(hooks::take_auth_out());
            })));
            let r = conn.execute_returning(sql, &params);
            conn.set_row_hook(None);
            let result = r?;
            self.record_changes(result.rows.len());
            let chunks = std::mem::take(&mut *chunks.borrow_mut());
            self.emit_result_stepped(conn, sql, &result, &chunks);
        } else {
            if is_pragma(sql) {
                // A pragma setter on the VM returns its rows from the run.
                let result = conn.execute_pragma(sql, &params)?;
                if !result.columns.is_empty() {
                    self.emit_result(conn, sql, &result);
                    return Ok(());
                }
                if let Some(getter) = pragma_setter_result_query(sql)
                    && let Ok(result) = conn.query(&getter)
                {
                    self.emit_result(conn, sql, &result);
                }
                return Ok(());
            }
            if is_dml(sql) && !returns_rows(sql) {
                // `PRAGMA count_changes`: a DML statement may return its
                // change count as a row.
                let result = conn.execute_returning(sql, &params)?;
                self.record_changes(conn.changes() as usize);
                if !result.columns.is_empty() {
                    self.emit_result(conn, sql, &result);
                }
                return Ok(());
            }
            match conn.execute_params(sql, &params) {
                Ok(n) => {
                    if is_dml(sql) {
                        self.record_changes(n);
                    }
                    if let Some(getter) = pragma_setter_result_query(sql)
                        && let Ok(result) = conn.query(&getter)
                    {
                        self.emit_result(conn, sql, &result);
                    }
                }
                Err(graphitesql::Error::Unsupported(m)) if m.contains("use query()") => {
                    self.stream_query(conn, sql, &params)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Accumulate the row count of a DML statement into the `.changes` counters.
    fn record_changes(&mut self, n: usize) {
        self.last_changes = n as u64;
        self.total_changes += n as u64;
    }

    /// The per-statement QRF spec (`shell_exec`'s copy of `p->mode.spec`).
    fn exec_spec(&self, explain: u8) -> qrf::Spec {
        let mut spec = self.mode.spec.clone();
        let style = MODE_INFO[self.mode.e_mode as usize % MODE_INFO.len()].style;
        if self.mode.auto_screen_width {
            spec.screen_width = screen_width();
        }
        if spec.blob == qrf::BLOB_AUTO
            && !matches!(
                style,
                qrf::STYLE_JSON | qrf::STYLE_JOBJECT | qrf::STYLE_INSERT | qrf::STYLE_HTML
            )
        {
            spec.blob = match spec.text {
                qrf::TEXT_RELAXED | qrf::TEXT_SQL => qrf::BLOB_SQL,
                qrf::TEXT_JSON => qrf::BLOB_JSON,
                _ => qrf::BLOB_TEXT,
            };
        }
        spec.style = if explain > 0 && self.mode.auto_explain {
            if explain == 1 {
                qrf::STYLE_EXPLAIN
            } else {
                qrf::STYLE_EQP
            }
        } else {
            style
        };
        spec
    }

    /// Render one statement's result through the QRF and write it out.
    /// Write what `shell_putsnl()` printed while the statement ran.
    fn flush_puts(&mut self) {
        let puts = shellfuncs::take_puts();
        if !puts.is_empty() {
            let _ = self.out.write_all(&puts);
        }
    }

    /// Run a query and render its rows as they are produced (`shell_exec`'s
    /// `sqlite3_step` loop). On a run-time error the rows before it are
    /// printed, the result finished like a complete one (QRF does the same
    /// for every style), and the error returned; an error before the first
    /// row prints nothing.
    fn stream_query(
        &mut self,
        conn: &Connection,
        sql: &str,
        params: &graphitesql::Params,
    ) -> graphitesql::Result<()> {
        /// Output buffered before it is written.
        const FLUSH_AT: usize = 8192;
        let mut stmt = conn.prepare(sql)?;
        stmt.bind_params(params);
        let mut rows = stmt.query()?;
        let cols = rows.columns().to_vec();
        let explain = explain_kind(sql);
        let spec = self.exec_spec(explain);
        let jsonb = |b: &[u8]| jsonb_to_json(conn, b);
        let mut q = qrf::Qrf::new(&spec, &cols, explain, Some(&jsonb));
        q.set_str_max(conn.limit(0, -1));
        let mut n = 0usize;
        let mut vals = Vec::new();
        let err = loop {
            let step = rows.next();
            // The authorizer lines of this step follow the rows before it.
            if n > 0 && hooks::auth_pending() {
                let _ = self.out.write_all(&q.take_output());
                self.drain_auth();
            }
            match step {
                Ok(Some(row)) => {
                    if n == 0 {
                        self.flush_puts();
                        self.trace_step();
                    }
                    n += 1;
                    self.trace_rows(1);
                    vals.clear();
                    vals.extend((0..row.len()).filter_map(|i| row.get(i)));
                    q.push_row(&vals);
                    if q.out.len() >= FLUSH_AT {
                        self.flush_puts();
                        let _ = self.out.write_all(&q.take_output());
                    }
                }
                Ok(None) => break None,
                Err(e) => break Some(e),
            }
        };
        if n == 0 {
            if let Some(e) = err {
                return Err(e);
            }
            self.flush_puts();
            self.trace_step();
        }
        let (bytes, too_big) = q.finish_checked();
        self.flush_puts();
        let _ = self.out.write_all(&bytes);
        match err {
            Some(e) => Err(e),
            // QRF's output string failed (qrfStrErr).
            None if too_big => Err(graphitesql::Error::Error("string or blob too big".into())),
            None => Ok(()),
        }
    }

    /// [`emit_result`](Self::emit_result) of the rows of a statement run on
    /// the write path, with the `authorizer:` lines each step made
    /// (`chunks[i]`: those before row `i`; the rest are pending) placed
    /// as [`stream_query`](Self::stream_query) places them.
    fn emit_result_stepped(
        &mut self,
        conn: &Connection,
        sql: &str,
        result: &QueryResult,
        chunks: &[Vec<u8>],
    ) {
        let trailing = hooks::take_auth_out();
        let explain = explain_kind(sql);
        let spec = self.exec_spec(explain);
        let jsonb = |b: &[u8]| jsonb_to_json(conn, b);
        let mut q = qrf::Qrf::new(&spec, &result.columns, explain, Some(&jsonb));
        for (n, row) in result.rows.iter().enumerate() {
            if let Some(c) = chunks.get(n) {
                hooks::put_auth_out(c);
            }
            if n == 0 {
                self.flush_puts();
                self.trace_step();
            } else if hooks::auth_pending() {
                let _ = self.out.write_all(&q.take_output());
                self.drain_auth();
            }
            self.trace_rows(1);
            q.push_row(row);
        }
        hooks::put_auth_out(&trailing);
        if result.rows.is_empty() {
            self.flush_puts();
            self.trace_step();
        } else if hooks::auth_pending() {
            let _ = self.out.write_all(&q.take_output());
            self.drain_auth();
        }
        let bytes = q.finish();
        self.flush_puts();
        let _ = self.out.write_all(&bytes);
    }

    fn emit_result(&mut self, conn: &Connection, sql: &str, result: &QueryResult) {
        self.flush_puts();
        self.trace_step();
        self.trace_rows(result.rows.len());
        let explain = explain_kind(sql);
        let spec = self.exec_spec(explain);
        let bytes = format_result(conn, &spec, result, explain);
        let _ = self.out.write_all(&bytes);
    }

    /// `shellErrorLocation`.
    fn error_location(&self) -> String {
        if let Some(p) = &self.err_prefix {
            return p.clone();
        }
        match self.in_file.as_deref() {
            None | Some("<stdin>") => format!("line {}:", self.lineno),
            Some(f) => format!("{f}:{}:", self.lineno),
        }
    }

    /// `dotCmdError`.
    fn dot_cmd_error(&self, i_arg: Option<usize>, brief: Option<&str>, detail: Option<&str>) {
        let loc = self.error_location();
        if let (Some(brief), Some(i)) = (brief, i_arg)
            && i < self.dot.args.len()
        {
            let i = self.dot.ofst[i];
            let n_prompt = brief.len() + 5;
            eprintln!("{loc} {}", self.dot.orig);
            if i > n_prompt {
                eprintln!("{loc} {:w$}{brief} ---^", "", w = 1 + i - n_prompt);
            } else {
                eprintln!("{loc} {:w$}^--- {brief}", "", w = i);
            }
        }
        if let Some(d) = detail {
            eprintln!("{loc} {d}");
        }
    }

    /// `failIfSafeMode`: in safe mode, report and exit.
    fn fail_if_safe_mode(&self, msg: &str) {
        if self.safe_mode {
            eprintln!("{} {msg}", self.error_location());
            cli_exit(1);
        }
    }

    /// `do_meta_command`: run a dot-command. Returns 0 (ok), 1 (error) or 2
    /// (exit).
    fn do_meta_command(&mut self, conn: &mut Connection, line: &str) -> i32 {
        self.dot = parse_dot_args(line);
        let args = self.dot.args.clone();
        if args.is_empty() {
            return 0;
        }
        let Some(full) = cmds::resolve(args[0].as_str()) else {
            eprintln!(
                "Error: unknown command or invalid arguments:  \"{}\". Enter \".help\" for help",
                args[0]
            );
            self.safe_mode = self.safe_mode_persist;
            return 1;
        };
        let cmd = full;
        let n = cmd.len();
        let c = cmd.as_bytes()[0];
        let pre = |f: &str| f.starts_with(cmd);
        let n_arg = args.len();
        let mut rc = 0;
        if cmds::needs_db(full) {
            self.open_db(conn, false);
        }
        self.in_dot_cmd = true;
        if let Some(r) = self.dot_cmd_ext(conn, full, &args) {
            self.in_dot_cmd = false;
            if r == -1 {
                // `.nonce` accepted: skip the safe-mode reset below.
                return 0;
            }
            self.safe_mode = self.safe_mode_persist;
            return r;
        }
        if c == b'b' && n >= 3 && pre("bail") {
            if n_arg == 2 {
                self.bail = boolean_value(&args[1]);
            } else {
                eprintln!("Usage: .bail on|off");
                rc = 1;
            }
        } else if c == b'b' && n >= 3 && (pre("backup") || pre("save")) || cmd == "save" {
            self.fail_if_safe_mode(&format!("cannot run .{cmd} in safe mode"));
            match args.get(1..).filter(|a| !a.is_empty()) {
                None => {
                    eprintln!("Usage: .backup ?DB? FILENAME");
                    rc = 1;
                }
                Some(rest) => {
                    let file = rest.last().unwrap();
                    match conn.serialize() {
                        Ok(bytes) => {
                            if let Err(e) = std::fs::write(file, &bytes) {
                                eprintln!("Error: cannot open \"{file}\": {e}");
                                rc = 1;
                            }
                        }
                        Err(e) => {
                            eprintln!("Error: {e}");
                            rc = 1;
                        }
                    }
                }
            }
        } else if c == b'c' && n >= 3 && pre("changes") {
            if n_arg == 2 {
                self.count_changes = boolean_value(&args[1]);
            } else {
                eprintln!("Usage: .changes on|off");
                rc = 1;
            }
        } else if c == b'c' && n >= 3 && pre("check") {
            rc = self.dot_cmd_check();
        } else if c == b'd' && n > 1 && pre("databases") {
            if let Ok(r) = conn.query("PRAGMA database_list") {
                for row in &r.rows {
                    let name = match row.get(1) {
                        Some(Value::Text(s)) => s.as_str().to_string(),
                        _ => String::new(),
                    };
                    let file = match row.get(2) {
                        Some(Value::Text(s)) if !s.is_empty() => s.as_str().to_string(),
                        _ => String::from("\"\""),
                    };
                    let _ = writeln!(self.out, "{name}: {file} r/w");
                }
            }
        } else if c == b'd' && pre("dump") {
            rc = self.dot_cmd_dump(conn, &args);
        } else if c == b'e' && pre("echo") {
            if n_arg == 2 {
                if boolean_value(&args[1]) {
                    self.mode.m_flags |= MFLG_ECHO;
                } else {
                    self.mode.m_flags &= !MFLG_ECHO;
                }
            } else {
                eprintln!("Usage: .echo on|off");
                rc = 1;
            }
        } else if cmd == "elseif" {
            rc = self.dot_cmd_elseif(conn);
        } else if cmd == "else" {
            rc = self.dot_cmd_else();
        } else if cmd == "endif" {
            rc = self.dot_cmd_endif();
        } else if c == b'e' && pre("exit") {
            let code = if n_arg >= 2 {
                integer_value(&args[1]) as i32
            } else {
                0
            };
            if n_arg >= 2 {
                cli_exit(code);
            }
            return 2;
        } else if c == b'h' && pre("headers") {
            if n_arg == 2 {
                if args[1] == "always" {
                    self.mode.spec.titles = qrf::ALWAYS;
                } else {
                    self.mode.spec.titles = if boolean_value(&args[1]) {
                        qrf::YES
                    } else {
                        qrf::NO
                    };
                }
                self.mode.m_flags |= MFLG_HDR;
                self.mode.spec.title = MODE_INFO[self.mode.e_mode as usize].hdr;
            } else {
                eprintln!("Usage: .headers off|on|always");
                rc = 1;
            }
        } else if c == b'h' && pre("help") {
            print_help();
        } else if c == b'l' && n >= 5 && pre("limits") {
            rc = self.dot_cmd_limits(conn, &args);
        } else if cmd == "if" {
            rc = self.dot_cmd_if(conn);
        } else if c == b'i' && pre("import") {
            self.fail_if_safe_mode("cannot run .import in safe mode");
            rc = self.import(conn, &args);
        } else if c == b'i' && (pre("indices") || pre("indexes")) {
            rc = self.dot_cmd_indexes(conn, &args);
        } else if c == b'm' && pre("mode") {
            rc = self.dot_cmd_mode();
        } else if c == b'n' && pre("nullvalue") {
            if n_arg == 2 {
                self.mode.spec.null = Some(args[1].clone());
            } else {
                eprintln!("Usage: .nullvalue STRING");
                rc = 1;
            }
        } else if c == b'o' && n >= 2 && (pre("output") || pre("once")) {
            rc = self.set_output(cmd, &args);
        } else if c == b'p' && n >= 3 && pre("print") {
            let _ = writeln!(self.out, "{}", args[1..].join(" "));
        } else if c == b'p' && pre("prompt") {
            if n_arg >= 2 {
                PROMPTS.with(|x| x.borrow_mut()[0] = Some(args[1].clone()));
            }
            if n_arg >= 3 {
                PROMPTS.with(|x| x.borrow_mut()[1] = Some(args[2].clone()));
            }
        } else if c == b'q' && pre("quit") {
            return 2;
        } else if c == b'r' && n == 4 && cmd == "read" {
            rc = self.dot_cmd_read(conn, &args);
        } else if cmd == "safe" {
            rc = self.dot_cmd_safe(conn);
        } else if c == b's' && pre("schema") {
            rc = self.dot_cmd_schema(conn, &args);
        } else if c == b's' && pre("separator") {
            if !(2..=3).contains(&n_arg) {
                eprintln!("Usage: .separator COL ?ROW?");
                rc = 1;
            }
            if n_arg >= 2 {
                self.mode.spec.col_sep = Some(args[1].clone());
            }
            if n_arg >= 3 {
                self.mode.spec.row_sep = Some(args[2].clone());
            }
        } else if c == b's' && pre("show") {
            if n_arg != 1 {
                eprintln!("Usage: .show");
                rc = 1;
            } else {
                self.show_settings();
            }
        } else if c == b't' && n > 1 && pre("tables") {
            rc = self.dot_cmd_tables(conn, &args);
        } else if cmd == "testcase" {
            rc = self.dot_cmd_testcase();
        } else if c == b'v' && pre("version") {
            let _ = writeln!(
                self.out,
                "SQLite {} {}",
                graphitesql::TARGET_SQLITE_VERSION,
                graphitesql::TARGET_SQLITE_SOURCE_ID
            );
        } else if c == b'w' && pre("width") {
            self.mode.spec.widths = args[1..]
                .iter()
                .map(|a| integer_value(a).clamp(-qrf::MAX_WIDTH, qrf::MAX_WIDTH) as i16)
                .collect();
        } else {
            eprintln!(
                "Error: unknown command or invalid arguments:  \"{cmd}\". Enter \".help\" for help"
            );
            rc = 1;
        }
        if self.n_pop_output && !matches!(cmd, "once") {
            // `.once` takes effect for the next SQL, not this command.
        }
        self.in_dot_cmd = false;
        self.safe_mode = self.safe_mode_persist;
        rc
    }

    /// `.mode` (`dotCmdMode`).
    fn dot_cmd_mode(&mut self) -> i32 {
        let args = self.dot.args.clone();
        let n_arg = args.len();
        let mut i_mode: Option<usize> = None;
        let mut chng = false;
        let mut b_all = false;
        let mut i = 1;
        macro_rules! need_arg {
            () => {
                if i + 1 >= n_arg {
                    self.dot_cmd_error(Some(i), Some("missing argument"), None);
                    return 1;
                }
            };
        }
        while i < n_arg {
            let raw = args[i].as_str();
            let z = if raw.starts_with("--") {
                &raw[1..]
            } else {
                raw
            };
            let found = if !z.starts_with('-') && i_mode.is_none() {
                self.mode_find(raw)
            } else {
                None
            };
            if let Some(e) = found {
                i_mode = Some(i);
                self.mode_change(e);
                if i + 1 < n_arg && !args[i + 1].starts_with('-') {
                    i += 1;
                    self.mode.spec.table_name = Some(args[i].clone());
                }
                chng = true;
            } else if option_match(z, "align") {
                need_arg!();
                i += 1;
                let mut n_err = 0;
                self.mode.spec.aligns = args[i]
                    .bytes()
                    .take(0x3fff)
                    .map(|c| match c {
                        b'l' | b'L' => qrf::ALIGN_LEFT,
                        b'c' | b'C' => qrf::ALIGN_CENTER,
                        b'r' | b'R' => qrf::ALIGN_RIGHT,
                        _ => {
                            n_err += 1;
                            0
                        }
                    })
                    .collect();
                chng = true;
                if n_err > 0 {
                    self.dot_cmd_error(
                        Some(i),
                        Some("bad alignment string"),
                        Some("Should contain only characters L, C, and R."),
                    );
                    return 1;
                }
            } else if z == "-blob" || z == "-blob-quote" {
                i += 1;
                if i >= n_arg {
                    self.dot_cmd_error(Some(i - 1), Some("missing argument"), None);
                    return 1;
                }
                match pick_str(
                    &args[i],
                    &["auto", "text", "sql", "hex", "tcl", "json", "size"],
                ) {
                    Ok(k) => self.mode.spec.blob = k as u8,
                    Err(e) => self.dot_cmd_error(Some(i), Some("unknown blob format"), Some(&e)),
                }
                chng = true;
            } else if option_match(z, "border") {
                i += 1;
                if i >= n_arg {
                    self.dot_cmd_error(Some(i - 1), Some("missing argument"), None);
                    return 1;
                }
                match pick_str(&args[i], &["auto", "off", "on"]) {
                    Ok(k) => self.mode.spec.border = k as u8,
                    Err(e) => self.dot_cmd_error(Some(i), Some("unknown border"), Some(&e)),
                }
                chng = true;
            } else if let Ok(k) = pick_str(
                z,
                &["-charlimit", "-linelimit", "-titlelimit", "-multiinsert"],
            ) {
                need_arg!();
                i += 1;
                let w = integer_value(&args[i]);
                let s = &mut self.mode.spec;
                match k {
                    0 => s.char_limit = w.clamp(0, i32::MAX as i64) as i32,
                    1 => s.line_limit = w.clamp(0, 0x7fff) as i32,
                    2 => s.title_limit = w.clamp(0, 0x7fff) as i32,
                    _ => s.multi_insert = w.clamp(0, i32::MAX as i64) as u32,
                }
                chng = true;
            } else if let Ok(k) = pick_str(z, &["-tablename", "-rowsep", "-colsep", "-null"]) {
                need_arg!();
                i += 1;
                let v = Some(args[i].clone());
                let s = &mut self.mode.spec;
                match k {
                    0 => s.table_name = v,
                    1 => s.row_sep = v,
                    2 => s.col_sep = v,
                    _ => s.null = v,
                }
                chng = true;
            } else if option_match(z, "escape") {
                i += 1;
                if i >= n_arg {
                    self.dot_cmd_error(Some(i - 1), Some("missing argument"), None);
                    return 1;
                }
                match pick_str(&args[i], &ESC_NAMES) {
                    Ok(k) => self.mode.spec.esc = k as u8,
                    Err(e) => {
                        self.dot_cmd_error(Some(i), Some("unknown escape type"), Some(&e));
                        return 1;
                    }
                }
                chng = true;
            } else if option_match(z, "limits") {
                i += 1;
                if i >= n_arg {
                    self.dot_cmd_error(Some(i - 1), Some("missing argument"), None);
                    return 1;
                }
                if !self.mode_set_limit(Some(&args[i])) {
                    self.dot_cmd_error(
                        Some(i),
                        Some("bad argument"),
                        Some("Should be \"on\" or \"off\" or \"L,C,T\" where L, C, and T are unsigned integers"),
                    );
                    return 1;
                }
                chng = true;
            } else if option_match(z, "list") {
                let mut s = String::from("available modes:");
                for m in &MODE_INFO {
                    s.push(' ');
                    s.push_str(m.name);
                }
                for (t, _) in &self.saved_modes {
                    s.push(' ');
                    s.push_str(t);
                }
                s.push_str(" batch tty\n");
                let _ = self.out.write_all(s.as_bytes());
                chng = true;
            } else if option_match(z, "once") {
                if !self.n_pop_mode {
                    self.mode_stack.push(self.mode.clone());
                    self.n_pop_mode = true;
                }
            } else if option_match(z, "noquote") {
                self.mode.spec.text = qrf::TEXT_PLAIN;
                self.mode.spec.blob = qrf::BLOB_AUTO;
                chng = true;
            } else if option_match(z, "quote") {
                const Q: [&str; 12] = [
                    "off", "on", "sql", "csv", "html", "tcl", "json", "relaxed", "no", "yes", "0",
                    "1",
                ];
                let zq = args.get(i + 1);
                let mut k = zq.and_then(|q| Q.iter().position(|x| x == q));
                if let Some(kk) = k {
                    i += 1;
                    if kk >= 8 {
                        k = Some(kk & 1);
                    }
                } else if let Some(q) = zq
                    && !q.starts_with('-')
                    && (i_mode.is_some() || self.mode_find(q).is_none())
                {
                    let e = pick_str(q, &Q[..8]).unwrap_err();
                    self.dot_cmd_error(Some(i + 1), Some("unknown"), Some(&e));
                    return 1;
                } else {
                    k = Some(1);
                }
                let s = &mut self.mode.spec;
                match k.unwrap_or(1) {
                    1 => {
                        s.null = Some(String::from("NULL"));
                        s.text = qrf::TEXT_SQL;
                    }
                    2 => s.text = qrf::TEXT_SQL,
                    3 => s.text = qrf::TEXT_CSV,
                    4 => s.text = qrf::TEXT_HTML,
                    5 => s.text = qrf::TEXT_TCL,
                    6 => s.text = qrf::TEXT_JSON,
                    7 => s.text = qrf::TEXT_RELAXED,
                    _ => s.text = qrf::TEXT_PLAIN,
                }
                chng = true;
            } else if option_match(z, "ifmt") || option_match(z, "fpfmt") {
                let is_int = option_match(z, "ifmt");
                need_arg!();
                i += 1;
                let a = &args[i];
                if a.is_empty() || a == "auto" {
                    if is_int {
                        self.mode.spec.ifmt = None;
                    } else {
                        self.mode.spec.fpfmt = None;
                    }
                } else if qrf::ckformat(a) != if is_int { 1 } else { 2 } {
                    self.dot_cmd_error(
                        Some(i),
                        Some(if is_int {
                            "not a valid integer format"
                        } else {
                            "not a valid floating-point format"
                        }),
                        None,
                    );
                    return 1;
                } else if is_int {
                    self.mode.spec.ifmt = Some(a.clone());
                } else {
                    self.mode.spec.fpfmt = Some(a.clone());
                }
                chng = true;
            } else if option_match(z, "reset") {
                let e = self.mode.e_mode;
                let echo = self.mode.m_flags & MFLG_ECHO;
                self.mode.reset();
                self.mode_change(e);
                self.mode.m_flags = echo;
                chng = true;
            } else if option_match(z, "rowcount") {
                need_arg!();
                i += 1;
                self.mode.spec.row_count = if boolean_value(&args[i]) {
                    qrf::YES
                } else {
                    qrf::NO
                };
                chng = true;
            } else if option_match(z, "screenwidth") || option_match(z, "sw") {
                i += 1;
                if i >= n_arg {
                    self.dot_cmd_error(Some(i - 1), Some("missing argument"), None);
                    return 1;
                }
                match args[i].as_str() {
                    "off" => {
                        self.mode.auto_screen_width = false;
                        self.mode.spec.screen_width = 0;
                    }
                    "auto" => self.mode.auto_screen_width = true,
                    a => {
                        self.mode.auto_screen_width = false;
                        self.mode.spec.screen_width =
                            integer_value(a).clamp(0, qrf::MAX_WIDTH) as i32;
                    }
                }
                chng = true;
            } else if option_match(z, "tag") {
                need_arg!();
                i += 1;
                let tag = args[i].clone();
                if tag.is_empty() || tag.starts_with('-') {
                    self.dot_cmd_error(Some(i), Some("invalid mode tag"), None);
                    return 1;
                }
                if self.mode_find(&tag).is_some() {
                    self.dot_cmd_error(Some(i), Some("mode already exists"), None);
                    return 1;
                }
                if self.saved_modes.len() >= MODE_N_USER {
                    self.dot_cmd_error(Some(i - 1), Some("cannot add more modes"), None);
                    return 1;
                }
                self.saved_modes.push((tag, self.mode.clone()));
                chng = true;
            } else if option_match(z, "textjsonb") {
                need_arg!();
                i += 1;
                self.mode.spec.text_jsonb = if boolean_value(&args[i]) {
                    qrf::YES
                } else {
                    qrf::NO
                };
                chng = true;
            } else if option_match(z, "titles") || option_match(z, "title") {
                need_arg!();
                i += 1;
                let choices = [
                    "off", "on", "always", "auto", "plain", "sql", "csv", "html", "tcl", "json",
                ];
                let k = match pick_str(&args[i], &choices) {
                    Ok(k) => k,
                    Err(e) => {
                        self.dot_cmd_error(Some(i), Some("bad --titles value"), Some(&e));
                        return 1;
                    }
                };
                self.mode.m_flags &= !MFLG_HDR;
                let info = &MODE_INFO[self.mode.e_mode as usize];
                if k <= 2 {
                    self.mode.spec.titles = qrf::NO + k as u8;
                } else if k == 3 {
                    self.mode.spec.title = info.hdr;
                    self.mode.spec.titles = info.b_hdr;
                } else {
                    self.mode.spec.title = (k - 4) as u8 + qrf::TEXT_PLAIN;
                    if self.mode.spec.titles == qrf::NO {
                        self.mode.spec.titles = qrf::ALWAYS;
                    }
                }
                chng = true;
            } else if option_match(z, "widths") || option_match(z, "width") {
                need_arg!();
                i += 1;
                let zw = args[i].as_bytes();
                let mut widths = Vec::new();
                let mut p = 0;
                while p < zw.len() && zw[p].is_ascii_whitespace() {
                    p += 1;
                }
                while p < zw.len() {
                    let neg = zw[p] == b'-' && zw.get(p + 1).is_some_and(u8::is_ascii_digit);
                    let mut k = neg as usize;
                    let mut w: i64 = 0;
                    let mut nd = 0;
                    while p + k < zw.len() && zw[p + k].is_ascii_digit() {
                        w = w * 10 + (zw[p + k] - b'0') as i64;
                        if w > qrf::MAX_WIDTH {
                            self.dot_cmd_error(
                                Some(i + 1),
                                Some("width too big"),
                                Some(&format!("Maximum column width is {}", qrf::MAX_WIDTH)),
                            );
                            return 1;
                        }
                        nd += 1;
                        k += 1;
                    }
                    if nd == 0 {
                        self.dot_cmd_error(
                            Some(i + 1),
                            Some("syntax error"),
                            Some("should be a comma-separated list if integers"),
                        );
                        return 1;
                    }
                    widths.push(if neg { -w } else { w } as i16);
                    p += k;
                    if p < zw.len() && zw[p] == b',' {
                        p += 1;
                    }
                    while p < zw.len() && zw[p].is_ascii_whitespace() {
                        p += 1;
                    }
                }
                self.mode.spec.widths = widths;
                chng = true;
            } else if option_match(z, "wrap") {
                need_arg!();
                i += 1;
                self.mode.spec.wrap =
                    integer_value(&args[i]).clamp(-qrf::MAX_WIDTH, qrf::MAX_WIDTH) as i32;
                chng = true;
            } else if option_match(z, "ww") {
                self.mode.spec.word_wrap = qrf::YES;
                chng = true;
            } else if option_match(z, "wordwrap") {
                need_arg!();
                i += 1;
                self.mode.spec.word_wrap = if boolean_value(&args[i]) {
                    qrf::YES
                } else {
                    qrf::NO
                };
                chng = true;
            } else if option_match(z, "v") || option_match(z, "verbose") {
                b_all = true;
            } else if z.starts_with('-') {
                self.dot_cmd_error(
                    Some(i),
                    Some("bad option"),
                    Some("Use \".help .mode\" for more info"),
                );
                return 1;
            } else {
                self.dot_cmd_error(
                    Some(i),
                    Some(if i_mode.is_some() {
                        "bad argument"
                    } else {
                        "unknown mode"
                    }),
                    Some("Use \".help .mode\" for more info"),
                );
                return 1;
            }
            i += 1;
        }
        if !chng || b_all {
            let d = self.mode_description(b_all);
            let _ = writeln!(self.out, ".mode {d}");
        }
        0
    }

    /// The text after `.mode ` describing the current settings.
    fn mode_description(&self, b_all: bool) -> String {
        let m = &self.mode;
        let s = &m.spec;
        let pi = &MODE_INFO[m.e_mode as usize];
        let mut d = String::new();
        if self.n_pop_mode {
            d.push_str("--once ");
        }
        d.push_str(pi.name);
        if b_all || (!s.aligns.is_empty() && pi.cx == 2) {
            d.push_str(" --align \"");
            for a in &s.aligns {
                d.push(b"LLCR"[(*a & 3) as usize] as char);
            }
            d.push('"');
        }
        if b_all || (s.border == qrf::NO) != (pi.flg & 1 != 0) {
            d.push_str(if s.border == qrf::NO {
                " --border off"
            } else {
                " --border on"
            });
        }
        if b_all || s.blob != qrf::BLOB_AUTO {
            const B: [&str; 7] = ["auto", "text", "sql", "hex", "tcl", "json", "size"];
            d.push_str(" --blob-quote ");
            d.push_str(B[s.blob as usize % 7]);
        }
        let c_string = |z: &str| {
            let mut v = Vec::new();
            tcl_string(z.as_bytes(), &mut v);
            String::from_utf8_lossy(&v).into_owned()
        };
        let setting = MODE_STR[pi.csep as usize];
        if b_all || setting.is_some_and(|z| Some(z) != s.col_sep.as_deref()) {
            d.push_str(" --colsep ");
            d.push_str(&c_string(s.col_sep.as_deref().unwrap_or("")));
        }
        if b_all || s.esc != qrf::ESC_AUTO {
            d.push_str(" --escape ");
            d.push_str(ESC_NAMES[s.esc as usize % 4]);
        }
        if b_all || s.fpfmt.is_some() {
            d.push_str(" --fpfmt ");
            d.push_str(s.fpfmt.as_deref().unwrap_or("auto"));
        }
        if b_all || s.ifmt.is_some() {
            d.push_str(" --ifmt ");
            d.push_str(s.ifmt.as_deref().unwrap_or("auto"));
        }
        if b_all
            || (s.line_limit > 0 && pi.cx > 0)
            || s.char_limit > 0
            || (s.title_limit > 0 && pi.cx > 0)
        {
            if s.line_limit == 0 && s.char_limit == 0 && s.title_limit == 0 {
                d.push_str(" --limits off");
            } else if s.line_limit == DFLT_LINE_LIMIT
                && s.char_limit == DFLT_CHAR_LIMIT
                && s.title_limit == DFLT_TITLE_LIMIT
            {
                d.push_str(" --limits on");
            } else {
                d.push_str(&format!(
                    " --limits {},{},{}",
                    s.line_limit, s.char_limit, s.title_limit
                ));
            }
        }
        if b_all {
            d.push_str(&format!(" --multiinsert {}", s.multi_insert));
        }
        let setting = MODE_STR[pi.null as usize];
        if b_all || setting.is_some_and(|z| Some(z) != s.null.as_deref()) {
            d.push_str(" --null ");
            d.push_str(&c_string(s.null.as_deref().unwrap_or("")));
        }
        if b_all || (pi.text != s.text && (pi.text > 1 || s.text > 1)) {
            d.push_str(" --quote ");
            d.push_str(QUOTE_NAMES[s.text as usize % 8]);
        }
        if b_all || ((s.row_count == qrf::YES) != (pi.flg & 4 != 0)) {
            d.push_str(if s.row_count == qrf::YES {
                " --rowcount on"
            } else {
                " --rowcount off"
            });
        }
        let setting = MODE_STR[pi.rsep as usize];
        if b_all || setting.is_some_and(|z| Some(z) != s.row_sep.as_deref()) {
            d.push_str(" --rowsep ");
            d.push_str(&c_string(s.row_sep.as_deref().unwrap_or("")));
        }
        if b_all || (pi.cx != 0 && (s.screen_width > 0 || m.auto_screen_width)) {
            if m.auto_screen_width {
                d.push_str(" --sw auto");
            } else {
                d.push_str(&format!(" --sw {}", s.screen_width));
            }
        }
        if b_all || m.e_mode == MODE_INSERT {
            d.push_str(" --tablename ");
            d.push_str(&c_string(s.table_name.as_deref().unwrap_or("")));
        }
        if b_all || s.text_jsonb != 0 {
            d.push_str(if s.text_jsonb == qrf::YES {
                " --textjsonb on"
            } else {
                " --textjsonb off"
            });
        }
        let k = self.mode_title_dsply(b_all);
        match k {
            1 => d.push_str(" --titles off"),
            2 => d.push_str(" --titles on"),
            3 => d.push_str(" --titles always"),
            4 | 5 => {
                const T: [&str; 6] = ["plain", "sql", "csv", "html", "tcl", "json"];
                d.push_str(" --titles ");
                d.push_str(T[(s.title as usize).saturating_sub(1) % 6]);
                if k == 5 {
                    d.push_str(" --titles always");
                }
            }
            _ => {}
        }
        if !s.widths.is_empty() && (b_all || pi.cx == 2) {
            let w: Vec<String> = s.widths.iter().map(|w| w.to_string()).collect();
            d.push_str(" --widths ");
            d.push_str(&w.join(","));
        } else if b_all {
            d.push_str(" --widths \"\"");
        }
        if b_all || (pi.cx > 0 && s.word_wrap != 0) {
            if b_all {
                d.push_str(if s.word_wrap == qrf::YES {
                    " --wordwrap on"
                } else {
                    " --wordwrap off"
                });
            }
            if s.wrap != 0 {
                d.push_str(&format!(" --wrap {}", s.wrap));
            }
            if !b_all {
                d.push_str(" --ww");
            }
        }
        d
    }

    /// `modeTitleDsply`.
    fn mode_title_dsply(&self, b_all: bool) -> u32 {
        let pi = &MODE_INFO[self.mode.e_mode as usize];
        let mut bt = self.mode.spec.titles;
        let mut et = self.mode.spec.title;
        let bh = pi.b_hdr;
        let eh = pi.hdr;
        let mut v: u64 = 0x0133_0133_1122_0102;
        if bh == 0 {
            return 0;
        }
        if et == 0 {
            et = eh;
        }
        if bt == 0 {
            bt = bh;
        }
        if et != eh {
            v >>= 32;
        }
        if bt != bh {
            v >>= 16;
        }
        if bt < 2 {
            v >>= 8;
        }
        if !b_all {
            v >>= 4;
        }
        let mut v = (v & 3) as u32;
        if self.mode.spec.titles == qrf::ALWAYS {
            if v == 3 {
                v = 5;
            }
            if v == 2 {
                v = 3;
            }
        } else if v == 3 {
            v = 4;
        }
        v
    }

    /// `.output` / `.once`.
    fn set_output(&mut self, cmd: &str, args: &[String]) -> i32 {
        let once = cmd.starts_with("on");
        self.fail_if_safe_mode(&format!("cannot run .{cmd} in safe mode"));
        let target = args[1..].iter().find(|a| !a.starts_with('-'));
        self.pop_output();
        match target.map(String::as_str) {
            None | Some("stdout") => {
                if once {
                    eprintln!("Usage: .once FILE");
                    return 1;
                }
                self.out = Sink::Stdout;
                self.out_name.clear();
            }
            Some("off") => {
                if let Ok(f) = File::create("/dev/null") {
                    self.out = Sink::File(f);
                }
                self.out_name = String::from("off");
            }
            Some(file) => match File::create(file) {
                Ok(f) => {
                    self.out = Sink::File(f);
                    self.out_name = file.to_string();
                    self.n_pop_output = once;
                }
                Err(_) => {
                    eprintln!("Error: cannot write to \"{file}\"");
                    self.out = Sink::Stdout;
                    self.out_name.clear();
                    return 1;
                }
            },
        }
        0
    }

    /// `.show`.
    fn show_settings(&mut self) {
        let stats = self.stats_setting();
        let m = &self.mode;
        let s = &m.spec;
        let azbool = ["off", "on"];
        let c_string = |z: &str| {
            let mut v = Vec::new();
            tcl_string(z.as_bytes(), &mut v);
            String::from_utf8_lossy(&v).into_owned()
        };
        let mut buf = String::new();
        let mut line = |k: &str, v: &str| {
            buf.push_str(&format!("{k:>12.12}: {v}\n"));
        };
        line("echo", azbool[(m.m_flags & MFLG_ECHO != 0) as usize]);
        line(
            "eqp",
            ["off", "on", "trigger", "full"][(m.auto_eqp & 3) as usize],
        );
        line("explain", if m.auto_explain { "auto" } else { "off" });
        line(
            "headers",
            if s.titles == qrf::ALWAYS {
                "always"
            } else {
                azbool[(s.titles == qrf::YES) as usize]
            },
        );
        line("mode", MODE_INFO[m.e_mode as usize].name);
        line("nullvalue", &c_string(s.null.as_deref().unwrap_or("")));
        line(
            "output",
            if self.out_name.is_empty() {
                "stdout"
            } else {
                &self.out_name
            },
        );
        line(
            "colseparator",
            &c_string(s.col_sep.as_deref().unwrap_or("")),
        );
        line(
            "rowseparator",
            &c_string(s.row_sep.as_deref().unwrap_or("")),
        );
        line("stats", stats.trim_start());
        let mut w = String::new();
        for x in &s.widths {
            w.push_str(&format!("{x} "));
        }
        line("width", &w);
        line("filename", &self.filename);
        let _ = self.out.write_all(buf.as_bytes());
    }

    /// Run a name-listing query in `split` mode (`.tables`, `.indexes`).
    fn run_split(&mut self, conn: &Connection, sql: &str) {
        let saved = self.mode.clone();
        self.mode_change(MODE_SPLIT);
        if let Ok(r) = conn.query(sql) {
            self.emit_result(conn, sql, &r);
        }
        self.mode = saved;
    }

    /// `.tables ?PATTERN?`.
    fn dot_cmd_tables(&mut self, conn: &Connection, args: &[String]) -> i32 {
        let mut sql = String::new();
        let dbs: Vec<String> = conn
            .query("PRAGMA database_list")
            .map(|r| {
                r.rows
                    .iter()
                    .filter_map(|row| match row.get(1) {
                        Some(Value::Text(t)) => Some(t.as_str().to_string()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_else(|_| vec![String::from("main")]);
        for db in &dbs {
            if !sql.is_empty() {
                sql.push_str(" UNION ALL ");
            }
            if db.eq_ignore_ascii_case("main") {
                sql.push_str("SELECT name FROM ");
            } else {
                sql.push_str(&format!(
                    "SELECT '{}'||'.'||name FROM ",
                    db.replace('\'', "''")
                ));
            }
            sql.push_str(&format!(
                "\"{}\".sqlite_schema WHERE type IN ('table','view')   AND name NOT LIKE 'sqlite__%' ESCAPE '_'",
                db.replace('"', "\"\"")
            ));
            if let Some(p) = args.get(1) {
                sql.push_str(&format!(" AND name LIKE '{}'", p.replace('\'', "''")));
            }
        }
        sql.push_str(" ORDER BY 1");
        self.run_split(conn, &sql);
        0
    }

    /// `.indexes ?PATTERN?` (with `--all`, `--sys`, `--expr`).
    fn dot_cmd_indexes(&mut self, conn: &Connection, args: &[String]) -> i32 {
        let mut all = false;
        let mut sys = false;
        let mut expr = false;
        let mut debug = false;
        let mut pattern: Option<&str> = None;
        for (i, a) in args.iter().enumerate().skip(1) {
            if let Some(z) = a.strip_prefix('-') {
                let z = z.strip_prefix('-').unwrap_or(z);
                match z {
                    "all" | "a" => all = true,
                    "sys" => {
                        sys = true;
                        all = false;
                    }
                    "expr" => {
                        expr = true;
                        all = false;
                    }
                    "debug" => debug = true,
                    _ => {
                        self.dot_cmd_error(Some(i), Some("unknown option"), None);
                        return 1;
                    }
                }
            } else if pattern.is_none() {
                pattern = Some(a);
            } else {
                self.dot_cmd_error(Some(i), Some("unknown argument"), None);
                return 1;
            }
        }
        let mut sql = String::from(
            "SELECT if(t.schema='main',i.name,t.schema||'.'||i.name)\nFROM pragma_table_list t, pragma_index_list(t.name,t.schema) i\n",
        );
        let mut sep = "WHERE";
        if expr {
            all = false;
            sql.push_str(&format!(
                "{sep} (EXISTS(SELECT 1 FROM pragma_index_xinfo(i.name) WHERE cid=-2)\n       OR\n       EXISTS(SELECT cid FROM pragma_table_xinfo(t.name) WHERE hidden=2 INTERSECT  SELECT cid FROM pragma_index_info(i.name)))\n"
            ));
            sep = "AND";
        }
        if sys {
            sql.push_str(&format!(
                "{sep} i.name LIKE 'sqlite__autoindex__%' ESCAPE '_'\n"
            ));
            sep = "AND";
        } else if !all {
            sql.push_str(&format!("{sep} i.name NOT LIKE 'sqlite__%' ESCAPE '_'\n"));
            sep = "AND";
        }
        if let Some(p) = pattern {
            sql.push_str(&format!(
                "{sep} i.name LIKE '%{}%'\n",
                p.replace('\'', "''")
            ));
        }
        sql.push_str("ORDER BY 1");
        if debug {
            println!("{sql};");
        } else {
            // The engine's `pragma_index_list(T,'temp')` errors when no temp
            // schema exists yet (SQLite's is always present), so only join the
            // schemas that are actually attached.
            let exec_sql = sql.replacen(
                "FROM pragma_table_list t,",
                "FROM (SELECT * FROM pragma_table_list WHERE schema IN (SELECT name FROM pragma_database_list)) t,",
                1,
            );
            self.run_split(conn, &exec_sql);
        }
        0
    }

    /// `.schema ?--indent? ?--nosys? ?PATTERN?`.
    fn dot_cmd_schema(&mut self, conn: &Connection, args: &[String]) -> i32 {
        let mut name: Option<&str> = None;
        let mut nosys = false;
        let mut debug = false;
        let mut indent = false;
        for a in &args[1..] {
            if option_match(a, "indent") {
                indent = true;
            } else if option_match(a, "debug") {
                debug = true;
            } else if option_match(a, "nosys") {
                nosys = true;
            } else if a.starts_with('-') {
                eprintln!("Unknown option: \"{a}\"");
                return 1;
            } else if name.is_none() {
                name = Some(a);
            } else {
                eprintln!("Usage: .schema ?--indent? ?--nosys? ?LIKE-PATTERN?");
                return 1;
            }
        }
        let mut out = Vec::new();
        if let Some(z) = name {
            let lz = z.to_ascii_lowercase();
            let is_schema = matches!(
                lz.as_str(),
                "sqlite_master" | "sqlite_schema" | "sqlite_temp_master" | "sqlite_temp_schema"
            );
            if is_schema {
                let temp = if lz.starts_with("sqlite_t") {
                    "temp."
                } else {
                    ""
                };
                out.extend_from_slice(
                    format!(
                        "CREATE TABLE {temp}sqlite_schema (\n  type text,\n  name text,\n  tbl_name text,\n  rootpage integer,\n  sql text\n);\n"
                    )
                    .as_bytes(),
                );
            }
        }
        // With --indent, `shell_format_schema` turns a NULL `sql` (an automatic
        // index) into '', which passes the C shell's `sql IS NOT NULL` filter
        // and prints as an empty line.
        let mut sql = String::from(if indent {
            "SELECT type, name, tbl_name, sql FROM sqlite_schema WHERE 1"
        } else {
            "SELECT type, name, tbl_name, sql FROM sqlite_schema WHERE sql IS NOT NULL"
        });
        if let Some(z) = name {
            let col = if z.contains('.') {
                "lower('main.'||tbl_name)"
            } else {
                "lower(tbl_name)"
            };
            let glob = z.contains(['*', '?', '[']);
            let q = z.replace('\'', "''");
            if glob {
                sql.push_str(&format!(" AND {col} GLOB '{q}'"));
            } else {
                sql.push_str(&format!(" AND {col} LIKE '{q}' ESCAPE '\\'"));
            }
        }
        if nosys {
            sql.push_str(" AND name NOT LIKE 'sqlite__%' ESCAPE '_'");
        }
        sql.push_str(" ORDER BY rowid");
        if debug {
            // The statement the C shell would run (its `shell_*` helper
            // functions are applied in Rust here).
            let mut dbg = String::from("SELECT shell_complete_sql(sql,1) FROM");
            let mut div = "(";
            let mut i_schema = 0;
            for db in database_names(conn) {
                i_schema += 1;
                dbg.push_str(div);
                div = " UNION ALL ";
                if db.eq_ignore_ascii_case("main") {
                    dbg.push_str(&format!(
                        "SELECT shell_format_schema(shell_add_schema(sql,NULL,name),{})",
                        indent as i32
                    ));
                } else {
                    dbg.push_str(&format!(
                        "SELECT shell_format_schema(shell_add_schema(sql,'{}',name),{})",
                        db.replace('\'', "''"),
                        indent as i32
                    ));
                }
                i_schema += 1;
                dbg.push_str(&format!(
                    " AS sql, type, tbl_name, name, rowid, {i_schema} AS snum, '{}' as sname FROM \"{}\".sqlite_schema",
                    db.replace('\'', "''"),
                    db.replace('"', "\"\"")
                ));
            }
            if name.is_some() {
                dbg.push_str(" UNION ALL SELECT shell_module_schema(name), 'table', name, name, name, 9e+99, 'main' FROM pragma_module_list");
            }
            dbg.push_str(") WHERE ");
            if let Some(z) = name {
                if z.contains('.') {
                    dbg.push_str("lower(format('%%s.%%s',sname,tbl_name))");
                } else {
                    dbg.push_str("lower(tbl_name)");
                }
                let q = z.replace('\'', "''");
                if z.contains(['*', '?', '[']) {
                    dbg.push_str(&format!(" GLOB '{q}' AND "));
                } else {
                    dbg.push_str(&format!(" LIKE '{q}' ESCAPE '\\' AND "));
                }
            }
            if nosys {
                dbg.push_str(" name NOT LIKE 'sqlite__%' ESCAPE '_' AND ");
            }
            dbg.push_str("sql IS NOT NULL ORDER BY snum, rowid");
            let _ = writeln!(self.out, "SQL: {dbg};");
            return 0;
        }
        let r = match conn.query(&sql) {
            Ok(r) => r,
            // The schema could not be read (`save_err_msg(db, "in prepare",
            // …)`: the database is locked, or not a database).
            Err(e) if matches!(e.code(), 5 | 26) => {
                eprintln!(
                    "Error: in prepare, {} ({})",
                    raw_error_message(&e),
                    e.code()
                );
                return 1;
            }
            Err(_) => {
                eprintln!("Error: querying schema information");
                return 1;
            }
        };
        let mut rows = Vec::new();
        for row in &r.rows {
            let ty = text_of(row.first());
            let nm = text_of(row.get(1));
            let s = text_of(row.get(3));
            let _ = ty;
            let added = if matches!(row.get(3), Some(Value::Null) | None) {
                String::new()
            } else {
                format_schema(&add_schema_name(conn, &s, None, &nm), indent as i64)
            };
            rows.push(vec![Value::Text(complete_sql(&added, 1).into())]);
        }
        let mut spec = self.mode.spec.clone();
        spec.style = qrf::STYLE_LIST;
        spec.titles = qrf::NO;
        spec.text = qrf::TEXT_PLAIN;
        spec.char_limit = 0;
        spec.row_sep = Some(String::from("\n"));
        let cols = vec![String::from("sql")];
        let res = QueryResult {
            columns: cols,
            rows,
        };
        out.extend_from_slice(&format_result(conn, &spec, &res, 0));
        let _ = self.out.write_all(&out);
        0
    }

    /// `.dump ?OPTIONS? ?LIKE-PATTERN ...?`.
    fn dot_cmd_dump(&mut self, conn: &mut Connection, args: &[String]) -> i32 {
        let mut data_only = false;
        let mut nosys = false;
        let mut likes: Vec<String> = Vec::new();
        for (i, a) in args.iter().enumerate().skip(1) {
            if let Some(z) = a.strip_prefix('-') {
                let z = z.strip_prefix('-').unwrap_or(z);
                match z {
                    "preserve-rowids" => {}
                    "data-only" => data_only = true,
                    "nosys" => nosys = true,
                    _ => {
                        self.dot_cmd_error(Some(i), Some("unknown option"), None);
                        return 1;
                    }
                }
            } else {
                likes.push(a.clone());
            }
        }
        let name_ok = |name: &str| -> bool {
            likes.is_empty()
                || likes.iter().any(|p| {
                    let q = format!(
                        "SELECT '{}' LIKE '{}' ESCAPE '\\'",
                        name.replace('\'', "''"),
                        p.replace('\'', "''")
                    );
                    matches!(
                        conn.query(&q)
                            .ok()
                            .and_then(|r| r.rows.first().and_then(|x| x.first().cloned())),
                        Some(Value::Integer(1))
                    )
                })
        };
        let mut out: Vec<u8> = Vec::new();
        if !data_only {
            out.extend_from_slice(b"PRAGMA foreign_keys=OFF;\nBEGIN TRANSACTION;\n");
        }
        let mut n_err = 0;
        let schema = match conn
            .query("SELECT name, type, sql, tbl_name FROM sqlite_schema WHERE sql NOT NULL ORDER BY tbl_name='sqlite_sequence', rowid")
        {
            Ok(r) => r.rows,
            // The schema could not be read (the database is locked, or not
            // a database): `run_schema_dump_query`'s report, then
            // `run_table_dump_query`'s for the indexes/triggers/views.
            Err(e) if matches!(e.code(), 5 | 26) => {
                let (msg, code) = (raw_error_message(&e), e.code());
                eprintln!("sql error: {msg} ({code})");
                if !data_only {
                    out.extend_from_slice(format!("/**** ERROR: ({code}) {msg} *****/\n").as_bytes());
                    n_err += 1;
                }
                Vec::new()
            }
            Err(_) => Vec::new(),
        };
        let mut writable = false;
        for row in schema.iter().filter(|r| text_of(r.get(1)) == "table") {
            let table = text_of(row.first());
            if !name_ok(&table) {
                continue;
            }
            let sql = complete_sql(&text_of(row.get(2)), 8);
            if table == "sqlite_sequence" && !nosys {
                let nonempty = matches!(
                    conn.query("SELECT count(*) FROM sqlite_sequence").ok().and_then(|r| r.rows.first().and_then(|x| x.first().cloned())),
                    Some(Value::Integer(n)) if n > 0
                );
                if nonempty {
                    if !writable {
                        out.extend_from_slice(b"PRAGMA writable_schema=ON;\n");
                        writable = true;
                    }
                    out.extend_from_slice(
                        b"CREATE TABLE IF NOT EXISTS sqlite_sequence(name,seq);\nDELETE FROM sqlite_sequence;\n",
                    );
                }
            } else if table.starts_with("sqlite_stat") && table.chars().count() == 12 && !nosys {
                if !data_only {
                    out.extend_from_slice(b"ANALYZE sqlite_schema;\n");
                }
            } else if table.starts_with("sqlite_") {
                continue;
            } else if data_only {
            } else if sql.starts_with("CREATE VIRTUAL TABLE") {
                if !writable {
                    out.extend_from_slice(b"PRAGMA writable_schema=ON;\n");
                    writable = true;
                }
                out.extend_from_slice(
                    format!(
                        "INSERT INTO sqlite_schema(type,name,tbl_name,rootpage,sql)VALUES('table','{0}','{0}',0,'{1}');\n",
                        table.replace('\'', "''"),
                        sql.replace('\'', "''")
                    )
                    .as_bytes(),
                );
                continue;
            } else if sql.starts_with("CREATE TABLE '") || sql.starts_with("CREATE TABLE \"") {
                out.extend_from_slice(
                    format!("CREATE TABLE IF NOT EXISTS {};\n", &sql[13..]).as_bytes(),
                );
            } else {
                out.extend_from_slice(format!("{sql};\n").as_bytes());
            }
            // Table content as INSERT statements via the QRF insert style.
            let xinfo = format!(
                "SELECT name FROM pragma_table_xinfo('{}') WHERE hidden NOT IN (1,2,3)",
                table.replace('\'', "''")
            );
            let cols: Vec<String> = match conn.query(&xinfo) {
                Ok(r) => r.rows.iter().map(|r| text_of(r.first())).collect(),
                Err(_) => {
                    n_err += 1;
                    continue;
                }
            };
            if cols.is_empty() {
                continue;
            }
            let sel = format!(
                "SELECT {} FROM {}",
                cols.iter()
                    .map(|c| quote_ident_auto(c))
                    .collect::<Vec<_>>()
                    .join(","),
                quote_ident_auto(&table)
            );
            match conn.query(&sel) {
                Ok(res) => {
                    let mut spec = self.mode.spec.clone();
                    spec.style = qrf::STYLE_INSERT;
                    spec.table_name = Some(table.clone());
                    spec.text = qrf::TEXT_SQL;
                    spec.blob = qrf::BLOB_SQL;
                    spec.titles = qrf::NO;
                    spec.char_limit = 0;
                    spec.text_jsonb = qrf::NO;
                    spec.ifmt = None;
                    spec.fpfmt = None;
                    out.extend_from_slice(&format_result(conn, &spec, &res, 0));
                }
                Err(_) => n_err += 1,
            }
        }
        let mut tail: Vec<u8> = Vec::new();
        if !data_only {
            let mut rest: Vec<&Vec<Value>> = schema
                .iter()
                .filter(|r| matches!(text_of(r.get(1)).as_str(), "index" | "trigger" | "view"))
                .filter(|r| name_ok(&text_of(r.first())))
                .collect();
            // ORDER BY type COLLATE NOCASE DESC (stable within a type).
            rest.sort_by_key(|r| std::cmp::Reverse(text_of(r.get(1))));
            for r in rest {
                let z = complete_sql(&text_of(r.get(2)), 8);
                tail.extend_from_slice(z.as_bytes());
                if z.contains("--") {
                    tail.extend_from_slice(b"\n;\n");
                } else {
                    tail.extend_from_slice(b";\n");
                }
            }
        }
        out.extend_from_slice(&tail);
        if writable {
            out.extend_from_slice(b"PRAGMA writable_schema=OFF;\n");
        }
        if !data_only {
            out.extend_from_slice(if n_err > 0 {
                b";\nROLLBACK; -- due to errors\n" as &[u8]
            } else {
                b"COMMIT;\n"
            });
        }
        let _ = self.out.write_all(&out);
        (n_err > 0) as i32
    }

    /// `.diskused`: per-object space used, via the `diskused()` extension
    /// function (not available in this build).
    /// `.read FILE`.
    fn dot_cmd_read(&mut self, conn: &mut Connection, args: &[String]) -> i32 {
        if self.m_if != 0 {
            if args.len() == 2 && is_here_doc(&args[1]) {
                self.capture_here_doc(&args[1][2..]);
            }
            return 0;
        }
        if args.len() != 2 {
            eprintln!("Usage: .read FILE");
            return 1;
        }
        if !is_here_doc(&args[1]) {
            self.fail_if_safe_mode("cannot run .read in safe mode");
        }
        let saved_lineno = self.lineno;
        let rc = if is_here_doc(&args[1]) {
            let script = self.capture_here_doc(&args[1][2..]);
            let r = Box::new(io::Cursor::new(script.into_bytes()));
            self.process_input(conn, r, "<heredoc>", false)
        } else {
            match File::open(&args[1]) {
                Ok(f) => {
                    let r = Box::new(BufReader::new(f));
                    self.process_input(conn, r, &args[1].clone(), false)
                }
                Err(_) => {
                    eprintln!("Error: cannot open \"{}\"", args[1]);
                    1
                }
            }
        };
        self.lineno = saved_lineno;
        rc
    }

    /// `captureHereDoc`: read lines up to one beginning with `term`.
    fn capture_here_doc(&mut self, term: &str) -> String {
        let mut s = String::new();
        while let Some(line) = self.read_line() {
            self.lineno += 1;
            if line.starts_with(term) {
                break;
            }
            s.push_str(&line);
            s.push('\n');
        }
        s
    }

    /// `.testcase ?--error-prefix TEXT? NAME`.
    fn dot_cmd_testcase(&mut self) -> i32 {
        let args = self.dot.args.clone();
        let mut name: Option<String> = None;
        let mut i = 1;
        while i < args.len() {
            let z = &args[i];
            let z = if z.starts_with("--") && z.len() > 2 {
                &z[1..]
            } else {
                z
            };
            if option_match(z, "error-prefix") {
                if i + 1 >= args.len() {
                    self.dot_cmd_error(Some(i), Some("missing argument"), None);
                    return 1;
                }
                i += 1;
                self.err_prefix = (!args[i].is_empty()).then(|| args[i].clone());
            } else if name.is_some() {
                self.dot_cmd_error(Some(i), Some("unknown option"), None);
                return 1;
            } else {
                name = Some(args[i].clone());
            }
            i += 1;
        }
        self.pop_output();
        CAPTURE.with(|c| *c.borrow_mut() = Some(Vec::new()));
        self.testcase = name.unwrap_or_else(|| {
            format!(
                "{}:{}",
                self.in_file.clone().unwrap_or_default(),
                self.lineno
            )
        });
        0
    }

    /// `.limits ?NAME? ?NEW-VALUE?` — list, show, or set run-time limits
    /// (shell.c.in), via [`Connection::limit`].
    fn dot_cmd_limits(&mut self, conn: &Connection, args: &[String]) -> i32 {
        use graphitesql::limits as l;
        const NAMES: &[(&str, i32)] = &[
            ("length", l::LENGTH),
            ("sql_length", l::SQL_LENGTH),
            ("column", l::COLUMN),
            ("expr_depth", l::EXPR_DEPTH),
            ("parser_depth", l::PARSER_DEPTH),
            ("compound_select", l::COMPOUND_SELECT),
            ("vdbe_op", l::VDBE_OP),
            ("function_arg", l::FUNCTION_ARG),
            ("attached", l::ATTACHED),
            ("like_pattern_length", l::LIKE_PATTERN_LENGTH),
            ("variable_number", l::VARIABLE_NUMBER),
            ("trigger_depth", l::TRIGGER_DEPTH),
            ("worker_threads", l::WORKER_THREADS),
            ("schema", l::SCHEMA),
            ("trigger_steps", l::TRIGGER_STEPS),
            ("ctes", l::CTES),
        ];
        match args.len() {
            1 => {
                for (name, id) in NAMES {
                    let _ = writeln!(self.out, "{name:>20} {}", conn.limit(*id, -1));
                }
                0
            }
            2 | 3 => {
                let want = args[1].to_ascii_lowercase();
                let mut hit = NAMES.iter().filter(|(name, _)| name.starts_with(&want));
                let Some(&(name, id)) = hit.next() else {
                    eprintln!(
                        "unknown limit: \"{}\"\nenter \".limits\" with no arguments for a list.",
                        args[1]
                    );
                    return 1;
                };
                if hit.next().is_some() {
                    eprintln!("ambiguous limit: \"{}\"", args[1]);
                    return 1;
                }
                if args.len() == 3 {
                    conn.limit(id, integer_value(&args[2]) as i32);
                } else {
                    let _ = writeln!(self.out, "{name:>20} {}", conn.limit(id, -1));
                }
                0
            }
            _ => {
                eprintln!("Usage: .limit NAME ?NEW-VALUE?");
                1
            }
        }
    }

    /// `.check ?OPTIONS? PATTERN`.
    fn dot_cmd_check(&mut self) -> i32 {
        let args = self.dot.args.clone();
        let n_arg = args.len();
        if self.m_if != 0 {
            if n_arg > 0 && is_here_doc(&args[n_arg - 1]) {
                self.capture_here_doc(&args[n_arg - 1][2..]);
            }
            return 0;
        }
        if self.testcase.is_empty() {
            self.dot_cmd_error(Some(0), Some("no .testcase is active"), None);
            return 1;
        }
        let i_start = self.lineno;
        let mut keep = false;
        let mut b_not = false;
        let mut e_check = 0usize;
        let mut pattern = String::new();
        let mut i_pat = None;
        for (i, a) in args.iter().enumerate().skip(1) {
            let z = if a.starts_with("--") && a.len() > 2 {
                &a[1..]
            } else {
                a.as_str()
            };
            if z == "-keep" {
                keep = true;
            } else if z == "-show" {
                let cap = CAPTURE.with(|c| c.borrow().clone()).unwrap_or_default();
                cli_stdout_raw(&cap);
                keep = true;
            } else if let Some(k) = z.strip_prefix('-').and_then(|o| {
                [
                    "glob", "exact", "regexp", "any", "nowhere", "allglob", "notglob", "not",
                ]
                .iter()
                .position(|x| *x == o)
            }) {
                if k == 7 {
                    b_not = !b_not;
                } else if e_check == 0 || e_check == k + 1 {
                    e_check = k + 1;
                } else {
                    self.reset_capture();
                    self.dot_cmd_error(Some(i), Some("incompatible with prior options"), None);
                    return 1;
                }
            } else {
                if !pattern.is_empty() {
                    pattern.push(' ');
                } else {
                    i_pat = Some(i);
                }
                pattern.push_str(a);
            }
        }
        let test = CAPTURE.with(|c| c.borrow().clone()).unwrap_or_default();
        let test = String::from_utf8_lossy(&test).into_owned();
        self.n_test_run += 1;
        if is_here_doc(&pattern) {
            let term = pattern[2..].to_string();
            pattern = self.capture_here_doc(&term);
        }
        let trim = |s: &str| {
            s.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b')
                .to_string()
        };
        let mut is_ok = match e_check {
            1 | 6 | 7 => {
                let p = trim(&pattern);
                let t = test.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
                let glob = if e_check == 6 { p } else { format!("*{p}*") };
                let ok = testcase_glob(glob.as_bytes(), t.as_bytes());
                if e_check == 7 { !ok } else { ok }
            }
            2 => test == pattern,
            3 => {
                match graphitesql::util::regex::regexp_match(pattern.as_bytes(), test.as_bytes()) {
                    Ok(m) => m,
                    Err(e) => {
                        self.reset_capture();
                        self.n_test_err += 1;
                        self.dot_cmd_error(
                            i_pat,
                            Some("bad regexp"),
                            Some(&format!("bad regular expression: {e}")),
                        );
                        return 1;
                    }
                }
            }
            4 => test.contains(&pattern),
            5 => !test.contains(&pattern),
            _ => {
                let p = trim(&pattern);
                let t = trim(&test);
                p.len() == t.len()
                    && p.bytes()
                        .zip(t.bytes())
                        .all(|(a, b)| a == b || (is_c_space(a) && is_c_space(b)))
            }
        };
        if b_not {
            is_ok = !is_ok;
        }
        let in_file = self.in_file.clone().unwrap_or_default();
        if !is_ok {
            let dl = "\u{256d}\u{2500}";
            let dr = "\u{2500}\u{256e}";
            let ul = "\u{2570}\u{2500}";
            let ur = "\u{2500}\u{256f}";
            let l14 = "\u{2500}".repeat(14);
            let l11 = "\u{2500}".repeat(11);
            let l13 = "\u{2500}".repeat(13);
            let mut msg = format!(
                "{in_file}:{i_start}: .check failed for testcase {}\n",
                self.testcase
            );
            if pattern.ends_with('\n') {
                msg.push_str(&format!(
                    "{dl}{l11} Expected {l11}{dr}\n{pattern}{ul}{l11} Expected {l11}{ur}\n"
                ));
            } else {
                msg.push_str(&format!("Expected: [{pattern}]\n"));
            }
            if test.ends_with('\n') {
                msg.push_str(&format!(
                    "{dl}{l13} Got {l14}{dr}\n{test}{ul}{l13} Got {l14}{ur}\n"
                ));
            } else {
                msg.push_str(&format!("Got:      [{test}]\n"));
            }
            self.n_test_err += 1;
            let _ = io::stderr().write_all(msg.as_bytes());
        } else if self.verbose {
            cli_stdout_raw(
                format!("{in_file}:{i_start}: testcase {} ok\n", self.testcase).as_bytes(),
            );
        }
        if !keep {
            self.reset_capture();
            self.testcase.clear();
        }
        0
    }

    /// End output capture (`output_reset`).
    fn reset_capture(&mut self) {
        CAPTURE.with(|c| *c.borrow_mut() = None);
    }

    /// `sqlExprIsTrue`.
    fn sql_expr_is_true(&self, conn: &Connection, expr: &str) -> bool {
        match conn.query(&format!("SELECT {expr}")) {
            Ok(r) => match r.rows.first().and_then(|x| x.first()) {
                Some(Value::Integer(i)) => *i != 0,
                Some(Value::Real(f)) => *f != 0.0,
                Some(Value::Text(t)) => leading_real(t.as_str()) != 0.0,
                Some(Value::Blob(b)) => leading_real(&String::from_utf8_lossy(b)) != 0.0,
                _ => false,
            },
            Err(_) => false,
        }
    }

    fn dot_cmd_if(&mut self, conn: &Connection) -> i32 {
        if self.n_if_level == MX_IF {
            self.dot_cmd_error(Some(0), None, Some(".if nested too deep"));
            return 1;
        }
        let jj = self.n_if_level;
        self.n_if_level += 1;
        let expr = self.dot.orig.get(3..).unwrap_or("").to_string();
        if self.sql_expr_is_true(conn, &expr) {
            self.m_if_true |= 1 << jj;
        } else {
            self.m_if |= 1 << jj;
        }
        self.ln_if[jj] = self.lineno;
        0
    }

    fn dot_cmd_elseif(&mut self, conn: &Connection) -> i32 {
        if self.n_if_level == 0 || self.n_if_level - 1 < self.n_if_at_start {
            self.dot_cmd_error(Some(0), None, Some(".elseif with no .if"));
            return 1;
        }
        let jj = self.n_if_level - 1;
        if self.m_else & (1 << jj) != 0 {
            self.dot_cmd_error(
                Some(0),
                None,
                Some(&format!(
                    ".elseif follows a .else on line {}",
                    self.ln_else[jj]
                )),
            );
            self.m_if |= 1 << jj;
            return 1;
        }
        if self.m_if_true & (1 << jj) != 0 {
            self.m_if |= 1 << jj;
        } else {
            let expr = self.dot.orig.get(7..).unwrap_or("").to_string();
            if self.sql_expr_is_true(conn, &expr) {
                self.m_if &= !(1 << jj);
                self.m_if_true |= 1 << jj;
            } else {
                self.m_if |= 1 << jj;
            }
        }
        0
    }

    fn dot_cmd_else(&mut self) -> i32 {
        if self.n_if_level <= self.n_if_at_start {
            self.dot_cmd_error(Some(0), None, Some(".else without a .if"));
            return 1;
        }
        let ii = self.n_if_level - 1;
        if self.m_else & (1 << ii) != 0 {
            self.dot_cmd_error(
                Some(0),
                None,
                Some(&format!("already saw a .else at line {}", self.ln_else[ii])),
            );
            return 1;
        }
        if self.m_if_true & (1 << ii) != 0 {
            self.m_if |= 1 << ii;
        } else {
            self.m_if &= !(1 << ii);
        }
        self.m_else |= 1 << ii;
        self.ln_else[ii] = self.lineno;
        0
    }

    fn dot_cmd_endif(&mut self) -> i32 {
        if self.n_if_level <= self.n_if_at_start {
            self.dot_cmd_error(Some(0), None, Some(".endif without a .if"));
            return 1;
        }
        self.n_if_level -= 1;
        let l = self.n_if_level;
        self.m_if &= !(1 << l);
        self.m_else &= !(1 << l);
        self.m_if_true &= !(1 << l);
        0
    }
    /// reader (respecting the current `.separator`/mode), then insert rows into
    /// `TABLE`, creating it from the first row's field values as column names when
    /// it does not already exist (matching the `sqlite3` shell). Column-count
    /// mismatches emit the same `FILE:LINE: expected N columns…` warnings on
    /// stderr as SQLite.
    fn import(&mut self, conn: &mut Connection, args: &[String]) -> i32 {
        // Positional args: FILE then TABLE. `--csv`/`--ascii`/`--skip N` alter
        // the separators; we support `--csv` and `--skip`.
        let mut file: Option<&str> = None;
        let mut table: Option<&str> = None;
        let mut col_sep = self.mode.spec.col_sep.clone().unwrap_or_default();
        let mut row_sep = self.mode.spec.row_sep.clone().unwrap_or_default();
        let mut skip = 0usize;
        let mut i = 1;
        while i < args.len() {
            let z = args[i].as_str();
            let opt = z.strip_prefix("--").or_else(|| z.strip_prefix('-'));
            match opt {
                Some("csv") => {
                    col_sep = String::from(",");
                    row_sep = String::from("\n");
                }
                Some("skip") if i + 1 < args.len() => {
                    skip = args[i + 1].parse().unwrap_or(0);
                    i += 1;
                }
                Some(o) if z.starts_with('-') && !o.is_empty() => {
                    // Unsupported option; ignore for forward-compat.
                }
                _ => {
                    if file.is_none() {
                        file = Some(z);
                    } else if table.is_none() {
                        table = Some(z);
                    }
                }
            }
            i += 1;
        }
        let (Some(file), Some(table)) = (file, table) else {
            eprintln!(
                "ERROR: missing {} argument. Usage:\n.import FILE TABLE",
                if file.is_none() { "FILE" } else { "TABLE" }
            );
            return 1;
        };
        // The reader needs single-byte separators; strip any leading `\r` of a
        // `\r\n` row separator (SQLite also strips a trailing `\r` from each
        // field so CRLF input parses correctly).
        let col_sep = col_sep.bytes().next().unwrap_or(b',');
        let row_sep = row_sep.bytes().next_back().unwrap_or(b'\n');
        let data = match std::fs::read(file) {
            Ok(d) => d,
            Err(_) => {
                eprintln!("Error: cannot open \"{file}\"");
                return 1;
            }
        };
        let mut reader = CsvReader::new(&data, col_sep, row_sep);
        // Skip leading lines if requested.
        for _ in 0..skip {
            while reader.next_field().is_some() && reader.term == Term::Col {}
        }
        // Does the table exist? If not, create it from the first row's fields.
        let exists = conn
            .query(&format!(
                "SELECT count(*) FROM pragma_table_info('{}')",
                table.replace('\'', "''")
            ))
            .ok()
            .and_then(|r| match r.rows.first().and_then(|row| row.first()) {
                Some(Value::Integer(n)) => Some(*n > 0),
                _ => None,
            })
            .unwrap_or(false);
        if !exists {
            let mut cols: Vec<String> = Vec::new();
            while let Some(f) = reader.next_field() {
                cols.push(String::from_utf8_lossy(&f).into_owned());
                if reader.term != Term::Col {
                    break;
                }
            }
            if cols.is_empty() {
                eprintln!("{file}: empty file");
                return 1;
            }
            let coldefs = cols
                .iter()
                .map(|c| quote_ident_dq(c))
                .collect::<Vec<_>>()
                .join(",");
            let create = format!("CREATE TABLE {}({coldefs})", quote_ident_dq(table));
            if let Err(e) = conn.execute(&create) {
                eprintln!("{create} failed:\n{e}");
                return 1;
            }
        }
        // Determine the target table's column count.
        let ncol = conn
            .query(&format!(
                "SELECT count(*) FROM pragma_table_info('{}')",
                table.replace('\'', "''")
            ))
            .ok()
            .and_then(|r| match r.rows.first().and_then(|row| row.first()) {
                Some(Value::Integer(n)) => Some(*n as usize),
                _ => None,
            })
            .unwrap_or(0);
        if ncol == 0 {
            return 0;
        }
        let qtable = quote_ident_dq(table);
        loop {
            let start_line = reader.line;
            let mut fields: Vec<Option<Vec<u8>>> = Vec::with_capacity(ncol);
            let mut got = 0usize;
            let mut eof = false;
            while got < ncol {
                match reader.next_field() {
                    None => {
                        if got == 0 {
                            eof = true;
                        } else if got == ncol - 1 {
                            // RFC-4180: EOF may stand in for the final terminator.
                            fields.push(Some(Vec::new()));
                            got += 1;
                        }
                        break;
                    }
                    Some(f) => {
                        fields.push(Some(f));
                        got += 1;
                        if got < ncol && reader.term != Term::Col {
                            // Fewer columns than expected: NULL-fill the rest.
                            eprintln!(
                                "{file}:{start_line}: expected {ncol} columns but found {got} - filling the rest with NULL"
                            );
                            while fields.len() < ncol {
                                fields.push(None);
                            }
                            got = ncol;
                            break;
                        }
                    }
                }
            }
            if eof {
                break;
            }
            if fields.is_empty() {
                if reader.term == Term::Eof {
                    break;
                }
                continue;
            }
            // Extra columns: consume and count them for the warning.
            if reader.term == Term::Col {
                let mut extra = got;
                loop {
                    reader.next_field();
                    extra += 1;
                    if reader.term != Term::Col {
                        break;
                    }
                }
                eprintln!(
                    "{file}:{start_line}: expected {ncol} columns but found {extra} - extras ignored"
                );
            }
            if fields.len() >= ncol {
                let mut sql = format!("INSERT INTO {qtable} VALUES(");
                for (j, f) in fields.iter().take(ncol).enumerate() {
                    if j > 0 {
                        sql.push(',');
                    }
                    match f {
                        None => sql.push_str("NULL"),
                        Some(bytes) => {
                            sql.push('\'');
                            sql.push_str(&String::from_utf8_lossy(bytes).replace('\'', "''"));
                            sql.push('\'');
                        }
                    }
                }
                sql.push(')');
                if let Err(e) = conn.execute(&sql) {
                    eprintln!("{file}:{start_line}: INSERT failed: {e}");
                }
            }
            if reader.term == Term::Eof {
                break;
            }
        }
        0
    }
}

/// Classify an engine error the way `runOneSqlLine` presents it: a
/// prepare-time error is a `Parse error` whose message is followed by the
/// `shell_error_context` caret block (when the offending token can be
/// located); a step-time error is a plain `Error`. `sql` is the text from the
/// failing statement to the end of the input group.
fn classify_error(sql: &str, e: &graphitesql::Error, prepare: bool) -> (String, String) {
    let mut msg = raw_error_message(e);
    if msg.starts_with("not authorized") && (prepare || e.code() == 23) {
        // `save_err_msg` appends a result code above SQLITE_ERROR.
        msg.push_str(" (23)");
    }
    if prepare
        && e.is_corrupt()
        && (e.message() == CORRUPT_MSG || msg.starts_with("malformed database schema ("))
    {
        msg.push_str(" (11)");
    }
    // A deferred open failing at the first statement's schema read
    // (`SQLITE_BUSY`, `SQLITE_NOTADB`): `save_err_msg` appends the code.
    if prepare && matches!(e.code(), 5 | 26) {
        msg.push_str(&format!(" ({})", e.code()));
    }
    if prepare {
        // An error SQLite reports with no position (`sqlite3_error_offset` is
        // -1, e.g. a bad column in a join's `ON`) gets no caret.
        let unplaced = matches!(e, graphitesql::Error::ErrorAt(_, usize::MAX));
        let off = e
            .parse_offset()
            .filter(|&o| o <= sql.len())
            // A parse error the parser reported without a position is
            // positionless in SQLite too (`sqlite3_error_offset` is -1: e.g. a
            // `#N` / `?N` error raised at the statement's terminator); only a
            // name-resolution error the engine did not locate falls back to
            // the first source occurrence of the identifier it names.
            .or_else(|| {
                (!matches!(e, graphitesql::Error::Parse(_)))
                    .then(|| error_offending_token(&msg).and_then(|t| locate_offending(sql, t)))
                    .flatten()
            })
            .filter(|_| !unplaced);
        match off {
            Some(off) => (
                String::from("Parse error"),
                format!("{msg}\n{}", caret_block(sql, off)),
            ),
            None => (String::from("Parse error"), msg),
        }
    } else {
        (String::from("Error"), msg)
    }
}

/// Render `result` with `spec` through the QRF.
fn format_result(
    conn: &Connection,
    spec: &qrf::Spec,
    result: &QueryResult,
    explain: u8,
) -> Vec<u8> {
    let jsonb = |b: &[u8]| jsonb_to_json(conn, b);
    qrf::Qrf::new(spec, &result.columns, explain, Some(&jsonb)).run(&result.rows)
}

/// The JSON text of a JSONB blob (`json(X)`), if it is valid JSONB.
fn jsonb_to_json(conn: &Connection, b: &[u8]) -> Option<Vec<u8>> {
    let mut hex = String::with_capacity(b.len() * 2);
    for c in b {
        hex.push_str(&format!("{c:02x}"));
    }
    match conn.query(&format!("SELECT json(x'{hex}')")) {
        Ok(r) => match r.rows.first().and_then(|x| x.first()) {
            Some(Value::Text(t)) => Some(t.as_str().as_bytes().to_vec()),
            _ => None,
        },
        Err(_) => None,
    }
}

/// The text of an optional value (`""` for NULL/absent).
fn text_of(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => qrf_text(v),
    }
}

/// `sqlite3_value_text` of a value.
fn qrf_text(v: &Value) -> String {
    qrf::value_text(v)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

/// Leading integer of `z` (after optional whitespace/sign), if any digits.
fn leading_int(z: &str) -> Option<i64> {
    let t = z.trim_start();
    let (neg, d) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let n = d.bytes().take_while(u8::is_ascii_digit).count();
    if n == 0 {
        return None;
    }
    let v: i64 = d[..n].parse().unwrap_or(i64::MAX);
    Some(if neg { -v } else { v })
}

/// Leading real number of `z` (SQLite's text→REAL affinity), `0.0` if none.
fn leading_real(z: &str) -> f64 {
    let t = z.trim_start();
    let b = t.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
        i += 1;
    }
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'-' || b[j] == b'+') {
            j += 1;
        }
        if j < b.len() && b[j].is_ascii_digit() {
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    t[..i].parse().unwrap_or(0.0)
}

/// `IsSpace`.
fn is_c_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `alwaysRun`: dot-commands processed even in a false `.if` leg.
fn always_run(line: &str) -> bool {
    for cmd in [".if", ".elseif", ".else", ".endif", ".check", ".read"] {
        if let Some(rest) = line.strip_prefix(cmd)
            && rest.bytes().next().is_none_or(is_c_space)
        {
            return true;
        }
    }
    false
}

/// `testcase_glob`: GLOB with `#` matching an optionally signed integer and a
/// space matching any run of whitespace.
fn testcase_glob(glob: &[u8], z: &[u8]) -> bool {
    let at = |s: &[u8], i: usize| s.get(i).copied().unwrap_or(0);
    let mut g = 0usize;
    let mut zi = 0usize;
    loop {
        let c = at(glob, g);
        if c == 0 {
            break;
        }
        g += 1;
        if is_c_space(c) {
            if !is_c_space(at(z, zi)) {
                return false;
            }
            while is_c_space(at(glob, g)) {
                g += 1;
            }
            while is_c_space(at(z, zi)) {
                zi += 1;
            }
        } else if c == b'*' {
            let mut c = at(glob, g);
            g += 1;
            while c == b'*' || c == b'?' {
                if c == b'?' {
                    if at(z, zi) == 0 {
                        return false;
                    }
                    zi += 1;
                }
                c = at(glob, g);
                g += 1;
            }
            if c == 0 {
                return true;
            }
            if c == b'[' || c == b'#' || is_c_space(c) {
                while at(z, zi) != 0 && !testcase_glob(&glob[g - 1..], &z[zi..]) {
                    zi += 1;
                }
                return at(z, zi) != 0;
            }
            loop {
                let mut c2 = at(z, zi);
                if c2 == 0 {
                    return false;
                }
                zi += 1;
                while c2 != c {
                    c2 = at(z, zi);
                    if c2 == 0 {
                        return false;
                    }
                    zi += 1;
                }
                if testcase_glob(&glob[g..], &z[zi..]) {
                    return true;
                }
            }
        } else if c == b'?' {
            if at(z, zi) == 0 {
                return false;
            }
            zi += 1;
        } else if c == b'[' {
            let mut prior_c = 0u8;
            let mut seen = false;
            let mut invert = false;
            let c = at(z, zi);
            if c == 0 {
                return false;
            }
            zi += 1;
            let mut c2 = at(glob, g);
            g += 1;
            if c2 == b'^' {
                invert = true;
                c2 = at(glob, g);
                g += 1;
            }
            if c2 == b']' {
                if c == b']' {
                    seen = true;
                }
                c2 = at(glob, g);
                g += 1;
            }
            while c2 != 0 && c2 != b']' {
                if c2 == b'-' && at(glob, g) != b']' && at(glob, g) != 0 && prior_c > 0 {
                    c2 = at(glob, g);
                    g += 1;
                    if c >= prior_c && c <= c2 {
                        seen = true;
                    }
                    prior_c = 0;
                } else {
                    if c == c2 {
                        seen = true;
                    }
                    prior_c = c2;
                }
                c2 = at(glob, g);
                g += 1;
            }
            if c2 == 0 || seen == invert {
                return false;
            }
        } else if c == b'#' {
            if (at(z, zi) == b'-' || at(z, zi) == b'+') && at(z, zi + 1).is_ascii_digit() {
                zi += 1;
            }
            if !at(z, zi).is_ascii_digit() {
                return false;
            }
            zi += 1;
            while at(z, zi).is_ascii_digit() {
                zi += 1;
            }
        } else {
            if c != at(z, zi) {
                return false;
            }
            zi += 1;
        }
    }
    while is_c_space(at(z, zi)) {
        zi += 1;
    }
    at(z, zi) == 0
}

/// `shell_add_schema(SQL, SCHEMA, NAME)`: qualify a `CREATE …` statement with
/// its schema, truncate to the first statement, complete it with `;`, and for
/// a view append a `/* name(cols) */` comment.
fn add_schema_name(conn: &Connection, sql: &str, schema: Option<&str>, name: &str) -> String {
    const PREFIX: [&str; 6] = [
        "TABLE",
        "INDEX",
        "UNIQUE INDEX",
        "VIEW",
        "TRIGGER",
        "VIRTUAL TABLE",
    ];
    let Some(after) = sql.strip_prefix("CREATE ") else {
        return sql.to_string();
    };
    for p in PREFIX {
        if after.starts_with(p) && after.as_bytes().get(p.len()) == Some(&b' ') {
            let n = p.len() + 7;
            let mut out = match schema {
                Some(s) if needs_quote(s) && !s.eq_ignore_ascii_case("temp") => {
                    format!(
                        "{} \"{}\".{}",
                        &sql[..n],
                        s.replace('"', "\"\""),
                        &sql[n + 1..]
                    )
                }
                Some(s) => format!("{} {}.{}", &sql[..n], s, &sql[n + 1..]),
                None => sql.to_string(),
            };
            let (len, complete) = first_statement_len(&out);
            let _ = complete;
            out.truncate(len);
            let base = out.clone();
            append_completion(&mut out, &base, 1);
            if p == "VIEW"
                && let Some(fake) = fake_schema(conn, schema, name)
            {
                out.push_str(&format!("\n/* {fake} */"));
            }
            return out;
        }
    }
    sql.to_string()
}

/// `shellFakeSchema`: `name(col,...)` for a view, or `None` if it has no
/// columns.
fn fake_schema(conn: &Connection, schema: Option<&str>, name: &str) -> Option<String> {
    let q = format!(
        "PRAGMA \"{}\".table_info='{}'",
        schema.unwrap_or("main").replace('"', "\"\""),
        name.replace('\'', "''")
    );
    let r = conn.query(&q).ok()?;
    if r.rows.is_empty() {
        return None;
    }
    let mut s = String::new();
    if let Some(sc) = schema {
        if needs_quote(sc) && !sc.eq_ignore_ascii_case("temp") {
            s.push_str(&quote_ident_auto(sc));
        } else {
            s.push_str(sc);
        }
        s.push('.');
    }
    s.push_str(&quote_ident_auto(name));
    let mut div = '(';
    for row in &r.rows {
        s.push(div);
        div = ',';
        s.push_str(&quote_ident_auto(&text_of(row.get(1))));
    }
    s.push(')');
    while s.contains("*/") {
        s = s.replacen("*/", "**", 1);
    }
    Some(s)
}

/// `capable(X)`: whether the named feature is available. `names` holds the
/// lowercased compile options, module names, and function names.
fn capable_check(z: &str, names: &std::collections::HashSet<String>) -> bool {
    let lz = z.to_ascii_lowercase();
    if lz == "unsafe" && !SAFE_MODE.with(|s| s.get()) {
        return true;
    }
    if lz == "unsafe-testing" {
        return false;
    }
    let (key, invert) = match lz.as_str() {
        "vtab" => ("omit_virtualtable", true),
        "fkey" => ("omit_foreign_key", true),
        "load_ext" => ("omit_load_extension", true),
        _ => (lz.as_str(), false),
    };
    // The only VFS names graphitesql exposes.
    let res = matches!(key, "unix" | "memdb") || names.contains(key);
    res != invert
}

thread_local! {
    /// `.prompt` overrides (main, continuation).
    static PROMPTS: RefCell<[Option<String>; 2]> = const { RefCell::new([None, None]) };
}

thread_local! {
    static SAFE_MODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `dualrep(X)`: returns X (the dual representation is unobservable here).
fn dualrep(v: &Value) -> Value {
    v.clone()
}

/// Prompt-expansion inputs (`expand_prompt`'s view of the shell state).
struct PromptCtx<'a> {
    filename: &'a str,
    in_txn: bool,
    main_prompt: &'a str,
}

/// `expand_prompt`: expand the `/X` escapes of a prompt string. `prior` is
/// the pending (incomplete) input for a continuation prompt.
fn expand_prompt(ctx: &PromptCtx<'_>, prior: Option<&str>, prompt: &str) -> String {
    let z = prompt.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut m_off: u32 = 0;
    let mut idx_space: Option<usize> = None;
    let mut i = 0;
    let fname = |memory: Option<&str>| -> Option<String> {
        let f = ctx.filename;
        if f.is_empty() || f == ":memory:" {
            memory.map(String::from)
        } else {
            Some(f.to_string())
        }
    };
    while i < z.len() {
        if z[i] != b'/' {
            if m_off == 0 {
                out.push(z[i]);
            }
            i += 1;
            continue;
        }
        let Some(&c) = z.get(i + 1) else {
            break;
        };
        i += 2;
        match c {
            b'/' => {
                if m_off == 0 {
                    out.push(b'/');
                }
            }
            b'0'..=b'7' => {
                let mut v = (c - b'0') as u32;
                let mut k = 1;
                while k < 3 && i < z.len() && (b'0'..=b'7').contains(&z[i]) {
                    v = v * 8 + (z[i] - b'0') as u32;
                    i += 1;
                    k += 1;
                }
                if m_off == 0 {
                    out.push(v as u8);
                }
            }
            b'e' => {
                if m_off == 0 {
                    out.push(0x1b);
                }
            }
            b'A' | b'V' | b'v' => {
                if m_off == 0 {
                    let s = match c {
                        b'A' => String::from("SQLite"),
                        b'V' => String::from(graphitesql::TARGET_SQLITE_VERSION),
                        _ => {
                            let v = graphitesql::TARGET_SQLITE_VERSION;
                            v.rfind('.').map_or(v, |p| &v[..p]).to_string()
                        }
                    };
                    out.extend_from_slice(s.as_bytes());
                }
            }
            b':' => m_off ^= 1,
            b';' => m_off >>= 1,
            b'x' => m_off = (m_off << 1) | (!ctx.in_txn) as u32,
            b'r' => m_off = (m_off << 1) | 1,
            b'm' => m_off = (m_off << 1) | fname(None).is_some() as u32,
            b'f' | b'F' | b'~' => {
                if m_off == 0 {
                    let full = fname(Some("memory")).unwrap_or_default();
                    let mut zf = full.as_str();
                    if c == b'f' {
                        if let Some(p) = zf.rfind('/')
                            && p + 1 < zf.len()
                        {
                            zf = &zf[p + 1..];
                        }
                    } else if c == b'~'
                        && let Ok(home) = std::env::var("HOME")
                        && home.len() < zf.len()
                        && zf.starts_with(&home)
                    {
                        out.push(b'~');
                        zf = &zf[home.len()..];
                    }
                    out.extend_from_slice(zf.as_bytes());
                }
            }
            b'h' | b'H' => {
                if m_off == 0 {
                    let mut h = std::fs::read_to_string("/etc/hostname")
                        .map(|s| s.trim().to_string())
                        .unwrap_or_else(|_| String::from("?"));
                    if c == b'h'
                        && let Some(p) = h.find('.')
                    {
                        h.truncate(p);
                    }
                    out.extend_from_slice(h.as_bytes());
                }
            }
            b'u' => {
                if m_off == 0 {
                    let u = std::env::var("USER")
                        .ok()
                        .filter(|s| !s.is_empty())
                        .or_else(|| std::env::var("LOGNAME").ok().filter(|s| !s.is_empty()))
                        .unwrap_or_else(|| String::from("?"));
                    out.extend_from_slice(u.as_bytes());
                }
            }
            b'C' => {
                if m_off == 0 {
                    let mut s = String::new();
                    append_completion(&mut s, prior.unwrap_or(""), 0x5);
                    out.extend_from_slice(s.as_bytes());
                }
            }
            b'B' => {
                if m_off == 0 {
                    idx_space = Some(out.len());
                }
            }
            b'D' => {}
            _ => out.extend_from_slice(format!("UNKNOWN(\"/{}\")", c as char).as_bytes()),
        }
    }
    if let Some(idx) = idx_space
        && prior.is_some_and(|p| !p.is_empty())
    {
        let other = expand_prompt(ctx, None, ctx.main_prompt);
        let w_other = qrf::wcswidth(other.as_bytes());
        let w_this = qrf::wcswidth(&out);
        if w_other > w_this {
            let n = (w_other - w_this) as usize;
            let tail = out.split_off(idx);
            out.extend(std::iter::repeat_n(b' ', n));
            out.extend_from_slice(&tail);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The default prompt strings (`shellPromptAppDef`).
fn default_prompt(continuation: bool) -> &'static str {
    let no_color = std::env::var_os("NO_COLOR").is_some();
    match (continuation, no_color) {
        (false, true) => "/A-/v /f-> ",
        (false, false) => "/e[1;32m/A-/v /e[1;/x33/:36/;m/m/e[3m/;/f/;/e[0m-> ",
        (true, true) => "/B/C-> ",
        (true, false) => "/B/e[1;/x33/:36/;m/C/e[0m-> ",
    }
}

fn print_help() {
    eprintln!(".help              Show this message");
    eprintln!(".tables [LIKE]     List table and view names");
    eprintln!(".indexes [LIKE]    List index names");
    eprintln!(".schema [TABLE]    Show CREATE statements");
    eprintln!(".databases         List attached databases");
    eprintln!(".dump              Dump the database as SQL text");
    eprintln!(".import FILE TABLE Import CSV data from FILE into TABLE");
    eprintln!(".read FILE         Execute SQL from FILE");
    eprintln!(".mode MODE ?TABLE? Set output mode (list csv column line tabs quote insert json)");
    eprintln!(".separator COL ?ROW?  Set column (and row) separators");
    eprintln!(".nullvalue STRING  Set the string printed for NULL values");
    eprintln!(".output ?FILE?     Redirect output to FILE (or back to stdout)");
    eprintln!(".once FILE         Redirect the next query's output to FILE");
    eprintln!(".echo on|off       Echo each SQL statement before running it");
    eprintln!(".changes on|off    Show the number of rows changed by each statement");
    eprintln!(".headers on|off    Toggle column headers (default off)");
    eprintln!(".quit / .exit      Exit the shell");
}

/// The terminator that ended a CSV field read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Term {
    /// The column separator (more fields follow on this row).
    Col,
    /// The row separator (end of this record).
    Row,
    /// End of input.
    Eof,
}

/// A minimal CSV/DSV field reader mirroring the `sqlite3` shell's
/// `csv_read_one_field`: unquoted fields end at the column or row separator (a
/// trailing `\r` is stripped before a row separator); a `"`-quoted field lets
/// `""` denote a literal `"` and may contain separators/newlines.
struct CsvReader<'a> {
    data: &'a [u8],
    pos: usize,
    col_sep: u8,
    row_sep: u8,
    /// The terminator of the most recently read field.
    term: Term,
    /// 1-based current line number (for warning messages).
    line: usize,
}

impl<'a> CsvReader<'a> {
    fn new(data: &'a [u8], col_sep: u8, row_sep: u8) -> Self {
        CsvReader {
            data,
            pos: 0,
            col_sep,
            row_sep,
            term: Term::Eof,
            line: 1,
        }
    }

    /// Read the next field, setting `self.term`. Returns `None` only at true EOF
    /// (no field to read).
    fn next_field(&mut self) -> Option<Vec<u8>> {
        if self.pos >= self.data.len() {
            self.term = Term::Eof;
            return None;
        }
        let mut out = Vec::new();
        let c = self.data[self.pos];
        if c == b'"' {
            self.pos += 1; // opening quote
            loop {
                if self.pos >= self.data.len() {
                    self.term = Term::Eof;
                    break;
                }
                let ch = self.data[self.pos];
                self.pos += 1;
                if ch == b'"' {
                    if self.pos < self.data.len() && self.data[self.pos] == b'"' {
                        out.push(b'"');
                        self.pos += 1;
                        continue;
                    }
                    // Closing quote: the next byte is the terminator.
                    if self.pos >= self.data.len() {
                        self.term = Term::Eof;
                    } else {
                        let t = self.data[self.pos];
                        if t == self.col_sep {
                            self.pos += 1;
                            self.term = Term::Col;
                        } else if t == self.row_sep {
                            self.pos += 1;
                            self.line += 1;
                            self.term = Term::Row;
                        } else if t == b'\r'
                            && self.pos + 1 < self.data.len()
                            && self.data[self.pos + 1] == self.row_sep
                        {
                            self.pos += 2;
                            self.line += 1;
                            self.term = Term::Row;
                        } else {
                            // Unexpected char after close quote: treat as row end.
                            self.pos += 1;
                            self.term = Term::Row;
                        }
                    }
                    break;
                }
                if ch == self.row_sep {
                    self.line += 1;
                }
                out.push(ch);
            }
        } else {
            loop {
                if self.pos >= self.data.len() {
                    self.term = Term::Eof;
                    break;
                }
                let ch = self.data[self.pos];
                if ch == self.col_sep {
                    self.pos += 1;
                    self.term = Term::Col;
                    break;
                }
                if ch == self.row_sep {
                    self.pos += 1;
                    self.line += 1;
                    self.term = Term::Row;
                    // Strip a trailing `\r` (CRLF handling).
                    if out.last() == Some(&b'\r') {
                        out.pop();
                    }
                    break;
                }
                out.push(ch);
                self.pos += 1;
            }
        }
        Some(out)
    }
}

/// Append `z`'s bytes to `out` as a Tcl/C-quoted string (`"…"`), matching
/// SQLite's `output_c_string`: `"`/`\` and the `\t\n\r\f` escapes, other control
/// bytes and lone high bytes as `\ooo` (3-digit octal), and valid UTF-8
/// multibyte sequences passed through verbatim. (There is deliberately no `\b`
/// escape — a backspace becomes `\010`.)
fn tcl_string(z: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    let mut i = 0;
    while i < z.len() {
        let c = z[i];
        match c {
            b'"' => {
                out.extend_from_slice(b"\\\"");
                i += 1;
            }
            b'\\' => {
                out.extend_from_slice(b"\\\\");
                i += 1;
            }
            b'\t' => {
                out.extend_from_slice(b"\\t");
                i += 1;
            }
            b'\n' => {
                out.extend_from_slice(b"\\n");
                i += 1;
            }
            b'\r' => {
                out.extend_from_slice(b"\\r");
                i += 1;
            }
            0x0c => {
                out.extend_from_slice(b"\\f");
                i += 1;
            }
            0x20..=0x7e => {
                out.push(c);
                i += 1;
            }
            0x00..=0x1f => {
                out.extend_from_slice(format!("\\{c:03o}").as_bytes());
                i += 1;
            }
            _ => {
                // A byte >= 0x7f: pass a valid UTF-8 sequence through verbatim,
                // else escape the stray byte as octal.
                match utf8_seq_len(z, i) {
                    Some(len) => {
                        out.extend_from_slice(&z[i..i + len]);
                        i += len;
                    }
                    None => {
                        out.extend_from_slice(format!("\\{c:03o}").as_bytes());
                        i += 1;
                    }
                }
            }
        }
    }
    out.push(b'"');
}

/// If a valid UTF-8 multibyte sequence starts at `z[i]`, return its length
/// (2..=4); otherwise `None`. Used by `json_string` to pass real text through
/// unescaped while escaping stray high bytes (e.g. from blobs).
fn utf8_seq_len(z: &[u8], i: usize) -> Option<usize> {
    let c = z[i];
    let len = match c {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return None,
    };
    if i + len > z.len() {
        return None;
    }
    if z[i + 1..i + len]
        .iter()
        .all(|&b| (0x80..=0xbf).contains(&b))
    {
        std::str::from_utf8(&z[i..i + len]).ok().map(|_| len)
    } else {
        None
    }
}

/// Whether a statement produces a result set worth printing.
fn returns_rows(sql: &str) -> bool {
    let word = sql
        .trim_start()
        .split(|c: char| !c.is_ascii_alphabetic())
        .find(|w| !w.is_empty())
        .unwrap_or("")
        .to_ascii_uppercase();
    matches!(
        word.as_str(),
        "SELECT" | "PRAGMA" | "WITH" | "VALUES" | "EXPLAIN"
    )
}

/// Whether `sql` is a `PRAGMA` statement.
fn is_pragma(sql: &str) -> bool {
    sql.trim_start()
        .split(|c: char| !c.is_ascii_alphabetic())
        .find(|w| !w.is_empty())
        .is_some_and(|w| w.eq_ignore_ascii_case("PRAGMA"))
}

/// Whether `sql` is a data-modification statement (INSERT/UPDATE/DELETE/REPLACE,
/// possibly `WITH`-prefixed) whose row count feeds SQLite's `changes()` /
/// `total_changes()`. DDL and everything else leave those counters unchanged.
fn is_dml(sql: &str) -> bool {
    let lead = sql
        .trim_start()
        .split(|c: char| !c.is_ascii_alphabetic())
        .find(|w| !w.is_empty())
        .unwrap_or("")
        .to_ascii_uppercase();
    matches!(
        lead.as_str(),
        "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "WITH"
    )
}

/// Whether `sql` contains a `RETURNING` keyword (as a whole word, outside string
/// literals) — a CLI heuristic to route INSERT/UPDATE/DELETE … RETURNING to
/// `execute_returning` so the projected rows are printed.
fn has_returning(sql: &str) -> bool {
    // A statement-level RETURNING only rides on INSERT/UPDATE/DELETE/REPLACE
    // (optionally WITH-prefixed). A RETURNING token anywhere else — most notably
    // inside a `CREATE TRIGGER … BEGIN … END` body — is not a statement-level
    // RETURNING; routing such a statement to `execute_returning` would wrongly
    // surface `execute_returning expects INSERT/UPDATE/DELETE` instead of letting
    // the executor reject the body construct with SQLite's own message.
    let lead = sql
        .trim_start()
        .split(|c: char| !c.is_ascii_alphabetic())
        .find(|w| !w.is_empty())
        .unwrap_or("")
        .to_ascii_uppercase();
    if !matches!(
        lead.as_str(),
        "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "WITH"
    ) {
        return false;
    }
    let mut in_str = false;
    let mut word = String::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        if in_str {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                } else {
                    in_str = false;
                }
            }
            continue;
        }
        if c == '\'' {
            in_str = true;
        } else if c.is_alphabetic() || c == '_' {
            word.push(c);
        } else {
            if word.eq_ignore_ascii_case("returning") {
                return true;
            }
            word.clear();
        }
    }
    word.eq_ignore_ascii_case("returning")
}

/// Whether `sql` is a `PRAGMA name = value` setter (which mutates connection
/// state and so must run through `execute`, not `query`). The `= value` form is
/// the distinguishing mark; bare/`(arg)` getter pragmas have no `=`.
///
/// Exception: a handful of *row-returning* pragmas accept their argument in
/// either the `(arg)` or `=arg` form (`PRAGMA table_info=foo` is the same query
/// as `PRAGMA table_info(foo)`). Those `=arg` forms are getters, not setters, so
/// they must route to `query` and print their rows — never be mistaken for a
/// state-mutating setter just because they contain `=`.
/// The raw error message SQLite would report (without graphite's `Display`
/// prefix). Matches the text SQLite puts after `Error: in prepare, ` /
/// `Error: stepping, `.
fn raw_error_message(e: &graphitesql::Error) -> String {
    use graphitesql::Error as E;
    match e {
        E::Error(m)
        | E::ErrorAt(m, _)
        | E::Io(m)
        | E::CantOpen(m)
        | E::Constraint(m)
        | E::Parse(m)
        | E::ParseAt(m, _) => m.clone(),
        // SQLite's message: a corruption diagnostic stays out of it.
        E::Corrupt(_) | E::CorruptCode(..) | E::Busy | E::Unsupported(_) => {
            String::from(e.message())
        }
        // `Error` is non-exhaustive; fall back to Display for any future variant.
        other => format!("{other}"),
    }
}

/// The program of `sql` for `.scanstats vm` (`qrfScanStatusVm`): the rows
/// of `EXPLAIN sql`, which compiles the same program, and whether `sql`
/// is itself an `EXPLAIN` (whose listing is the program it explains, which
/// never runs). `None` if it does not compile.
fn scan_stats_vm_listing(
    conn: &Connection,
    sql: &str,
) -> Option<(Vec<Vec<graphitesql::Value>>, bool)> {
    let kw = |s: &str, k: &str| {
        s.get(..k.len()).is_some_and(|p| p.eq_ignore_ascii_case(k))
            && !s[k.len()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
    };
    let mut body = sql.trim_start();
    let explain = kw(body, "explain");
    if explain {
        body = body[7..].trim_start();
        if kw(body, "query") {
            let rest = body[5..].trim_start();
            if kw(rest, "plan") {
                body = rest[4..].trim_start();
            }
        }
    }
    let listing = hooks::quiet_auth(|| conn.query(&format!("EXPLAIN {body}"))).ok()?;
    Some((listing.rows, explain))
}

/// `sqlite3ErrStr(SQLITE_CORRUPT)`.
const CORRUPT_MSG: &str = "database disk image is malformed";

/// Whether the failed statement `sql` failed in `sqlite3_prepare` (the shell's
/// `Parse error`, from `save_err_msg(db, "in prepare", …)`) rather than in
/// `sqlite3_step` (a plain `Error`: QRF reports the step's `sqlite3_errmsg`).
///
/// graphitesql's public API compiles and runs a statement in one call, so the
/// phase is recovered by preparing the statement alone: `EXPLAIN <sql>`
/// compiles the program without running it, and a compile that fails with
/// the same error marks a prepare error. The probe only ever adds prepare
/// errors to the message-based [`is_prepare_error`]: a few prepare-time
/// diagnostics of SQLite are raised by graphitesql outside the compiler (an
/// unknown function is looked up when called, a shadow-table write is
/// refused by the connection), so a probe that compiles does not prove a
/// step error. The probe's authorizer callbacks are discarded (`.auth`
/// reports the real run only).
fn prepare_failed(conn: &Connection, e: &graphitesql::Error, sql: &str) -> bool {
    use graphitesql::Error as E;
    let msg = raw_error_message(e);
    match e {
        E::Parse(_) | E::ParseAt(..) => return true,
        E::Error(_) | E::ErrorAt(..) => {}
        // A database found corrupt when the statement takes its first lock
        // (`lockBtree`) fails at prepare: the probe hits it too.
        E::Corrupt(_) | E::CorruptCode(..) if e.message() == CORRUPT_MSG => {}
        // A corrupt schema text fails the statement's schema read
        // (`sqlite3ReadSchema`) at prepare: a read of the schema table
        // fails the same. (The text a DDL statement stores and fails to
        // parse back, `OP_ParseSchema`, is a step error.)
        E::Corrupt(_) if msg.starts_with("malformed database schema (") => {
            return hooks::quiet_auth(|| conn.query("EXPLAIN SELECT 1 FROM sqlite_schema"))
                .is_err_and(|p| raw_error_message(&p) == msg);
        }
        // A database locked when the statement's schema read opens it (the
        // deferred open) fails at prepare: the probe hits it too.
        E::Busy => {
            return hooks::quiet_auth(|| conn.query(&format!("EXPLAIN {}", sql.trim_start())))
                .is_err_and(|p| matches!(p, E::Busy));
        }
        _ => return is_prepare_error(e, &msg, sql),
    }
    let body = sql.trim_start();
    let is_explain = body
        .get(..7)
        .is_some_and(|k| k.eq_ignore_ascii_case("explain"));
    // An EXPLAIN only compiles its statement: any failure is the prepare's.
    if is_explain || is_prepare_error(e, &msg, sql) {
        return true;
    }
    hooks::quiet_auth(|| conn.query(&format!("EXPLAIN {body}")))
        .is_err_and(|p| raw_error_message(&p) == msg)
}

/// Whether an error occurs at *prepare* time (SQLite renders `in prepare,` and,
/// when it has a source position, a caret) rather than at *step* time
/// (`stepping,`, no caret). Syntax errors and every name/type-resolution / DDL
/// validation error are prepare-time; constraint violations and the handful of
/// run-time faults are step-time. The step set is enumerated (it is small and
/// stable) and everything else defaults to prepare, so a not-yet-listed prepare
/// error is classified correctly rather than mislabelled `stepping`.
fn is_prepare_error(e: &graphitesql::Error, msg: &str, sql: &str) -> bool {
    use graphitesql::Error as E;
    match e {
        E::Parse(_) | E::ParseAt(..) => true,
        // A constraint violation, a lock/busy, a corrupt/IO/open failure is a
        // run-time (step) error.
        E::Constraint(_)
        | E::Busy
        | E::BusySnapshot
        | E::Corrupt(_)
        | E::CorruptCode(..)
        | E::Io(_)
        | E::CantOpen(_) => false,
        // A generic error is prepare-time only when it is one of SQLite's finite
        // name-resolution / schema / DDL-validation diagnostics. Everything else —
        // vtab/FTS5 faults, the ALTER re-validation `error in …`, `SQL logic error`,
        // and other run-time messages — defaults to step (they are open-ended, so
        // enumerating the prepare set is the reliable direction).
        E::Error(_) | E::ErrorAt(..) => {
            // `no such module` is context-dependent: a query that references a
            // virtual table whose module is missing fails at prepare, but
            // `CREATE VIRTUAL TABLE … USING <module>` looks the module up when it
            // constructs the table, so sqlite reports that at step. The failing
            // statement is available, so distinguish on whether it is the CREATE.
            // A table-valued function's xFilter complaint (fsdir) is a
            // run-time error.
            if msg.starts_with("table function ") {
                return false;
            }
            // zipfile() is registered with nArg -1: its xStep checks the
            // argument count.
            if msg == "wrong number of arguments to function zipfile()" {
                return false;
            }
            if msg.starts_with("no such module") {
                return !sql.to_ascii_uppercase().contains("VIRTUAL TABLE");
            }
            // VACUUM does its work (re-running the schema's DDL, e.g. an
            // index with a missing collating sequence) inside OP_Vacuum; only
            // its schema-name lookup and the resolution of its INTO
            // expression happen at prepare (an unknown function there
            // passes under EXPLAIN: SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION).
            if sql
                .trim_start()
                .get(..6)
                .is_some_and(|k| k.eq_ignore_ascii_case("vacuum"))
            {
                return msg.starts_with("unknown database") || msg.starts_with("no such function");
            }
            // A variadic function that checks its argument count when called
            // (rtree.c's rtreecheck(), fts3.c's snippet()).
            if msg == "wrong number of arguments to function rtreecheck()"
                || msg == "wrong number of arguments to function snippet()"
            {
                return false;
            }
            // A module constructor's own diagnostics (fts4's `notindexed=` /
            // `content=` checks) come from OP_VCreate, at step.
            if (msg.starts_with("no such column") || msg.starts_with("no such table"))
                && sql.to_ascii_uppercase().contains("VIRTUAL TABLE")
            {
                return false;
            }
            const PREPARE_PREFIXES: &[&str] = &[
                // The authorizer runs while the statement is prepared.
                "not authorized",
                "no such column",
                "no such table",
                "no such function",
                "no such collation sequence",
                "no such index",
                "no such view",
                "no such trigger",
                // "no such module" is handled above (context-dependent).
                "ambiguous column name",
                // `misuse of aggregate function f()` (resolve.c) and the
                // `misuse of aggregate: f()` of expr.c's code generator.
                "misuse of aggregate",
                "misuse of window function",
                "no such window",
                "FILTER may not be used with non-aggregate",
                "ORDER BY may not be used with non-aggregate",
                "target object/alias may not appear in FROM clause",
                "wrong number of arguments to function",
                "too many arguments on",
                "duplicate column name",
                "row value misused",
                // sqlite3ExprListToValues (a parser action).
                "IN(...) element has",
                "aggregate functions are not allowed",
                "HAVING clause on a non-aggregate query",
                "SELECTs to the left and right of", // UNION/INTERSECT/EXCEPT arity
                "all VALUES must have the same number of terms",
                "cannot join using column",
                "unable to identify the object to be reindexed",
                "cannot drop ", // DROP COLUMN validation (last/PK/indexed column)
                "cannot rename columns of ",
                "virtual tables may not be altered",
                "use DROP ", // DROP <wrong-kind>: "use DROP TABLE/VIEW/INDEX to delete …"
                "sub-select returns",
                "table ", // "table X has N columns…" / "table X already exists"
                // sqlite3FixSrcList / sqlite3FixExpr (attach.c) and sqlite3CreateView.
                "view ",
                "trigger ",
                "index ",
                "parameters are not allowed in views",
                "there is already ",
                "unknown table option",
                // `unknown column "X" in foreign key definition`.
                "unknown column \"",
                "views may not be indexed",
                "virtual tables may not be indexed",
                "unsupported use of NULLS ",
                // parse.y's trigger-body rules.
                "the INDEXED BY clause is not allowed",
                "the NOT INDEXED clause is not allowed",
                "cannot use RETURNING in a trigger",
                "cannot add rowid alias",
                "error in generated column",
                "Cannot add a column to a view",
                "unknown database",
                "1st ORDER BY term",
                "ORDER BY term out of range",
                "default value of column",
                "object name reserved for internal use",
                "foreign key on ",
                "number of columns in foreign key",
                "parameters prohibited",
                "subqueries prohibited",
                // codeInteger, coding a column DEFAULT the parser kept.
                "hex literal too big",
                "no query solution",
                // A TVF whose required first argument is missing/unusable is a
                // prepare-time error (`SELECT * FROM generate_series()`).
                "first argument to \"generate_series()\"",
                // `likelihood(x, p)` with an out-of-range constant probability is a
                // prepare-time constant check (`nth_value`'s value check is step).
                "second argument to likelihood()",
                "missing datatype for",
                "unknown datatype for", // STRICT table column with an invalid type name
                "AUTOINCREMENT", // "… is only allowed on …" / "… not allowed on WITHOUT ROWID …"
                "cannot use DEFAULT on a generated column",
                "cannot use window functions in recursive",
                "circular reference", // a mutually-recursive CTE cycle
                "recursive aggregate queries not supported",
                "multiple references to recursive table",
                "multiple recursive references",
                "recursive reference in a subquery",
                // A qualified table name in a trigger-body INSERT/UPDATE/DELETE.
                "qualified table names are not allowed",
                "generated columns cannot",
                "must have at least one non-generated column",
                "Cannot add a UNIQUE",
                "Cannot add a PRIMARY KEY",
                "unsupported frame specification",
                "cannot create",
                "conflicting ON CONFLICT",
                "the NATURAL keyword",
                "a JOIN clause is required",
                "USING clause",
                "cannot have more than one primary key",
                "has more than one primary key",
                "PRIMARY KEY missing on table",
                "the \".\" operator prohibited",
                "cannot modify ",
                "cannot UPSERT a view",
                "ON CONFLICT clause does not match",
                "RANGE with offset",
                "GROUPS with offset",
                // A malformed foreign key (parent column not a unique key, arity
                // mismatch) is diagnosed when the DML is compiled.
                "foreign key mismatch",
                // `RAISE()` is only meaningful inside a trigger program; SQLite
                // rejects it while compiling any other statement.
                "RAISE() may only be used within a trigger-program",
                // `DISTINCT` inside a window function's argument list is a compile
                // error.
                "DISTINCT is not supported for window functions",
                // A non-deterministic function in a generated column / index
                // expression / partial-index WHERE is rejected at compile time.
                "non-deterministic functions prohibited",
                // `PRAGMA encoding = 'x'` (pragma.c runs while preparing).
                "unsupported encoding",
            ];
            // Patterns that carry a leading ordinal / function name, so a prefix
            // match won't do (`2nd ORDER BY term out of range`, `abs() may not be
            // used as a window function`).
            const PREPARE_CONTAINS: &[&str] = &[
                // `N columns assigned M values` (a SET row-value width).
                " columns assigned ",
                "ORDER BY term out of range",
                "GROUP BY term out of range",
                "ORDER BY term does not match any column",
                "may not be used as a window function",
                // cannotBeFunction (select.c).
                "' is not a function",
            ];
            PREPARE_PREFIXES.iter().any(|p| msg.starts_with(p))
                || PREPARE_CONTAINS.iter().any(|p| msg.contains(p))
                // "table/index/… already exists" is a prepare-time DDL diagnostic,
                // but VACUUM INTO's "output file already exists" is a run-time
                // (step) error despite the same suffix.
                || (msg.ends_with(" already exists") && msg != "output file already exists")
        }
        _ => false,
    }
}

/// The offending identifier a prepare-error message names, whose first source
/// occurrence SQLite's caret points at — but only for the specific error classes
/// SQLite actually renders a caret for. Many prepare errors (`no such table`,
/// `no such collation sequence`, `no such index/view/trigger`, the column-count and
/// row-value errors, …) carry no source position and show no caret, so they return
/// `None` here.
fn error_offending_token(msg: &str) -> Option<&str> {
    if let Some(rest) = msg
        .strip_prefix("near \"")
        .or_else(|| msg.strip_prefix("unrecognized token: \""))
    {
        return rest.split('"').next().filter(|t| !t.is_empty());
    }
    for pre in [
        "misuse of aggregate function ",
        "misuse of aggregate: ",
        "misuse of window function ",
        "wrong number of arguments to function ",
        "FILTER may not be used with non-aggregate ",
        "ORDER BY may not be used with non-aggregate ",
    ] {
        if let Some(rest) = msg.strip_prefix(pre) {
            return rest.split('(').next().filter(|t| !t.is_empty());
        }
    }
    // `second argument to likelihood() must be a constant …` carets the function
    // name (the parenthesised `NAME()` form; the un-parenthesised `second argument
    // to nth_value …` variant is a run-time error that never reaches this caret
    // path, and its space-bearing remainder is rejected below anyway).
    if let Some(rest) = msg.strip_prefix("second argument to ") {
        let name = rest.split('(').next().unwrap_or(rest);
        return (!name.is_empty() && !name.contains(' ')).then_some(name);
    }
    // Among the colon-delimited resolution errors, SQLite carets only these three
    // (the identifier is in the current statement's scope). The `no such column`
    // form may carry a trailing ` - should this be a string literal…` hint.
    for pre in [
        "no such column: ",
        "no such function: ",
        "ambiguous column name: ",
    ] {
        if let Some(rest) = msg.strip_prefix(pre) {
            let tok = rest.split(" - ").next().unwrap_or(rest);
            // Keep any surrounding double quotes: `SELECT "x"` carets the opening
            // quote (source is quoted), while `RENAME COLUMN nope` carets the bare
            // identifier (source is bare, message quotes it). `locate_offending`
            // tries the quoted form first, then the dequoted form, so each lands
            // where SQLite's does. A quoted name with an inner space is still valid.
            let ok = !tok.is_empty() && (tok.starts_with('"') || !tok.contains(' '));
            return ok.then_some(tok);
        }
    }
    // `unknown database X` (sqlite3TwoPartName's `%T`) carets the qualifier.
    if let Some(rest) = msg.strip_prefix("unknown database ")
        && !rest.is_empty()
        && !rest.contains(' ')
    {
        return Some(rest);
    }
    // `<kind> <name> already exists` carets the object name — but only for a table,
    // view, or trigger; the `index` form and the `there is already …` variant carry
    // no source position (no caret).
    for kind in ["table ", "view ", "trigger "] {
        if let Some(rest) = msg.strip_prefix(kind)
            && let Some(name) = rest.strip_suffix(" already exists")
        {
            return (!name.is_empty() && !name.contains(' ')).then_some(name);
        }
    }
    None
}

/// Byte offset of `token`'s first occurrence in `sql` that is not inside a
/// single-quoted string literal or a comment (SQLite's caret points at the code
/// occurrence, never one inside a string). A double-quoted `"ident"` is *not*
/// skipped — it is a valid identifier the token may itself be.
/// Locate the offending token for a caret, trying it verbatim first — a quoted
/// `"x"` in the source carets the opening quote — then, if the token was quoted
/// and no verbatim match was found, its dequoted inner form: a `no such column:
/// "nope"` message whose source spells the column bare (`RENAME COLUMN nope`)
/// carets the bare identifier. Each lands exactly where SQLite's caret does.
fn locate_offending(sql: &str, tok: &str) -> Option<usize> {
    locate_token(sql, tok).or_else(|| {
        tok.strip_prefix('"')
            .and_then(|t| t.strip_suffix('"'))
            .filter(|t| !t.is_empty())
            .and_then(|inner| locate_token(sql, inner))
    })
}

fn locate_token(sql: &str, token: &str) -> Option<usize> {
    // A token that itself begins with `'` is an unterminated / malformed string
    // literal (`unrecognized token: "'abc"`); the string-skipping below would hide
    // it, so search plainly.
    if token.starts_with('\'') {
        return sql.find(token);
    }
    let b = sql.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' => {
                // Skip a single-quoted string (doubled '' is an escaped quote).
                i += 1;
                while i < b.len() {
                    if b[i] == b'\'' {
                        if i + 1 < b.len() && b[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'-' if i + 1 < b.len() && b[i + 1] == b'-' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            _ => {
                if sql[i..].starts_with(token) {
                    return Some(i);
                }
                i += 1;
            }
        }
    }
    None
}

/// Render an error the way the SQLite CLI does for the failed statement `sql`:
/// `Error: in prepare, <msg>` (with a source line and `^--- error here` caret when
/// the message names a locatable token) for a prepare-time error, or
/// `Error: stepping, <msg>[ (<code>)]` for a step-time error (the extended result
/// code is shown when it is not the generic `SQLITE_ERROR`).
/// Build the two-line `  <source>\n<caret>` block the SQLite shell prints under an
/// error, given the offending statement `src` and the byte `off`set of the error
/// token within it. Mirrors `shell_error_context`: a far-right token is kept visible
/// by sliding the displayed line's start forward while the offset exceeds 50 (on
/// char boundaries), the line is capped at 78 bytes, and the caret flips from the
/// right-pointing form (`^--- error here`) to the left-pointing one
/// (`error here ---^`) once the offset reaches 25.
/// Render SQLite's `^--- error here` source-context block for an error at byte
/// offset `off` within `src` — a faithful port of the shell's
/// `shell_error_context` (`src/shell.c.in`). `src` is the SQL that was prepared,
/// i.e. from the failing statement to the end of the input buffer; the block
/// shows a ≤78-byte window around the offset with every whitespace byte mapped
/// to a single space *in place* (so newlines/tabs collapse the text onto one
/// line without shifting the caret) and the caret at `off`.
fn caret_block(src: &str, off: usize) -> String {
    let bytes = src.as_bytes();
    // Slide the window start forward one codepoint at a time until the (byte)
    // offset is within 50 of it, exactly as the C does (decrementing the offset
    // for the lead byte and every UTF-8 continuation byte skipped).
    let mut start = 0usize;
    let mut ioff = off;
    while ioff > 50 {
        start += 1;
        ioff -= 1;
        while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
            start += 1;
            ioff -= 1;
        }
    }
    // Displayed slice: from `start`, with the trailing line terminator dropped
    // (SQLite's line reader strips it before the buffer reaches prepare, so the
    // context never ends in a mapped-newline space), then capped at 78 bytes
    // without splitting a codepoint.
    let rest = src[start..].trim_end_matches(['\n', '\r']);
    let mut len = rest.len().min(78);
    while len > 0 && !rest.is_char_boundary(len) {
        len -= 1;
    }
    // Map each ASCII-whitespace byte to a space in place (`IsSpace` → ' '). Only
    // bytes < 0x80 are touched, so the result stays valid UTF-8 and the same
    // byte length, keeping the caret offset correct.
    let mut shown = rest.as_bytes()[..len].to_vec();
    for b in shown.iter_mut() {
        if matches!(*b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
            *b = b' ';
        }
    }
    let shown = String::from_utf8(shown).unwrap_or_default();
    let caret = if ioff < 25 {
        format!("{}^--- error here", " ".repeat(2 + ioff))
    } else {
        format!("{}error here ---^", " ".repeat(2 + ioff - 14))
    };
    format!("  {shown}\n{caret}")
}

fn is_pragma_setter(sql: &str) -> bool {
    let rest = sql.trim_start();
    let mut words = rest.split(|c: char| !c.is_ascii_alphabetic());
    let first = words.find(|w| !w.is_empty()).unwrap_or("");
    if !first.eq_ignore_ascii_case("PRAGMA") || !sql.contains('=') {
        return false;
    }
    // The pragma name: everything after PRAGMA up to `=`/`(`/`.`, last dotted part.
    let target = rest[first.len()..]
        .split(['=', '('])
        .next()
        .unwrap_or("")
        .trim();
    let name = target.rsplit('.').next().unwrap_or(target).trim();
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "table_info"
            | "table_xinfo"
            | "table_list"
            | "index_list"
            | "index_info"
            | "index_xinfo"
            | "foreign_key_list"
            | "foreign_key_check"
    )
}

/// A `PRAGMA [schema.]name = value` setter that SQLite still reports a result
/// row for: returns the equivalent getter (`PRAGMA [schema.]name`) to re-query
/// and print after the side effect has run. Currently only `journal_mode`, which
/// echoes the resulting journal mode (every other common setter is silent).
/// Any `schema.` qualifier is preserved so a per-database setter reads back from
/// the same database.
fn pragma_setter_result_query(sql: &str) -> Option<String> {
    let rest = sql.trim_start();
    if rest.len() < 6 || !rest[..6].eq_ignore_ascii_case("pragma") {
        return None;
    }
    // The target (possibly `schema.name`) is everything between PRAGMA and `=`.
    let target = rest[6..].split('=').next()?.trim();
    let name = target.rsplit('.').next().unwrap_or(target).trim();
    // Setters whose `= value` form itself echoes the resulting value (SQLite prints
    // it), as opposed to the silent setters (`synchronous`, `temp_store`, …). Each
    // stores the value, so re-querying the getter reproduces the echoed line.
    if matches!(
        name.to_ascii_lowercase().as_str(),
        "journal_mode"
            | "busy_timeout"
            | "threads"
            | "secure_delete"
            | "soft_heap_limit"
            | "wal_autocheckpoint"
            | "journal_size_limit"
            | "analysis_limit"
            | "max_page_count"
    ) {
        Some(format!("PRAGMA {target}"))
    } else {
        None
    }
}

/// Split a batch into statements on `;`, respecting single-quoted strings so a
/// `;` inside a literal does not split it. (Good enough for a shell; the engine
/// re-parses each piece.)
/// Whether `s` holds anything other than whitespace and SQL comments — the
/// shell's `_all_whitespace()` test. At end-of-input the trailing (unterminated
/// by `;`) buffer is executed only when this is true, so a complete statement
/// missing its final `;` runs (matching SQLite, which completes the buffer at
/// EOF) while a trailing comment or blank line is silently discarded rather than
/// raising an `empty statement` error. Line (`--`) and block (`/* */`) comments
/// are skipped; an unterminated block comment counts as all-whitespace (as in
/// SQLite), so it too is discarded.
fn has_sql_content(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            // Whitespace and bare statement separators carry no SQL — a chunk of
            // only comments/`;` (e.g. `split_statements` re-attaches the `;` to a
            // `/* c */` between statements) is an empty statement, not content.
            b' ' | b'\t' | b'\r' | b'\n' | 0x0c | b';' => i += 1,
            b'-' if b.get(i + 1) == Some(&b'-') => {
                i += 2;
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            _ => return true,
        }
    }
    false
}

fn split_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_str = false;
    // A `;` ends the statement when the text up to it is complete by
    // `sqlite3_complete`: not inside a quoted name, and inside a CREATE
    // TRIGGER only as the `END;` that closes its body (any other `BEGIN`,
    // `CASE` or `END` word, `CREATE TABLE begin(…)` included, opens nothing).
    // `--`/`/* */` comments are copied through untokenized, so a `;`/`'`
    // inside one does not confuse the split.
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        if in_str {
            cur.push(c);
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    cur.push(chars.next().unwrap());
                } else {
                    in_str = false;
                }
            }
            continue;
        }
        // A `--` line comment or `/* */` block comment carries no SQL: copy it
        // verbatim (byte-preservation) but tokenize nothing inside it.
        if c == '-' && chars.peek() == Some(&'-') {
            cur.push(c);
            while let Some(&n) = chars.peek() {
                cur.push(chars.next().unwrap());
                if n == '\n' {
                    break;
                }
            }
            continue;
        }
        if c == '/' && chars.peek() == Some(&'*') {
            cur.push(c);
            cur.push(chars.next().unwrap()); // the `*`
            while let Some(cc) = chars.next() {
                cur.push(cc);
                if cc == '*' && chars.peek() == Some(&'/') {
                    cur.push(chars.next().unwrap());
                    break;
                }
            }
            continue;
        }
        match c {
            '\'' => {
                in_str = true;
                cur.push(c);
            }
            ';' if graphitesql::util::complete::complete(format!("{cur};").as_bytes()) => {
                // Re-attach the terminating `;` so the engine can tell a
                // `;`-truncated statement (`SELECT;` → `near ";": syntax error`)
                // apart from a genuine end-of-input truncation (`SELECT` at EOF →
                // `incomplete input`), exactly as SQLite's CLI does. A bare/blank
                // `;` stays empty so `run_sql_batch` skips it as a no-op.
                if !cur.trim().is_empty() {
                    cur.push(';');
                }
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}
