//! The two engines the harness drives with the same statement stream:
//! graphitesql in-process (over an in-memory VFS, so `test.db` survives a
//! close/reopen without touching the disk) and the `sqlite3` CLI oracle as a
//! long-lived child process speaking `.mode quote`.

use super::model::{Action, Bind, Case, Outcome};
use super::tcl;
use graphitesql::vfs::Vfs;
use graphitesql::vfs::memory::MemoryVfs;
use graphitesql::{Connection, Params, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

/// Split SQL into statements the way `sqlite3_prepare`'s tail loop (and the
/// CLI's `sqlite3_complete` line gathering) would. Comment-only pieces are
/// dropped. `Err` when the text ends in an incomplete statement.
pub fn split_statements(sql: &str) -> Result<Vec<String>, String> {
    use graphitesql::util::complete::complete;
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    for i in 0..b.len() {
        if b[i] == b';' && complete(&b[start..=i]) {
            push_stmt(&mut out, &sql[start..=i]);
            start = i + 1;
        }
    }
    let rest = &sql[start..];
    if !is_blank(rest) {
        let mut t = rest.to_string();
        t.push_str("\n;");
        if !complete(t.as_bytes()) {
            return Err(format!("incomplete SQL statement: {rest}"));
        }
        push_stmt(&mut out, rest);
    }
    Ok(out)
}

fn push_stmt(out: &mut Vec<String>, s: &str) {
    if !is_blank(s.trim_end_matches(';')) {
        out.push(s.trim().to_string());
    }
}

/// Whether `s` holds only whitespace, `;`, and comments.
fn is_blank(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() || b[i] == b';' {
            i += 1;
        } else if b[i] == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i += 2;
        } else {
            return false;
        }
    }
    true
}

/// Text bytes as Tcl sees them (`Tcl_NewStringObj`): UTF-8, with any byte of
/// an invalid sequence taken as its Latin-1 character.
pub fn bytes_to_tcl(b: &[u8]) -> String {
    let mut out = String::new();
    let mut rest = b;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                out.push_str(s);
                break;
            }
            Err(e) => {
                let ok = e.valid_up_to();
                out.push_str(std::str::from_utf8(&rest[..ok]).unwrap());
                out.push(rest[ok] as char);
                rest = &rest[ok + 1..];
            }
        }
    }
    out
}

/// A value's Tcl string form, as tclsqlite hands it to the test.
pub fn value_to_tcl(v: &Value, null: &str) -> String {
    match v {
        Value::Null => null.to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => tcl::tcl_double(*r),
        Value::Text(t) => bytes_to_tcl(t.as_bytes()),
        Value::Blob(b) => b.iter().map(|&c| c as char).collect(),
    }
}

/// One statement's result set: column names and rows of Tcl strings.
#[derive(Debug, Default)]
pub struct Rows {
    pub cols: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

/// `execsql`: every value of every row of every statement.
fn flat(r: Vec<Rows>) -> Vec<String> {
    r.into_iter().flat_map(|x| x.rows).flatten().collect()
}

/// The tester's `execsql2`: `db eval $sql data {foreach f $data(*) {lappend
/// result $f $data($f)}}` — name/value pairs, a repeated name taking the
/// value of its last column.
fn pairs(r: Vec<Rows>) -> Vec<String> {
    let mut out = Vec::new();
    for st in r {
        for row in st.rows {
            for c in &st.cols {
                let k = st.cols.iter().rposition(|x| x == c).unwrap();
                out.push(c.clone());
                out.push(row.get(k).cloned().unwrap_or_default());
            }
        }
    }
    out
}

/// What both engines can do.
pub trait Engine {
    /// Run a (possibly multi-statement) SQL text, stopping at the first error,
    /// with `binds` bound to its named parameters.
    fn exec_rows(&mut self, sql: &str, binds: &[(String, Bind)]) -> Result<Vec<Rows>, String>;
    /// Close and reopen `test.db`.
    fn reopen(&mut self);
    /// Close, delete `test.db`, open a fresh one.
    fn reset(&mut self);
    /// Replace the connection with a `:memory:` one.
    fn memory(&mut self);
    /// Delete `test.db` and its journals (the connection stays open).
    fn delete(&mut self);
    /// `db nullvalue TEXT`: how NULL reads from now on.
    fn set_nullvalue(&mut self, null: &str);
}

/// `tester.tcl`'s `query_plan_graph`: the `EXPLAIN QUERY PLAN` rows
/// (`id parent notused detail`) as an indented tree, with the volatile
/// subquery numbers masked.
pub fn query_plan_graph(r: &[Rows]) -> String {
    use std::collections::BTreeMap;
    let mut dx: BTreeMap<String, String> = BTreeMap::new();
    let mut cx: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for st in r {
        for row in &st.rows {
            if row.len() < 4 {
                continue;
            }
            dx.insert(row[0].clone(), row[3].clone());
            cx.entry(row[1].clone()).or_default().push(row[0].clone());
        }
    }
    fn graph(
        prefix: &str,
        dx: &BTreeMap<String, String>,
        cx: &BTreeMap<String, Vec<String>>,
        level: &str,
        depth: usize,
        out: &mut String,
    ) {
        let Some(x) = cx.get(level) else { return };
        if depth > 64 {
            return;
        }
        for (i, id) in x.iter().enumerate() {
            let (p1, p2) = if i + 1 == x.len() {
                ("`--", "   ")
            } else {
                ("|--", "|  ")
            };
            out.push_str(prefix);
            out.push_str(p1);
            out.push_str(dx.get(id).map_or("", String::as_str));
            out.push('\n');
            graph(&format!("{prefix}{p2}"), dx, cx, id, depth + 1, out);
        }
    }
    let mut a = String::from("\n  QUERY PLAN\n");
    graph("  ", &dx, &cx, "0", 0, &mut a);
    mask_plan(&a)
}

/// The `regsub`s of `query_plan_graph`.
fn mask_plan(a: &str) -> String {
    let mut out = String::new();
    let b = a.as_bytes();
    let mut i = 0;
    let is_word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    while i < b.len() {
        let rest = &a[i..];
        let prev_ok = i == 0 || !is_word(b[i - 1]);
        // SUBQUERY 0x<HEX> -> SUBQUERY xxxxxx
        if prev_ok && rest.starts_with("SUBQUERY 0x") {
            let s = i + "SUBQUERY 0x".len();
            let mut j = s;
            while j < b.len() && matches!(b[j], b'A'..=b'F' | b'0'..=b'9') {
                j += 1;
            }
            if j > s && (j == b.len() || !is_word(b[j])) {
                out.push_str("SUBQUERY xxxxxx");
                i = j;
                continue;
            }
        }
        let mut done = false;
        for kw in ["MATERIALIZE ", "CO-ROUTINE ", "SUBQUERY "] {
            if rest.starts_with(kw) {
                let s = i + kw.len();
                let mut j = s;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                if j > s && (j == b.len() || !is_word(b[j])) {
                    out.push_str(kw);
                    out.push_str("xxxxxx");
                    i = j;
                    done = true;
                    break;
                }
            }
        }
        if done {
            continue;
        }
        for kw in ["(join-", "(subquery-"] {
            if rest.starts_with(kw) {
                let s = i + kw.len();
                let mut j = s;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                if j > s && b.get(j) == Some(&b')') {
                    out.push_str(kw);
                    out.push_str("xxxxxx)");
                    i = j + 1;
                    done = true;
                    break;
                }
            }
        }
        if done {
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Run one case, shaping its result like the Tcl value `do_test` sees.
pub fn run_case(e: &mut dyn Engine, case: &Case) -> Outcome {
    let mut result = Outcome::Values(Vec::new());
    let mut binds: Vec<(String, Bind)> = Vec::new();
    for a in &case.actions {
        if let Action::Bind(b) = a {
            binds = b.clone();
            continue;
        }
        let bound = std::mem::take(&mut binds);
        match a {
            Action::Bind(_) => {}
            Action::Exec(sql) => match e.exec_rows(sql, &bound) {
                Ok(v) => result = Outcome::Values(flat(v)),
                Err(m) => return Outcome::Error(m),
            },
            Action::One(sql) => match e.exec_rows(sql, &bound) {
                Ok(v) => {
                    let first = v
                        .into_iter()
                        .flat_map(|x| x.rows)
                        .next()
                        .and_then(|r| r.into_iter().next())
                        .unwrap_or_default();
                    // The Tcl result is that one string; `do_test`'s
                    // comparison reads it as a list.
                    result = Outcome::Values(tcl::parse_list(&first).unwrap_or(vec![first]));
                }
                Err(m) => return Outcome::Error(m),
            },
            Action::Eqp(sql) => match e.exec_rows(&format!("EXPLAIN QUERY PLAN {sql}"), &bound) {
                Ok(v) => {
                    let g = query_plan_graph(&v);
                    let words = tcl::parse_list(&g)
                        .unwrap_or_else(|_| g.split_whitespace().map(String::from).collect());
                    result = Outcome::Values(words);
                }
                Err(m) => return Outcome::Error(m),
            },
            Action::Exec2(sql) => match e.exec_rows(sql, &bound) {
                Ok(v) => result = Outcome::Values(pairs(v)),
                Err(m) => return Outcome::Error(m),
            },
            Action::Catch(sql) => {
                result = match e.exec_rows(sql, &bound) {
                    Ok(v) => Outcome::Caught0(flat(v)),
                    Err(m) => Outcome::Caught1(m),
                }
            }
            Action::Catch2(sql) => {
                result = match e.exec_rows(sql, &bound) {
                    Ok(v) => Outcome::Caught0(pairs(v)),
                    Err(m) => Outcome::Caught1(m),
                }
            }
            Action::Sort => {
                result = match result {
                    Outcome::Values(mut v) => {
                        v.sort();
                        Outcome::Values(v)
                    }
                    Outcome::Caught0(mut v) => {
                        v.sort();
                        Outcome::Caught0(v)
                    }
                    Outcome::Caught1(m) => {
                        let mut w = tcl::parse_list(&m).unwrap_or_default();
                        w.sort();
                        Outcome::Caught1(tcl::format_list(&w))
                    }
                    other => other,
                }
            }
            Action::NullValue(n) => {
                e.set_nullvalue(n);
                result = Outcome::Values(Vec::new());
            }
            Action::Reopen => {
                e.reopen();
                result = Outcome::Values(Vec::new());
            }
            Action::Reset => {
                e.reset();
                result = Outcome::Values(Vec::new());
            }
            Action::Memory => {
                e.memory();
                result = Outcome::Values(Vec::new());
            }
            Action::Delete => {
                e.delete();
                result = Outcome::Values(Vec::new());
            }
        }
    }
    result
}

// --- graphitesql --------------------------------------------------------------

/// graphitesql over a private in-memory VFS.
pub struct Gsql {
    vfs: MemoryVfs,
    conn: Option<Connection>,
    null: String,
}

const DB: &str = "test.db";

/// The connection configuration the `sqlite3` shell applies.
fn shell_config(c: &mut Connection) {
    c.set_defensive(true);
    c.set_dqs_dml(false);
    c.set_dqs_ddl(false);
    // SQLite's tester (`load_static_extension db strdup`, and the 3.55 shell
    // built in) registers `ext/misc/strdup.c`'s `strdup(X)`: NULL and BLOB
    // values come back unchanged; anything else as its text up to the first
    // NUL (`sqlite3_value_text` + `strlen`), so numbers come back as text.
    c.register_function("strdup", |args| {
        use graphitesql::exec::eval::to_text;
        if args.len() != 1 {
            return Err(graphitesql::Error::Error(
                "wrong number of arguments to function strdup()".into(),
            ));
        }
        Ok(match &args[0] {
            Value::Null => Value::Null,
            Value::Blob(b) => Value::Blob(b.clone()),
            v => {
                let t = match v {
                    Value::Text(t) => t.as_bytes().to_vec(),
                    v => to_text(v).into_bytes(),
                };
                let n = t.iter().position(|&b| b == 0).unwrap_or(t.len());
                Value::Text(graphitesql::Text::from_bytes(t[..n].to_vec()))
            }
        })
    });
}

fn errmsg(e: &graphitesql::Error) -> String {
    use graphitesql::Error as E;
    match e {
        E::Error(m)
        | E::ErrorAt(m, _)
        | E::Parse(m)
        | E::ParseAt(m, _)
        | E::Abort(m)
        | E::Locked(m)
        | E::Constraint(m)
        | E::ConstraintCode(m, _) => m.clone(),
        // A corruption error reports SQLite's own message (`database disk
        // image is malformed`, `malformed database schema (…)`, an FTS5
        // `missing row …`), as the shell does: not the internal diagnostic.
        E::Corrupt(_) | E::CorruptCode(..) => e.message().to_string(),
        E::Busy => "database is locked".into(),
        E::Unsupported(m) => (*m).to_string(),
        other => other.to_string(),
    }
}

fn first_keyword(sql: &str) -> String {
    let s = sql.trim_start();
    // Skip leading comments.
    let mut s = s;
    loop {
        if let Some(r) = s.strip_prefix("--") {
            s = r.split_once('\n').map_or("", |x| x.1).trim_start();
        } else if let Some(r) = s.strip_prefix("/*") {
            s = r.split_once("*/").map_or("", |x| x.1).trim_start();
        } else {
            break;
        }
    }
    s.chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_ascii_uppercase()
}

fn rows(r: graphitesql::QueryResult, null: &str) -> Rows {
    Rows {
        cols: r.columns.clone(),
        rows: r
            .rows
            .iter()
            .map(|row| row.iter().map(|v| value_to_tcl(v, null)).collect())
            .collect(),
    }
}

impl Gsql {
    pub fn new() -> Gsql {
        let mut g = Gsql {
            vfs: MemoryVfs::new(),
            conn: None,
            null: String::new(),
        };
        g.reset();
        g
    }

    fn open(&mut self) {
        self.conn = None;
        let exists = self.vfs.exists(DB).unwrap_or(false)
            && self
                .vfs
                .open(DB, graphitesql::vfs::OpenFlags::READ_ONLY)
                .and_then(|f| f.size())
                .unwrap_or(0)
                > 0;
        let c = if exists {
            Connection::open_vfs(&self.vfs, DB)
        } else {
            Connection::create_vfs(&self.vfs, DB, 4096)
        };
        self.conn = c.ok();
        // The oracle is the sqlite3 shell, which runs in defensive mode
        // with no double-quoted string literals.
        if let Some(c) = &mut self.conn {
            shell_config(c);
        }
    }

    fn stmt(
        conn: &mut Connection,
        sql: &str,
        null: &str,
        binds: &[(String, Bind)],
    ) -> Result<Rows, graphitesql::Error> {
        let rows = |r: graphitesql::QueryResult| rows(r, null);
        use graphitesql::Error as E;
        use graphitesql::sql::ast::Statement;
        let p = Params {
            positional: Vec::new(),
            named: binds
                .iter()
                .map(|(n, b)| {
                    let v = match b {
                        Bind::Null => Value::Null,
                        Bind::Int(i) => Value::Integer(*i),
                        Bind::Real(r) => Value::Real(*r),
                        Bind::Text(t) => Value::Text(t.as_str().into()),
                        Bind::Blob(b) => Value::Blob(b.clone()),
                    };
                    (n.clone(), v)
                })
                .collect(),
        };
        let bound = !binds.is_empty();
        let query = |conn: &mut Connection| {
            if bound {
                conn.query_params(sql, &p)
            } else {
                conn.query(sql)
            }
        };
        let execute = |conn: &mut Connection| {
            if bound {
                conn.execute_params(sql, &p)
            } else {
                conn.execute(sql)
            }
        };
        let kw = first_keyword(sql);
        if kw == "PRAGMA" {
            return match conn.execute_pragma(sql, &p) {
                Ok(r) => Ok(rows(r)),
                Err(E::Unsupported(m)) if m.contains("use query()") => query(conn).map(rows),
                Err(e) => Err(e),
            };
        }
        let parsed = graphitesql::sql::parser::parse_one(sql);
        // DML runs through `execute_returning`: its RETURNING rows, or the
        // change-count row of `PRAGMA count_changes`.
        let returning = matches!(
            &parsed,
            Ok(Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_))
        );
        let producer = match kw.as_str() {
            "SELECT" | "VALUES" | "EXPLAIN" => true,
            "WITH" => !matches!(
                parsed,
                Ok(Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_))
            ),
            _ => false,
        };
        if returning {
            return conn.execute_returning(sql, &p).map(rows);
        }
        if producer {
            return match query(conn) {
                Ok(r) => Ok(rows(r)),
                // A SELECT whose virtual table writes: on the write path.
                Err(E::Unsupported(m)) if m.contains("SELECT whose virtual table writes") => {
                    conn.execute_returning(sql, &p).map(rows)
                }
                Err(E::Unsupported(m)) if m.contains("use execute()") => {
                    execute(conn).map(|_| Rows::default())
                }
                Err(e) => Err(e),
            };
        }
        match execute(conn) {
            Ok(_) => Ok(Rows::default()),
            Err(E::Unsupported(m)) if m.contains("use query()") => query(conn).map(rows),
            Err(e) => Err(e),
        }
    }
}

impl Default for Gsql {
    fn default() -> Self {
        Gsql::new()
    }
}

impl Engine for Gsql {
    fn exec_rows(&mut self, sql: &str, binds: &[(String, Bind)]) -> Result<Vec<Rows>, String> {
        let stmts = split_statements(sql)?;
        let mut out = Vec::new();
        for s in stmts {
            if self.conn.is_none() {
                self.open();
            }
            let Some(conn) = self.conn.as_mut() else {
                return Err("unable to open database file".into());
            };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Gsql::stmt(conn, &s, &self.null, binds)
            }));
            match r {
                Ok(Ok(v)) => out.push(v),
                Ok(Err(e)) => return Err(errmsg(&e)),
                Err(_) => {
                    // A panic leaves the connection in an unknown state:
                    // reopen from what was committed.
                    self.conn = None;
                    return Err("<graphitesql panicked>".into());
                }
            }
        }
        Ok(out)
    }

    fn reopen(&mut self) {
        self.conn = None;
        self.open();
    }

    fn reset(&mut self) {
        self.conn = None;
        self.vfs = MemoryVfs::new();
        self.open();
    }

    fn memory(&mut self) {
        self.conn = Connection::open_memory().ok();
        if let Some(c) = &mut self.conn {
            shell_config(c);
        }
    }

    fn delete(&mut self) {
        for suffix in ["", "-journal", "-wal"] {
            let _ = self.vfs.delete(&format!("{DB}{suffix}"));
        }
    }

    fn set_nullvalue(&mut self, null: &str) {
        self.null = null.to_string();
    }
}

// --- the sqlite3 oracle -------------------------------------------------------

/// The `sqlite3` CLI as a child process, one statement at a time, each
/// followed by a `.print` marker so its output (stdout and stderr share one
/// pipe) is delimited.
pub struct Oracle {
    bin: PathBuf,
    dir: PathBuf,
    child: Option<(Child, ChildStdin, Receiver<Vec<u8>>)>,
    marker: u64,
    null: String,
    /// Set when a statement timed out (the child was killed).
    pub timed_out: bool,
    timeout: Duration,
}

const MARK: &str = "@@tcl-slice-mark@@";

impl Oracle {
    pub fn new(bin: &Path, dir: &Path) -> Oracle {
        let mut o = Oracle {
            bin: bin.to_path_buf(),
            dir: dir.to_path_buf(),
            child: None,
            marker: 0,
            null: String::new(),
            timed_out: false,
            timeout: Duration::from_secs(20),
        };
        o.reset();
        o
    }

    fn spawn(&mut self, file: &str) {
        self.kill();
        let (reader, writer) = std::io::pipe().expect("pipe");
        let w2 = writer.try_clone().expect("pipe clone");
        let mut cmd = Command::new(&self.bin);
        cmd.arg("-batch")
            .arg(file)
            .env("TZ", crate::TCL_SLICE_TZ)
            .current_dir(&self.dir)
            .stdin(Stdio::piped())
            .stdout(writer)
            .stderr(w2);
        let spawned = cmd.spawn();
        // Drop our copies of the pipe's write end so EOF is observable.
        drop(cmd);
        let mut child = match spawned {
            Ok(c) => c,
            Err(_) => return,
        };
        let mut stdin = child.stdin.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut r = BufReader::new(reader);
            loop {
                let mut line = Vec::new();
                match r.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if line.ends_with(b"\n") {
                            line.pop();
                        }
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let _ = stdin.write_all(b".mode quote\n.headers on\n.explain off\n");
        self.child = Some((child, stdin, rx));
    }

    fn kill(&mut self) {
        if let Some((mut c, stdin, _)) = self.child.take() {
            drop(stdin);
            // Give it a moment to exit on EOF, then kill the PID we started.
            for _ in 0..50 {
                if let Ok(Some(_)) = c.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn remove_files(&self) {
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let _ = std::fs::remove_file(self.dir.join(format!("{DB}{suffix}")));
        }
    }

    /// Run a dot-command (no output expected).
    fn dot(&mut self, cmd: &str) -> Result<(), String> {
        self.raw(&format!("{cmd}\n")).map(|_| ())
    }

    /// Run one statement; `Ok(lines)` of quote-mode output or `Err(msg)`.
    fn one(&mut self, stmt: &str) -> Result<Rows, String> {
        let mut text = stmt.to_string();
        if !text.ends_with(';') {
            text.push_str("\n;");
        }
        text.push('\n');
        self.raw(&text)
    }

    fn raw(&mut self, text: &str) -> Result<Rows, String> {
        if self.timed_out {
            return Err("<oracle timed out>".into());
        }
        let Some((_, stdin, rx)) = self.child.as_mut() else {
            return Err("<oracle not running>".into());
        };
        self.marker += 1;
        let mark = format!("{MARK}{}", self.marker);
        let payload = format!("{text}.print {mark}\n");
        if stdin
            .write_all(payload.as_bytes())
            .and_then(|_| stdin.flush())
            .is_err()
        {
            return Err("<oracle pipe closed>".into());
        }
        let mut lines = Vec::new();
        loop {
            match rx.recv_timeout(self.timeout) {
                Ok(l) => {
                    if l == mark.as_bytes() {
                        break;
                    }
                    lines.push(l);
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.timed_out = true;
                    self.kill();
                    return Err("<oracle timed out>".into());
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("<oracle exited>".into());
                }
            }
        }
        let mut out = Rows::default();
        for (n, l) in lines.iter().enumerate() {
            let s = String::from_utf8_lossy(l);
            for pre in [
                "Parse error near line ",
                "Runtime error near line ",
                "Error near line ",
            ] {
                if let Some(rest) = s.strip_prefix(pre) {
                    let msg = rest.split_once(": ").map_or(rest, |x| x.1);
                    return Err(msg.to_string());
                }
            }
            if let Some(rest) = s.strip_prefix("Error: ") {
                return Err(rest.to_string());
            }
            match parse_quote_line(l) {
                Some(v) => {
                    let v: Vec<String> = v.iter().map(|x| x.to_tcl(&self.null)).collect();
                    if n == 0 {
                        out.cols = v;
                    } else {
                        out.rows.push(v);
                    }
                }
                None => return Err(format!("<unparsed oracle output: {s}>")),
            }
        }
        Ok(out)
    }
}

impl Drop for Oracle {
    fn drop(&mut self) {
        self.kill();
    }
}

impl Engine for Oracle {
    fn exec_rows(&mut self, sql: &str, binds: &[(String, Bind)]) -> Result<Vec<Rows>, String> {
        let stmts = split_statements(sql)?;
        if !binds.is_empty() {
            // The CLI binds every statement's parameters from
            // `temp.sqlite_parameters` (`.parameter set`).
            self.dot(".parameter init")?;
            for (name, b) in binds {
                self.one(&format!(
                    "REPLACE INTO temp.sqlite_parameters(key,value) VALUES('{}',{})",
                    name.replace('\'', "''"),
                    b.sql_literal()
                ))?;
            }
        }
        let mut out = Vec::new();
        let mut err = None;
        for s in stmts {
            match self.one(&s) {
                Ok(r) => out.push(r),
                Err(e) => {
                    err = Some(e);
                    break;
                }
            }
        }
        if !binds.is_empty() {
            self.dot(".parameter clear")?;
        }
        match err {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }

    fn reopen(&mut self) {
        if !self.timed_out {
            self.spawn(DB);
        }
    }

    fn reset(&mut self) {
        if !self.timed_out {
            self.kill();
            self.remove_files();
            self.spawn(DB);
        }
    }

    fn memory(&mut self) {
        if !self.timed_out {
            self.spawn(":memory:");
        }
    }

    fn delete(&mut self) {
        self.remove_files();
    }

    fn set_nullvalue(&mut self, null: &str) {
        self.null = null.to_string();
    }
}

/// A typed value parsed from `.mode quote` output.
#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Int(i64),
    Real(f64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}

impl Val {
    fn to_tcl(&self, null: &str) -> String {
        match self {
            Val::Null => null.to_string(),
            Val::Int(i) => i.to_string(),
            Val::Real(r) => tcl::tcl_double(*r),
            Val::Text(t) => bytes_to_tcl(t),
            Val::Blob(b) => b.iter().map(|&c| c as char).collect(),
        }
    }
}

/// Parse one row of `.mode quote` output.
pub fn parse_quote_line(l: &[u8]) -> Option<Vec<Val>> {
    let mut i = 0;
    let mut out = Vec::new();
    if l.is_empty() {
        return Some(out);
    }
    loop {
        let rest = &l[i..];
        if rest.starts_with(b"'") {
            let mut t = Vec::new();
            i += 1;
            loop {
                if i >= l.len() {
                    return None;
                }
                if l[i] == b'\'' {
                    if l.get(i + 1) == Some(&b'\'') {
                        t.push(b'\'');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                t.push(l[i]);
                i += 1;
            }
            out.push(Val::Text(t));
        } else if rest.starts_with(b"unistr('") {
            i += 8;
            let mut t = Vec::new();
            loop {
                if i >= l.len() {
                    return None;
                }
                match l[i] {
                    b'\'' if l.get(i + 1) == Some(&b'\'') => {
                        t.push(b'\'');
                        i += 2;
                    }
                    b'\'' => {
                        if l.get(i + 1) != Some(&b')') {
                            return None;
                        }
                        i += 2;
                        break;
                    }
                    b'\\' => {
                        let (n, len) = match l.get(i + 1) {
                            Some(b'\\') => {
                                t.push(b'\\');
                                i += 2;
                                continue;
                            }
                            Some(b'u') => (4, 2),
                            Some(b'U') => (8, 2),
                            Some(b'+') => (6, 2),
                            _ => (4, 1),
                        };
                        let hex = std::str::from_utf8(l.get(i + len..i + len + n)?).ok()?;
                        let cp = u32::from_str_radix(hex, 16).ok()?;
                        let ch = char::from_u32(cp)?;
                        let mut buf = [0u8; 4];
                        t.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        i += len + n;
                    }
                    c => {
                        t.push(c);
                        i += 1;
                    }
                }
            }
            out.push(Val::Text(t));
        } else if rest.starts_with(b"x'") || rest.starts_with(b"X'") {
            i += 2;
            let s = i;
            while i < l.len() && l[i] != b'\'' {
                i += 1;
            }
            let hex = std::str::from_utf8(&l[s..i]).ok()?;
            i += 1;
            let mut b = Vec::new();
            for k in (0..hex.len()).step_by(2) {
                b.push(u8::from_str_radix(hex.get(k..k + 2)?, 16).ok()?);
            }
            out.push(Val::Blob(b));
        } else if rest.starts_with(b"NULL") {
            i += 4;
            out.push(Val::Null);
        } else {
            let s = i;
            while i < l.len() && l[i] != b',' {
                i += 1;
            }
            let tok = std::str::from_utf8(&l[s..i]).ok()?;
            if tok.contains(['.', 'e', 'E']) {
                out.push(Val::Real(tok.parse().ok()?));
            } else {
                out.push(Val::Int(tok.parse().ok()?));
            }
        }
        if i >= l.len() {
            break;
        }
        if l[i] != b',' {
            return None;
        }
        i += 1;
    }
    Some(out)
}
