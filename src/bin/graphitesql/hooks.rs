//! Connection-level shell hooks: `.trace` (`sql_trace_callback`), `.auth`
//! (`shellAuth`), `.log` (`shellLog`) and `.connection` (the `aAuxDb[]`
//! connection slots).
//!
//! graphitesql has no `sqlite3_trace_v2`/`sqlite3_config(SQLITE_CONFIG_LOG)`
//! hooks, so the shell raises those events itself around each statement it
//! runs. What that cannot see: statements that dot-commands run internally
//! (`.tables`, `.parameter set`, ...), trigger sub-programs (`-- TRIGGER x`),
//! and the program counter of a run-time error's `statement aborts at N`
//! log line (logged without the `at N`). `--row` lines are written before
//! the statement's result rather than interleaved with each row.

use super::ext::{self, scan_param_spans, str_glob};
use super::*;
use std::cell::RefCell;

/// `SQLITE_TRACE_*` event bits.
pub const TRACE_STMT: u32 = 0x01;
pub const TRACE_PROFILE: u32 = 0x02;
pub const TRACE_ROW: u32 = 0x04;
pub const TRACE_CLOSE: u32 = 0x08;

/// Number of `.connection` slots (`ArraySize(p->aAuxDb)`).
pub const N_AUX: usize = 5;

/// A file opened by `output_file_open` (`.trace FILE`, `.log FILE`).
pub enum HookOut {
    Stdout,
    Stderr,
    File(File),
}

impl HookOut {
    /// `output_file_open`: `stdout`, `stderr`, `off` (none), else a file
    /// (truncated). Safe mode allows no file.
    pub fn open(name: &str, safe_mode: bool) -> Option<HookOut> {
        match name {
            "stdout" => Some(HookOut::Stdout),
            "stderr" => Some(HookOut::Stderr),
            "off" => None,
            _ if safe_mode => None,
            _ => match File::create(name) {
                Ok(f) => Some(HookOut::File(f)),
                Err(_) => {
                    eprintln!("Error: cannot open \"{name}\"");
                    None
                }
            },
        }
    }

    pub fn put(&mut self, b: &[u8]) {
        match self {
            HookOut::Stdout => cli_stdout(b),
            HookOut::Stderr => cli_stderr(b),
            HookOut::File(f) => {
                let _ = f.write_all(b);
                let _ = f.flush();
            }
        }
    }
}

/// A parked `.connection` slot (`aAuxDb[i]`) and the per-connection shell
/// state that goes with it.
#[derive(Default)]
pub struct AuxSlot {
    pub conn: Option<Connection>,
    pub filename: String,
    pub db_open: bool,
    pub trace_mask: u32,
    pub auth_on: bool,
    pub params: Vec<(String, Value)>,
    pub params_table: bool,
}

thread_local! {
    /// `.auth --deny GLOB` / `--ignore GLOB`.
    static AUTH_GLOBS: RefCell<(Option<String>, Option<String>)> =
        const { RefCell::new((None, None)) };
    /// `authorizer: ...` lines not yet copied to the shell's output.
    static AUTH_OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// `azAction[]` of `shellAuth`.
const AUTH_ACTIONS: [&str; 34] = [
    "",
    "CREATE_INDEX",
    "CREATE_TABLE",
    "CREATE_TEMP_INDEX",
    "CREATE_TEMP_TABLE",
    "CREATE_TEMP_TRIGGER",
    "CREATE_TEMP_VIEW",
    "CREATE_TRIGGER",
    "CREATE_VIEW",
    "DELETE",
    "DROP_INDEX",
    "DROP_TABLE",
    "DROP_TEMP_INDEX",
    "DROP_TEMP_TABLE",
    "DROP_TEMP_TRIGGER",
    "DROP_TEMP_VIEW",
    "DROP_TRIGGER",
    "DROP_VIEW",
    "INSERT",
    "PRAGMA",
    "READ",
    "SELECT",
    "TRANSACTION",
    "UPDATE",
    "ATTACH",
    "DETACH",
    "ALTER_TABLE",
    "REINDEX",
    "ANALYZE",
    "CREATE_VTABLE",
    "DROP_VTABLE",
    "FUNCTION",
    "SAVEPOINT",
    "RECURSIVE",
];

/// `%Q`.
fn q(z: Option<&str>) -> String {
    match z {
        None => String::from("NULL"),
        Some(s) => format!("'{}'", s.replace('\'', "''")),
    }
}

/// Install `shellAuth` on `conn`: report each authorization request, deny or
/// ignore those matching the `--deny`/`--ignore` globs, and still enforce safe
/// mode.
fn install_shell_auth(conn: &Connection) {
    conn.set_authorizer(|op, a1, a2, a3, a4| {
        let name = AUTH_ACTIONS.get(op as usize).copied().unwrap_or("");
        let msg = format!("{name} {} {} {} {}", q(a1), q(a2), q(a3), q(a4));
        let (deny, ignore) = AUTH_GLOBS.with(|g| g.borrow().clone());
        let (res, rc) = if deny.as_deref().is_some_and(|g| str_glob(g, &msg)) {
            ("DENY", 1)
        } else if ignore.as_deref().is_some_and(|g| str_glob(g, &msg)) {
            ("IGNORE", 2)
        } else {
            ("OK", 0)
        };
        AUTH_OUT.with(|o| {
            o.borrow_mut()
                .extend_from_slice(format!("authorizer: {msg} -> {res}\n").as_bytes())
        });
        if ext::SAFE_NOW.with(|s| s.get()) && ext::safe_auth(op, a2) != 0 {
            return 1;
        }
        rc
    });
}

/// SQLite's extended result code for an error, for `.log` lines.
fn log_code(e: &graphitesql::Error) -> i32 {
    use graphitesql::Error as E;
    match e {
        E::Constraint(m) => {
            let starts = |p: &str| m.starts_with(p);
            if starts("UNIQUE constraint failed") {
                2067
            } else if starts("NOT NULL constraint failed") {
                1299
            } else if starts("CHECK constraint failed") {
                275
            } else if starts("FOREIGN KEY constraint failed") {
                787
            } else if starts("cannot store ") {
                3091
            } else if starts("PRIMARY KEY") {
                1555
            } else {
                19
            }
        }
        other => other.code(),
    }
}

/// Run `f` (a compile-only probe of a failed statement) without keeping the
/// `authorizer:` lines or safe-mode violation its authorizer calls record.
pub(crate) fn quiet_auth<R>(f: impl FnOnce() -> R) -> R {
    let n = AUTH_OUT.with(|o| o.borrow().len());
    let violation = ext::SAFE_VIOLATION.with(|v| v.borrow().clone());
    let r = f();
    AUTH_OUT.with(|o| o.borrow_mut().truncate(n));
    ext::SAFE_VIOLATION.with(|v| *v.borrow_mut() = violation);
    r
}

/// Take the pending `authorizer:` lines.
pub(crate) fn take_auth_out() -> Vec<u8> {
    AUTH_OUT.with(|o| std::mem::take(&mut *o.borrow_mut()))
}

/// Queue `b` as pending `authorizer:` lines (after those pending).
pub(crate) fn put_auth_out(b: &[u8]) {
    AUTH_OUT.with(|o| o.borrow_mut().extend_from_slice(b));
}

/// Whether `authorizer:` lines are pending.
pub(crate) fn auth_pending() -> bool {
    AUTH_OUT.with(|o| !o.borrow().is_empty())
}

impl Shell {
    /// Copy pending `authorizer:` lines to the output.
    pub(crate) fn drain_auth(&mut self) {
        let b = AUTH_OUT.with(|o| std::mem::take(&mut *o.borrow_mut()));
        if !b.is_empty() {
            let _ = self.out.write_all(&b);
        }
    }

    /// The SQL a trace event reports for `sql` (`sqlite3_sql`, or
    /// `sqlite3_expanded_sql` under `--expanded`), trailing `;`s removed.
    fn trace_text(&self, conn: &Connection, sql: &str) -> String {
        let text = if self.trace_expanded {
            let params = self.bind_params(sql);
            let (_, spans) = scan_param_spans(sql);
            let mut out = String::with_capacity(sql.len());
            let mut last = 0;
            for (start, end, slot) in spans {
                out.push_str(&sql[last..start]);
                let v = params
                    .positional
                    .get(slot - 1)
                    .cloned()
                    .unwrap_or(Value::Null);
                out.push_str(&match &v {
                    Value::Blob(b) => {
                        let mut h = String::from("x'");
                        for c in b.iter() {
                            h.push_str(&format!("{c:02x}"));
                        }
                        h.push('\'');
                        h
                    }
                    Value::Text(t) => q(Some(t.as_str().split('\0').next().unwrap_or(""))),
                    other => ext::quote_value(conn, other),
                });
                last = end;
            }
            out.push_str(&sql[last..]);
            out
        } else {
            sql.to_string()
        };
        text.trim_end_matches(';').to_string()
    }

    /// Before a statement runs: the `SELECT value FROM temp.sqlite_parameters`
    /// lookups `bind_prepared_stmt` makes (traced like any statement), then
    /// remember the statement's own trace line.
    pub(crate) fn trace_begin(&mut self, conn: &Connection, sql: &str) {
        self.trace_pending = None;
        if self.trace_out.is_none() || self.trace_mask & (TRACE_STMT | TRACE_PROFILE) == 0 {
            return;
        }
        if self.trace_mask & TRACE_STMT != 0 && self.params_table {
            for (i, slot) in ext::scan_params(sql).into_iter().enumerate() {
                let var = slot.unwrap_or_else(|| format!("?{}", i + 1));
                let line = if self.trace_expanded {
                    format!(
                        "SELECT value FROM temp.sqlite_parameters WHERE key={};\n",
                        q(Some(&var))
                    )
                } else {
                    String::from("SELECT value FROM temp.sqlite_parameters WHERE key=?1;\n")
                };
                if let Some(o) = self.trace_out.as_mut() {
                    o.put(line.as_bytes());
                }
            }
        }
        self.trace_pending = Some(self.trace_text(conn, sql));
        self.trace_started = Some(now_ms());
    }

    /// The statement started stepping: copy authorizer lines and write its
    /// `SQLITE_TRACE_STMT` line.
    pub(crate) fn trace_step(&mut self) {
        self.drain_auth();
        if self.trace_mask & TRACE_STMT != 0
            && let Some(t) = self.trace_pending.as_ref()
            && !self.trace_stmt_done
        {
            let line = format!("{t};\n");
            if let Some(o) = self.trace_out.as_mut() {
                o.put(line.as_bytes());
            }
            self.trace_stmt_done = true;
        }
    }

    /// `SQLITE_TRACE_ROW` lines for a result of `n` rows.
    pub(crate) fn trace_rows(&mut self, n: usize) {
        if self.trace_mask & TRACE_ROW == 0 {
            return;
        }
        if let (Some(t), Some(o)) = (self.trace_pending.as_ref(), self.trace_out.as_mut()) {
            let line = format!("{t};\n");
            for _ in 0..n {
                o.put(line.as_bytes());
            }
        }
    }

    /// The statement finished (`ran` = it got past prepare): the `STMT` line if
    /// not written yet, then the `PROFILE` line.
    pub(crate) fn trace_end(&mut self, ran: bool) {
        if ran {
            self.trace_step();
            if self.trace_mask & TRACE_PROFILE != 0
                && let (Some(t), Some(o)) = (self.trace_pending.as_ref(), self.trace_out.as_mut())
            {
                // SQLite times statements with its millisecond clock.
                let ns = (now_ms() - self.trace_started.unwrap_or(0)) * 1_000_000;
                o.put(format!("{t}; -- {ns} ns\n").as_bytes());
            }
        } else {
            self.drain_auth();
        }
        self.trace_pending = None;
        self.trace_stmt_done = false;
    }

    /// `SQLITE_TRACE_CLOSE` for the active connection (`.open`, exit).
    pub(crate) fn trace_close(&mut self, mask: u32) {
        if mask & TRACE_CLOSE != 0
            && let Some(o) = self.trace_out.as_mut()
        {
            o.put(b"-- closing database connection\n");
        }
    }

    /// `shellLog` for a failed statement: `rest` is the SQL from the statement
    /// to the end of the input (`zTail`), `stmt` the statement itself.
    pub(crate) fn log_error(
        &mut self,
        e: &graphitesql::Error,
        prepare: bool,
        rest: &str,
        stmt: &str,
    ) {
        let Some(o) = self.log_out.as_mut() else {
            return;
        };
        let msg = raw_error_message(e);
        let line = if prepare {
            let code = if msg.starts_with("not authorized") {
                23
            } else {
                e.code()
            };
            format!("({code}) {msg} in \"{rest}\"\n")
        } else {
            let end = stmt.len().min(rest.len());
            let mut z = &rest[..end];
            if rest[end..].starts_with(';') {
                z = &rest[..end + 1];
            }
            format!("({}) statement aborts: {msg}; [{z}]\n", log_code(e))
        };
        o.put(line.as_bytes());
    }

    /// `.trace ?OPTIONS? ?FILE?`.
    pub(crate) fn dot_cmd_trace(&mut self, args: &[String]) -> i32 {
        let mut mask = 0;
        for z in &args[1..] {
            if z.starts_with('-') {
                if option_match(z, "expanded") {
                    self.trace_expanded = true;
                } else if option_match(z, "plain") {
                    self.trace_expanded = false;
                } else if option_match(z, "profile") {
                    mask |= TRACE_PROFILE;
                } else if option_match(z, "row") {
                    mask |= TRACE_ROW;
                } else if option_match(z, "stmt") {
                    mask |= TRACE_STMT;
                } else if option_match(z, "close") {
                    mask |= TRACE_CLOSE;
                } else {
                    eprintln!("Unknown option \"{z}\" on \".trace\"");
                    return 1;
                }
            } else {
                self.trace_out = HookOut::open(z, self.safe_mode);
            }
        }
        self.trace_mask = if self.trace_out.is_none() {
            0
        } else if mask == 0 {
            TRACE_STMT
        } else {
            mask
        };
        0
    }

    /// `.log FILE|on|off`.
    pub(crate) fn dot_cmd_log(&mut self, args: &[String]) -> i32 {
        if args.len() != 2 {
            eprintln!("Usage: .log FILENAME");
            return 1;
        }
        let mut z = args[1].as_str();
        if self.safe_mode && z != "on" && z != "off" {
            println!("cannot set .log to anything other than \"on\" or \"off\"");
            z = "off";
        }
        if z == "on" {
            z = "stdout";
        }
        self.log_out = HookOut::open(z, self.safe_mode);
        0
    }

    /// `.auth ON|OFF ?--deny GLOB? ?--ignore GLOB?`.
    pub(crate) fn dot_cmd_auth(&mut self, conn: &Connection, args: &[String]) -> i32 {
        let mut on: Option<bool> = None;
        let mut ii = 1;
        while ii < args.len() {
            let z = args[ii].as_str();
            let z = if z.starts_with("--") { &z[1..] } else { z };
            if z == "-deny" || z == "-ignore" {
                ii += 1;
                let Some(g) = args.get(ii) else {
                    self.dot_cmd_error(Some(ii - 1), Some("missing argument"), None);
                    return 1;
                };
                let g = (!g.is_empty()).then(|| g.clone());
                AUTH_GLOBS.with(|a| {
                    let mut a = a.borrow_mut();
                    if z == "-deny" { a.0 = g } else { a.1 = g }
                });
            } else if on.is_none() {
                on = Some(boolean_value(z));
            } else {
                self.dot_cmd_error(Some(ii), Some("unknown argument"), None);
                return 1;
            }
            ii += 1;
        }
        let Some(on) = on else {
            eprintln!("Usage: .auth ON|OFF [--deny GLOB] [--ignore]");
            return 1;
        };
        self.auth_on = on;
        if on {
            install_shell_auth(conn);
        } else if self.safe_mode_persist {
            ext::install_safe_auth(conn);
        } else {
            conn.clear_authorizer();
        }
        0
    }

    /// The shell state of the active connection, parked in a slot.
    fn park(&mut self, conn: &mut Connection) -> AuxSlot {
        AuxSlot {
            conn: Some(std::mem::replace(
                conn,
                Connection::open_memory().expect("in-memory database"),
            )),
            filename: std::mem::take(&mut self.filename),
            db_open: self.db_open,
            trace_mask: self.trace_mask,
            auth_on: self.auth_on,
            params: std::mem::take(&mut self.params),
            params_table: self.params_table,
        }
    }

    /// `.connection ?close? ?N?`.
    pub(crate) fn dot_cmd_connection(&mut self, conn: &mut Connection, args: &[String]) -> i32 {
        let digit = |z: &str| {
            (z.len() == 1 && z.as_bytes()[0].is_ascii_digit())
                .then(|| (z.as_bytes()[0] - b'0') as usize)
        };
        if self.aux.len() < N_AUX {
            self.aux.resize_with(N_AUX, AuxSlot::default);
        }
        if args.len() == 1 {
            for i in 0..N_AUX {
                let active = i == self.aux_active;
                let (file, open) = if active {
                    (self.filename.as_str(), true)
                } else {
                    (self.aux[i].filename.as_str(), self.aux[i].db_open)
                };
                let file = if file.is_empty() { "(memory)" } else { file };
                if active {
                    println!("ACTIVE {i}: {file}");
                } else if open {
                    println!("       {i}: {file}");
                }
            }
        } else if let (2, Some(i)) = (args.len(), digit(&args[1])) {
            if i != self.aux_active && i < N_AUX {
                let parked = self.park(conn);
                let slot = std::mem::take(&mut self.aux[i]);
                self.aux[self.aux_active] = parked;
                self.aux_active = i;
                *conn = slot
                    .conn
                    .unwrap_or_else(|| Connection::open_memory().expect("in-memory database"));
                self.filename = slot.filename;
                self.db_open = slot.db_open;
                self.trace_mask = slot.trace_mask;
                self.auth_on = slot.auth_on;
                self.params = slot.params;
                self.params_table = slot.params_table;
            }
        } else if let (3, true, Some(i)) = (
            args.len(),
            args.get(1).is_some_and(|a| a == "close"),
            args.get(2).and_then(|a| digit(a)),
        ) {
            if i >= N_AUX {
            } else if i == self.aux_active {
                eprintln!("cannot close the active database connection");
                return 1;
            } else if self.aux[i].db_open {
                let mask = self.aux[i].trace_mask;
                self.trace_close(mask);
                let slot = &mut self.aux[i];
                slot.conn = None;
                slot.db_open = false;
                slot.trace_mask = 0;
                slot.auth_on = false;
                slot.params.clear();
                slot.params_table = false;
            }
        } else {
            eprintln!("Usage: .connection [close] [CONNECTION-NUMBER]");
            return 1;
        }
        0
    }

    /// At exit: close every open connection (`SQLITE_TRACE_CLOSE` lines).
    pub(crate) fn close_all(&mut self) {
        if self.db_open {
            self.trace_close(self.trace_mask);
        }
        for i in 0..self.aux.len() {
            if i != self.aux_active && self.aux[i].db_open {
                let mask = self.aux[i].trace_mask;
                self.trace_close(mask);
            }
        }
    }
}

/// Milliseconds since the epoch.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
