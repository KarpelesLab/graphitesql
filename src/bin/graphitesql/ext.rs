//! Shell features layered on the core `Shell`: database opening (`open_db`,
//! `.open` and its options), bind parameters (`.parameter`), `.eqp`, `.timer`,
//! `.help`, safe-mode enforcement, and the shell-registered SQL functions
//! (`tryeval()`, `diskused()`, `sha3_query()`, `readfile()`, …).

use super::help::{A_USAGE, AZ_HELP};
use super::*;
use graphitesql::exec::eval::Params;

/// `openMode` values.
pub const OPEN_UNSPEC: u8 = 0;
pub const OPEN_NORMAL: u8 = 1;
pub const OPEN_APPENDVFS: u8 = 2;
pub const OPEN_ZIPFILE: u8 = 3;
pub const OPEN_DESERIALIZE: u8 = 4;
pub const OPEN_HEXDB: u8 = 5;

/// `.eqp` levels (`AUTOEQP_*`).
pub const AUTOEQP_ON: u8 = 1;
pub const AUTOEQP_TRIGGER: u8 = 2;
pub const AUTOEQP_FULL: u8 = 3;

/// How the next database open behaves (`openFlags` + `openMode` + `szMax`).
#[derive(Clone, Default)]
pub struct OpenOpts {
    pub mode: u8,
    pub readonly: bool,
    /// `SQLITE_OPEN_CREATE` cleared (`--ifexists`).
    pub no_create: bool,
    pub nofollow: bool,
    pub sz_max: i64,
}

// --- glob / like (`sqlite3_strglob`, `sqlite3_strlike`) ----------------------

/// `sqlite3_strglob(pattern, z) == 0`: case-sensitive GLOB with `*`, `?`, `[...]`.
pub fn str_glob(pat: &str, z: &str) -> bool {
    fn m(p: &[u8], z: &[u8]) -> bool {
        let (mut pi, mut zi) = (0usize, 0usize);
        while pi < p.len() {
            let c = p[pi];
            pi += 1;
            match c {
                b'*' => {
                    while pi < p.len() && (p[pi] == b'*' || p[pi] == b'?') {
                        if p[pi] == b'?' {
                            if zi >= z.len() {
                                return false;
                            }
                            zi += 1;
                        }
                        pi += 1;
                    }
                    if pi >= p.len() {
                        return true;
                    }
                    while zi <= z.len() {
                        if m(&p[pi..], &z[zi..]) {
                            return true;
                        }
                        zi += 1;
                    }
                    return false;
                }
                b'?' => {
                    if zi >= z.len() {
                        return false;
                    }
                    zi += 1;
                }
                b'[' => {
                    if zi >= z.len() {
                        return false;
                    }
                    let ch = z[zi];
                    zi += 1;
                    let mut invert = false;
                    let mut seen = false;
                    if pi < p.len() && p[pi] == b'^' {
                        invert = true;
                        pi += 1;
                    }
                    if pi < p.len() && p[pi] == b']' {
                        seen |= ch == b']';
                        pi += 1;
                    }
                    let mut prior = 0u8;
                    while pi < p.len() && p[pi] != b']' {
                        let c2 = p[pi];
                        pi += 1;
                        if c2 == b'-' && pi < p.len() && p[pi] != b']' && prior > 0 {
                            let hi = p[pi];
                            pi += 1;
                            seen |= ch >= prior && ch <= hi;
                            prior = 0;
                        } else {
                            seen |= ch == c2;
                            prior = c2;
                        }
                    }
                    if pi >= p.len() || seen == invert {
                        return false;
                    }
                    pi += 1;
                }
                _ => {
                    if zi >= z.len() || z[zi] != c {
                        return false;
                    }
                    zi += 1;
                }
            }
        }
        zi == z.len()
    }
    m(pat.as_bytes(), z.as_bytes())
}

/// `sqlite3_strlike(pattern, z, 0) == 0`: ASCII-case-insensitive LIKE.
pub fn str_like(pat: &str, z: &str) -> bool {
    fn m(p: &[u8], z: &[u8]) -> bool {
        let (mut pi, mut zi) = (0usize, 0usize);
        while pi < p.len() {
            let c = p[pi];
            pi += 1;
            match c {
                b'%' => {
                    while pi < p.len() && (p[pi] == b'%' || p[pi] == b'_') {
                        if p[pi] == b'_' {
                            if zi >= z.len() {
                                return false;
                            }
                            zi += utf8_len(z, zi);
                        }
                        pi += 1;
                    }
                    if pi >= p.len() {
                        return true;
                    }
                    while zi <= z.len() {
                        if m(&p[pi..], &z[zi..]) {
                            return true;
                        }
                        if zi == z.len() {
                            break;
                        }
                        zi += utf8_len(z, zi);
                    }
                    return false;
                }
                b'_' => {
                    if zi >= z.len() {
                        return false;
                    }
                    zi += utf8_len(z, zi);
                }
                _ => {
                    if zi >= z.len() || !z[zi].eq_ignore_ascii_case(&c) {
                        return false;
                    }
                    zi += 1;
                }
            }
        }
        zi == z.len()
    }
    fn utf8_len(z: &[u8], i: usize) -> usize {
        let mut n = 1;
        while i + n < z.len() && (z[i + n] & 0xC0) == 0x80 {
            n += 1;
        }
        n
    }
    m(pat.as_bytes(), z.as_bytes())
}

// --- .help (`showHelp`) ------------------------------------------------------

/// `showHelp`: the help text for `pattern` and the number of matching commands.
pub fn show_help(pattern: Option<&str>) -> (String, usize) {
    let mut out = String::new();
    let mut n = 0usize;
    let pat = match pattern {
        None => "[a-z]",
        Some("-a" | "-all" | "--all") => ".",
        Some("0") => {
            let mut show = false;
            for h in AZ_HELP {
                if h.starts_with('.') {
                    show = false;
                } else if let Some(rest) = h.strip_prefix(',') {
                    show = true;
                    out.push('.');
                    out.push_str(rest);
                    out.push('\n');
                    n += 1;
                } else if show {
                    out.push_str(h);
                    out.push('\n');
                }
            }
            return (out, n);
        }
        Some(p) => p,
    };
    let z_pat = format!(".{}*", pat.strip_prefix('.').unwrap_or(pat));
    let mut hit: Option<&str> = None;
    let mut j = 0usize;
    for (i, h) in AZ_HELP.iter().enumerate() {
        if str_glob(&z_pat, h) {
            if let Some(prev) = hit {
                out.push_str(prev);
                out.push('\n');
            }
            hit = Some(h);
            j = i + 1;
            n += 1;
        }
    }
    if n > 0 {
        let hit = hit.unwrap_or("");
        if n == 1 {
            if let Some((_, u)) = A_USAGE.iter().find(|(c, _)| str_glob(&z_pat, c)) {
                out.push_str(u);
                out.push('\n');
            } else {
                out.push_str(hit);
                out.push('\n');
                while j < AZ_HELP.len() - 1 && AZ_HELP[j].starts_with(' ') {
                    out.push_str(AZ_HELP[j]);
                    out.push('\n');
                    j += 1;
                }
            }
        } else {
            out.push_str(hit);
            out.push('\n');
        }
        return (out, n);
    }
    let z_pat = format!("%{pat}%");
    let mut i = 0usize;
    let mut j = 0usize;
    while i < AZ_HELP.len() {
        let h = AZ_HELP[i];
        if h.starts_with(',') {
            while i < AZ_HELP.len() - 1 && AZ_HELP[i + 1].starts_with(' ') {
                i += 1;
            }
            i += 1;
            continue;
        }
        if h.starts_with('.') {
            j = i;
        }
        if str_like(&z_pat, h) {
            out.push_str(AZ_HELP[j]);
            out.push('\n');
            while j < AZ_HELP.len() - 1 && AZ_HELP[j + 1].starts_with(' ') {
                j += 1;
                out.push_str(AZ_HELP[j]);
                out.push('\n');
            }
            i = j;
            n += 1;
        }
        i += 1;
    }
    (out, n)
}

// --- bind parameters ----------------------------------------------------------

/// Scan a statement for bind parameters with SQLite's numbering; index 0 is
/// parameter 1. `Some(":name")` for named parameters, `None` for `?`/`?NNN`.
pub fn scan_params(sql: &str) -> Vec<Option<String>> {
    scan_param_spans(sql).0
}

/// A parameter token's `(start, end, slot)`: its byte span and 1-based slot.
pub type ParamSpan = (usize, usize, usize);

/// [`scan_params`] plus where each parameter token sits: `(start, end, slot)`
/// byte spans (slot 1-based), for `sqlite3_expanded_sql`.
pub fn scan_param_spans(sql: &str) -> (Vec<Option<String>>, Vec<ParamSpan>) {
    let mut spans = Vec::new();
    let b = sql.as_bytes();
    let mut i = 0;
    let mut next_auto = 1usize;
    let mut slots: Vec<Option<String>> = Vec::new();
    let ensure = |slots: &mut Vec<Option<String>>, num: usize| {
        if num > slots.len() {
            slots.resize(num, None);
        }
    };
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`' | b'[') => {
                let close = if q == b'[' { b']' } else { q };
                i += 1;
                while i < b.len() {
                    if b[i] == close {
                        if close != b']' && i + 1 < b.len() && b[i + 1] == close {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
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
            b'?' => {
                let tok = i;
                i += 1;
                let start = i;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                if i > start {
                    if let Ok(num) = sql[start..i].parse::<usize>()
                        && num > 0
                        && num <= 32766
                    {
                        ensure(&mut slots, num);
                        next_auto = next_auto.max(num + 1);
                        spans.push((tok, i, num));
                    }
                } else {
                    ensure(&mut slots, next_auto);
                    spans.push((tok, i, next_auto));
                    next_auto += 1;
                }
            }
            b':' | b'@' | b'$' => {
                let start = i;
                i += 1;
                let nstart = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 0x80)
                {
                    i += 1;
                }
                if i > nstart {
                    let name = &sql[start..i];
                    match slots.iter().position(|s| s.as_deref() == Some(name)) {
                        Some(k) => spans.push((start, i, k + 1)),
                        None => {
                            ensure(&mut slots, next_auto);
                            slots[next_auto - 1] = Some(name.to_string());
                            spans.push((start, i, next_auto));
                            next_auto += 1;
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
    (slots, spans)
}

/// `sqlite3_strlike("_NAN", zVar, 0)` and friends: a sigil plus `NAN`/`INF`.
fn sigil_word(var: &str, word: &str) -> bool {
    var.len() == word.len() + 1 && var.is_char_boundary(1) && var[1..].eq_ignore_ascii_case(word)
}

/// Seconds since the epoch, with microseconds (`timeOfDay`).
fn time_of_day() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Process user and system CPU seconds (`getrusage`), read from
/// `/proc/self/stat` where available.
fn cpu_times() -> (f64, f64) {
    let Ok(s) = std::fs::read_to_string("/proc/self/stat") else {
        return (0.0, 0.0);
    };
    let Some(p) = s.rfind(')') else {
        return (0.0, 0.0);
    };
    let f: Vec<&str> = s[p + 1..].split_whitespace().collect();
    // After the comm field: state is f[0]; utime is field 14 => f[11].
    let tick = |k: usize| f.get(k).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) / 100.0;
    (tick(11), tick(12))
}

/// The SQL-literal rendering of a value (`quote()`).
pub fn sql_literal(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Integer(i) => i.to_string(),
        Value::Real(_) => qrf_text(v),
        Value::Text(t) => format!("'{}'", t.as_str().replace('\'', "''")),
        Value::Blob(b) => {
            let mut s = String::from("X'");
            for c in b.iter() {
                s.push_str(&format!("{c:02X}"));
            }
            s.push('\'');
            s
        }
    }
}

impl Shell {
    // --- opening the database ---------------------------------------------

    /// `open_db`: open the database named by `self.filename` if it is not open
    /// yet. With `keepalive`, a failure falls back to an in-memory database
    /// instead of exiting. Returns whether the requested database opened.
    pub(crate) fn open_db(&mut self, conn: &mut Connection, keepalive: bool) -> bool {
        if self.db_open {
            if self.safe_mode_persist && !self.auth_on {
                install_safe_auth(conn);
            }
            return true;
        }
        let mut name = self.filename.clone();
        if name.starts_with("~/")
            && !std::path::Path::new(&name).exists()
            && let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            name = format!("{home}{}", &name[1..]);
        }
        if self.open.mode == OPEN_UNSPEC {
            self.open.mode = if name.is_empty() || name == ":memory:" {
                OPEN_NORMAL
            } else {
                super::archive::deduce_database_type(&name, false)
            };
        }
        let res = self.open_connection(&name);
        let ok = res.is_ok();
        *conn = match res {
            Ok(c) => c,
            Err(msg) => {
                eprintln!("Error: unable to open database \"{name}\": {msg}");
                if !keepalive {
                    crate::cli_exit(1);
                }
                eprintln!("Notice: using substitute in-memory database instead of \"{name}\"");
                Connection::open_memory().expect("in-memory database")
            }
        };
        self.db_open = true;
        // Like the sqlite3 shell, run in defensive mode (shadow tables
        // read-only) unless started with `--unsafe-testing`.
        conn.set_defensive(!crate::UNSAFE_TESTING.with(|u| u.get()));
        // The shell runs with SQLITE_CONFIG_URI on: ATTACH reads URIs.
        conn.set_uri_filenames(true);
        // The sqlite3 shell is built with SQLITE_DQS=0: a new connection takes
        // no double-quoted string literals (`.dbconfig dqs_dml on` enables).
        conn.set_dqs_dml(false);
        conn.set_dqs_ddl(false);
        // open_db: SQLITE_DBCONFIG_STMT_SCANSTATUS follows `.scanstats`.
        conn.set_stmt_scanstatus(self.scanstats != 0);
        self.register_functions(conn);
        if self.open.mode == OPEN_ZIPFILE {
            self.open_zip_table(conn, &name);
        }
        if self.safe_mode_persist {
            install_safe_auth(conn);
        }
        ok
    }

    /// Open `name` per the pending open options, mapping failures to SQLite's
    /// `sqlite3_errmsg` wording.
    fn open_connection(&self, name: &str) -> Result<Connection, String> {
        let cantopen = || String::from("unable to open database file");
        let o = &self.open;
        match o.mode {
            OPEN_DESERIALIZE | OPEN_HEXDB => {
                let bytes = if o.mode == OPEN_DESERIALIZE {
                    std::fs::read(name).ok()
                } else {
                    None
                };
                match bytes {
                    Some(b) if !b.is_empty() => {
                        Connection::deserialize(&b).map_err(|e| raw_error_message(&e))
                    }
                    _ => Connection::open_memory().map_err(|e| raw_error_message(&e)),
                }
            }
            OPEN_APPENDVFS => Err(String::from("no such vfs: apndvfs")),
            OPEN_ZIPFILE => Connection::open_memory().map_err(|e| raw_error_message(&e)),
            _ => {
                if name.is_empty() || name == ":memory:" {
                    return Connection::open_memory().map_err(|e| raw_error_message(&e));
                }
                if name.starts_with("file:") {
                    // The shell runs with SQLITE_CONFIG_URI on.
                    use graphitesql::vfs::OpenFlags;
                    let flags = if o.readonly {
                        OpenFlags::READ_ONLY
                    } else if o.no_create {
                        OpenFlags::READ_WRITE
                    } else {
                        OpenFlags::READ_WRITE_CREATE
                    };
                    return Connection::open_uri(name, flags).map_err(|e| match e {
                        graphitesql::Error::CantOpen(_) | graphitesql::Error::Io(_) => cantopen(),
                        e => raw_error_message(&e),
                    });
                }
                let path = std::path::Path::new(name);
                if o.nofollow
                    && path
                        .symlink_metadata()
                        .is_ok_and(|m| m.file_type().is_symlink())
                {
                    return Err(cantopen());
                }
                let exists = path.exists();
                if o.readonly {
                    if !exists {
                        return Err(cantopen());
                    }
                    return Connection::open_readonly(name).map_err(|e| raw_error_message(&e));
                }
                let empty = path.metadata().is_ok_and(|m| m.is_file() && m.len() == 0);
                if exists && !empty {
                    Connection::open(name).map_err(|e| raw_error_message(&e))
                } else if o.no_create {
                    Err(cantopen())
                } else {
                    Connection::create(name).map_err(|_| cantopen())
                }
            }
        }
    }

    /// `.open ?OPTIONS? ?FILE?`.
    pub(crate) fn dot_cmd_open(&mut self, conn: &mut Connection, args: &[String]) -> i32 {
        let mut zfn: Option<String> = None;
        let mut new_flag = false;
        let mut o = OpenOpts::default();
        if self.safe_mode {
            o.readonly = true;
        }
        let mut sz_max = self.open.sz_max;
        let mut i = 1;
        while i < args.len() {
            let z = args[i].as_str();
            if option_match(z, "new") {
                new_flag = true;
            } else if option_match(z, "zip") && !self.safe_mode {
                o.mode = OPEN_ZIPFILE;
            } else if option_match(z, "append") && !self.safe_mode {
                o.mode = OPEN_APPENDVFS;
            } else if option_match(z, "readonly") {
                o.readonly = true;
            } else if option_match(z, "exclusive") {
            } else if option_match(z, "ifexists") {
                o.no_create = true;
            } else if option_match(z, "nofollow") {
                o.nofollow = true;
            } else if option_match(z, "deserialize") {
                o.mode = OPEN_DESERIALIZE;
            } else if option_match(z, "hexdb") {
                o.mode = OPEN_HEXDB;
            } else if option_match(z, "normal") {
                o.mode = OPEN_NORMAL;
            } else if option_match(z, "maxsize") && i + 1 < args.len() {
                i += 1;
                sz_max = integer_value(&args[i]);
            } else if z.starts_with('-') {
                eprintln!("unknown option: {z}");
                return 1;
            } else if zfn.is_some() {
                eprintln!("extra argument: \"{z}\"");
                return 1;
            } else {
                zfn = Some(z.to_string());
            }
            i += 1;
        }
        let _ = sz_max;
        // Close the existing database.
        if self.db_open {
            self.trace_close(self.trace_mask);
        }
        self.trace_mask = 0;
        self.auth_on = false;
        *conn = Connection::open_memory().expect("in-memory database");
        self.db_open = false;
        self.filename.clear();
        self.open = o;
        let mut opened = false;
        if zfn.is_some() || self.open.mode == OPEN_HEXDB {
            if new_flag
                && let Some(f) = &zfn
                && !self.safe_mode
            {
                let del = f.strip_prefix("file:").unwrap_or(f);
                let _ = std::fs::remove_file(del);
            }
            if self.safe_mode
                && self.open.mode != OPEN_HEXDB
                && zfn.as_deref().is_some_and(|f| f != ":memory:")
            {
                self.fail_if_safe_mode("cannot open disk-based database files in safe mode");
            }
            if self.open.mode == OPEN_HEXDB {
                let bytes = self.read_hex_db(zfn.as_deref());
                self.filename = zfn.clone().unwrap_or_default();
                match bytes.map(|b| Connection::deserialize(&b)) {
                    Some(Ok(c)) => {
                        *conn = c;
                        self.db_open = true;
                        self.register_functions(conn);
                        if self.safe_mode_persist {
                            install_safe_auth(conn);
                        }
                        opened = true;
                    }
                    Some(Err(e)) => {
                        eprintln!("Error: sqlite3_deserialize() returns {}", error_code(&e));
                    }
                    None => {}
                }
            } else {
                self.filename = zfn.clone().unwrap_or_default();
                opened = self.open_db(conn, true);
                let _ = opened;
                opened = true;
            }
        }
        if !opened {
            self.filename.clear();
            self.open_db(conn, false);
        }
        0
    }

    /// `readHexDb`: parse `.dbtotxt` output (from FILE, or the following input
    /// lines) into a database image.
    fn read_hex_db(&mut self, file: Option<&str>) -> Option<Vec<u8>> {
        let mut file_lines: Option<std::vec::IntoIter<String>> = None;
        let mut n_line: i64 = 0;
        if let Some(f) = file {
            match std::fs::read(f) {
                Ok(b) => {
                    let s = String::from_utf8_lossy(&b).into_owned();
                    file_lines = Some(
                        s.split_inclusive('\n')
                            .map(String::from)
                            .collect::<Vec<_>>()
                            .into_iter(),
                    );
                }
                Err(_) => {
                    eprintln!("cannot open \"{f}\" for reading");
                    return None;
                }
            }
        } else {
            n_line = self.lineno;
        }
        let from_input = file_lines.is_none();
        let mut next = |sh: &mut Shell| -> Option<String> {
            match file_lines.as_mut() {
                Some(it) => it.next(),
                None => sh.read_line(),
            }
        };
        // `sscanf` of `PREFIX %d WORD %d`.
        fn two_ints(line: &str, a: &str, b: &str) -> Option<(i64, i64)> {
            let rest = line.trim_start().strip_prefix(a)?;
            let rest = rest.trim_start();
            let end = rest
                .char_indices()
                .find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && (c == '-' || c == '+'))))
                .map_or(rest.len(), |(i, _)| i);
            let x = rest[..end].parse().ok()?;
            let rest = rest[end..].trim_start().strip_prefix(b)?;
            let y = leading_int(rest.trim_start())?;
            Some((x, y))
        }
        let mut failed = true;
        let mut a: Vec<u8> = Vec::new();
        n_line += 1;
        'parse: {
            let Some(first) = next(self) else {
                break 'parse;
            };
            let Some((n, pgsz)) = two_ints(&first, "| size", "pagesize") else {
                break 'parse;
            };
            if n < 0 {
                break 'parse;
            }
            if !(512..=65536).contains(&pgsz) || (pgsz & (pgsz - 1)) != 0 {
                eprintln!("invalid pagesize");
                break 'parse;
            }
            let sz = (n + pgsz - 1) & !(pgsz - 1);
            a = vec![0u8; sz as usize];
            let mut i_offset: i64 = 0;
            n_line += 1;
            while let Some(line) = next(self) {
                if let Some((_, k)) = two_ints(&line, "| page", "offset") {
                    i_offset = k;
                    n_line += 1;
                    continue;
                }
                if line.starts_with("| end ") {
                    break;
                }
                if let Some(rest) = line.strip_prefix('|') {
                    let rest = rest.trim_start();
                    if let Some(colon) = rest.find(':')
                        && let Ok(j) = rest[..colon].trim().parse::<i64>()
                    {
                        let vals: Vec<u8> = rest[colon + 1..]
                            .split_whitespace()
                            .take(16)
                            .map_while(|h| u32::from_str_radix(h, 16).ok().map(|x| x as u8))
                            .collect();
                        let off = i_offset + j;
                        if vals.len() == 16 && off >= 0 && off + 16 <= sz {
                            a[off as usize..off as usize + 16].copy_from_slice(&vals);
                        }
                    }
                }
                n_line += 1;
            }
            failed = false;
        }
        if failed {
            if from_input {
                while let Some(line) = self.read_line() {
                    n_line += 1;
                    if line.starts_with("| end ") {
                        break;
                    }
                }
                self.lineno = n_line;
            }
            eprintln!("Error on line {n_line} of --hexdb input");
            return None;
        }
        if from_input {
            self.lineno = n_line;
        }
        Some(a)
    }

    // --- .parameter ------------------------------------------------------------

    /// The bound values for `sql` (`bind_prepared_stmt`).
    pub(crate) fn bind_params(&self, sql: &str) -> Params {
        let slots = scan_params(sql);
        let mut p = Params::default();
        if slots.is_empty() {
            return p;
        }
        for (i, slot) in slots.iter().enumerate() {
            let var = slot.clone().unwrap_or_else(|| format!("?{}", i + 1));
            let v = if let Some((_, v)) = self.params.iter().find(|(k, _)| *k == var) {
                v.clone()
            } else if sigil_word(&var, "NAN") {
                // SQLite stores a bound NaN as NULL.
                Value::Null
            } else if sigil_word(&var, "INF") {
                Value::Real(f64::INFINITY)
            } else if let Some(n) = var.strip_prefix("$int_") {
                Value::Integer(leading_int(n).unwrap_or(0) as i32 as i64)
            } else if let Some(t) = var.strip_prefix("$text_") {
                Value::Text(t.into())
            } else if var == "$TIMER" {
                Value::Real(self.prev_timer)
            } else {
                Value::Null
            };
            p.positional.push(v.clone());
            if slot.is_some() {
                p.named.push((var, v));
            }
        }
        p
    }

    /// `.parameter CMD ...`.
    pub(crate) fn dot_cmd_parameter(&mut self, conn: &mut Connection, args: &[String]) -> i32 {
        let n_arg = args.len();
        let sub = args.get(1).map(String::as_str);
        if n_arg == 2 && sub == Some("clear") {
            self.params.clear();
            self.params_table = false;
        } else if n_arg == 2 && sub == Some("list") {
            let len = self
                .params
                .iter()
                .map(|(k, _)| k.chars().count())
                .max()
                .unwrap_or(0)
                .min(40);
            if len > 0 {
                let mut buf = String::new();
                for (k, v) in &self.params {
                    let q = quote_value(conn, v);
                    buf.push_str(&format!("{k:<len$} {q}\n"));
                }
                let _ = self.out.write_all(buf.as_bytes());
            }
        } else if n_arg == 2 && sub == Some("init") {
            self.params_table = true;
        } else if n_arg == 4 && sub == Some("set") {
            self.params_table = true;
            let key = args[2].clone();
            let expr = &args[3];
            let sql = format!("SELECT {expr}");
            let params = self.bind_params(&sql);
            let v = match conn.query_params(&sql, &params) {
                Ok(r) if r.columns.len() == 1 => r
                    .rows
                    .first()
                    .and_then(|row| row.first())
                    .cloned()
                    .unwrap_or(Value::Null),
                _ => Value::Text(expr.as_str().into()),
            };
            match self
                .params
                .binary_search_by(|(k, _)| k.as_bytes().cmp(key.as_bytes()))
            {
                Ok(pos) => self.params[pos].1 = v,
                Err(pos) => self.params.insert(pos, (key, v)),
            }
        } else if n_arg == 3 && sub == Some("unset") {
            self.params.retain(|(k, _)| *k != args[2]);
        } else {
            let (h, _) = show_help(Some("parameter"));
            let _ = self.out.write_all(h.as_bytes());
        }
        // shell.c.in falls through to `rc = 1` after every subcommand.
        1
    }

    // --- .eqp / .timer ---------------------------------------------------------

    /// `.eqp EQPMODE ?OUTPUTFILE?` (`dotCmdEqp`).
    pub(crate) fn dot_cmd_eqp(&mut self, args: &[String]) -> i32 {
        if args.len() == 2 || args.len() == 3 {
            match args[1].as_str() {
                "full" => self.mode.auto_eqp = AUTOEQP_FULL,
                "trigger" => self.mode.auto_eqp = AUTOEQP_TRIGGER,
                "trace" => {
                    eprintln!("\".eqp trace\" is only available in debug builds");
                    return 1;
                }
                z => self.mode.auto_eqp = boolean_value(z) as u8,
            }
            if args.len() == 3 {
                self.fail_if_safe_mode("cannot redirect .eqp output in safe mode");
                let mut z = args[2].as_str();
                let mut append = false;
                if let Some(r) = z.strip_prefix('>') {
                    z = r;
                }
                if let Some(r) = z.strip_prefix('>') {
                    z = r;
                    append = true;
                }
                if !append {
                    let _ = std::fs::remove_file(z);
                }
                self.eqp_file = Some(z.to_string());
            } else {
                self.eqp_file = None;
            }
            0
        } else {
            eprintln!("Usage: .eqp off|on|trace|trigger|full [OUTPUTFILE]");
            1
        }
    }

    /// The automatic `EXPLAIN QUERY PLAN` (and, for `full`, `EXPLAIN`) shown
    /// before a statement when `.eqp` is on.
    pub(crate) fn auto_eqp(&mut self, conn: &Connection, sql: &str, params: &Params) {
        if self.mode.auto_eqp == 0 || self.in_dot_cmd || explain_kind(sql) != 0 {
            return;
        }
        let mut bytes = Vec::new();
        let mut spec = self.exec_spec(0);
        // `.eqp trigger` (and `full`) turn SQLITE_DBCONFIG_TRIGGER_EQP on
        // for the plan, and back off unless it was on already.
        let trigger_eqp = conn.trigger_eqp();
        if self.mode.auto_eqp >= AUTOEQP_TRIGGER {
            conn.set_trigger_eqp(true);
        }
        for (kind, prefix) in [(2u8, "EXPLAIN QUERY PLAN "), (1u8, "EXPLAIN ")] {
            if kind == 1 && self.mode.auto_eqp < AUTOEQP_FULL {
                break;
            }
            // (`.eqp full` lists the program prepared for the plan, with its
            // `OP_Explain` opcodes: `sqlite3_stmt_explain(pStmt, 1)` after
            // `sqlite3_stmt_explain(pStmt, 2)` does not prepare it again.)
            let r = if kind == 2 {
                conn.query_params(&format!("{prefix}{sql}"), params)
            } else {
                conn.explain_eqp_program(sql)
            };
            if let Ok(r) = r
                && !r.rows.is_empty()
            {
                spec.style = if kind == 2 {
                    qrf::STYLE_EQP
                } else {
                    qrf::STYLE_EXPLAIN
                };
                bytes.extend(format_result(conn, &spec, &r, kind));
            }
        }
        if self.mode.auto_eqp >= AUTOEQP_TRIGGER && !trigger_eqp {
            conn.set_trigger_eqp(false);
        }
        if bytes.is_empty() {
            return;
        }
        if let Some(f) = &self.eqp_file {
            match std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(f)
            {
                Ok(mut fh) => {
                    let _ = fh.write_all(&bytes);
                    return;
                }
                Err(_) => {
                    let msg = format!("cannot open .eqp output file \"{f}\"\n");
                    let _ = self.out.write_all(msg.as_bytes());
                }
            }
        }
        let _ = self.out.write_all(&bytes);
    }

    /// `.timer on|off|once`.
    pub(crate) fn dot_cmd_timer(&mut self, args: &[String]) -> i32 {
        if args.len() == 2 {
            self.enable_timer = if args[1] == "once" {
                1
            } else {
                2 * boolean_value(&args[1]) as u8
            };
            0
        } else {
            eprintln!("Usage: .timer on|off|once");
            1
        }
    }

    /// `beginTimer`.
    pub(crate) fn begin_timer(&mut self) {
        if self.enable_timer != 0 {
            self.timer_begin = Some((time_of_day(), cpu_times()));
        }
    }

    /// `endTimer`.
    pub(crate) fn end_timer(&mut self) {
        if self.enable_timer == 0 {
            return;
        }
        let Some((t0, (u0, s0))) = self.timer_begin.take() else {
            return;
        };
        let t1 = time_of_day();
        let (u1, s1) = cpu_times();
        self.prev_timer = t1 - t0;
        let msg = format!(
            "Run Time: real {:.6} user {:.6} sys {:.6}\n",
            self.prev_timer,
            u1 - u0,
            s1 - s0
        );
        let _ = self.out.write_all(msg.as_bytes());
        if self.enable_timer == 1 {
            self.enable_timer = 0;
        }
    }

    /// `.help ?-all? ?PATTERN?`.
    pub(crate) fn dot_cmd_help(&mut self, args: &[String]) -> i32 {
        if args.len() >= 2 {
            let (h, n) = show_help(Some(&args[1]));
            let _ = self.out.write_all(h.as_bytes());
            if n == 0 {
                let _ = writeln!(self.out, "Nothing matches '{}'", args[1]);
            }
        } else {
            let (h, _) = show_help(None);
            let _ = self.out.write_all(h.as_bytes());
        }
        0
    }
}

/// `quote(v)` as rendered by the engine.
pub(crate) fn quote_value(conn: &Connection, v: &Value) -> String {
    let p = Params {
        positional: vec![v.clone()],
        named: Vec::new(),
    };
    match conn.query_params("SELECT quote(?1)", &p) {
        Ok(r) => text_of(r.rows.first().and_then(|row| row.first())),
        Err(_) => sql_literal(v),
    }
}

/// SQLite's primary result code for an error (used in a few messages).
fn error_code(e: &graphitesql::Error) -> i32 {
    match e {
        e if e.is_corrupt() => 11,
        _ => 1,
    }
}

// --- safe mode ------------------------------------------------------------------

thread_local! {
    /// Safe mode is in effect for the statement now running.
    pub static SAFE_NOW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// A safe-mode violation detected inside the authorizer; the shell reports
    /// it and exits once the statement returns.
    pub static SAFE_VIOLATION: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Record a safe-mode violation for a prohibited function call (the
/// `SQLITE_FUNCTION` arm of `safeModeAuth`); returns whether one occurred.
pub fn safe_function_violation(name: &str) -> bool {
    if !SAFE_NOW.with(|s| s.get()) {
        return false;
    }
    SAFE_VIOLATION.with(|v| {
        v.borrow_mut()
            .get_or_insert_with(|| format!("cannot use the {name}() function in safe mode"));
    });
    true
}

impl Shell {
    /// `.safe` (`dotCmdSafe`): enter safe mode for good and drop the
    /// side-effecting functions from the open connection.
    pub(crate) fn dot_cmd_safe(&mut self, conn: &mut Connection) -> i32 {
        SAFE_MODE.with(|s| s.set(true));
        self.safe_mode = true;
        self.safe_mode_persist = true;
        if self.db_open {
            for f in ["writefile", "zipfile", "tryeval", "expire"] {
                conn.unregister_function(f);
            }
        }
        0
    }
}

/// `safeModeAuth`: block ATTACH and file-touching functions.
pub fn install_safe_auth(conn: &Connection) {
    conn.set_authorizer(|op, _a1, a2, _a3, _a4| safe_auth(op, a2));
}

/// The decision of `safeModeAuth` for one request (recording any violation).
pub fn safe_auth(op: i32, a2: Option<&str>) -> i32 {
    const PROHIBITED: [&str; 8] = [
        "edit",
        "fts3_tokenizer",
        "load_extension",
        "readfile",
        "realpath",
        "writefile",
        "zipfile",
        "zipfile_cds",
    ];
    match op {
        24 => {
            SAFE_VIOLATION.with(|v| {
                v.borrow_mut()
                    .get_or_insert_with(|| "cannot run ATTACH in safe mode".into());
            });
            return 1;
        }
        31 => {
            if let Some(f) = a2
                && let Some(p) = PROHIBITED.iter().find(|p| p.eq_ignore_ascii_case(f))
            {
                SAFE_VIOLATION.with(|v| {
                    v.borrow_mut().get_or_insert_with(|| {
                        format!("cannot use the {p}() function in safe mode")
                    });
                });
                return 1;
            }
        }
        _ => {}
    }
    0
}
