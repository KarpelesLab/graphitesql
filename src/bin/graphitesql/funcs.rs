//! SQL functions the C shell registers on every connection from its bundled
//! extensions: `tryeval()`/`expire()` (ext/misc/tryeval.c), `diskused()`
//! (ext/misc/diskused.c), `sha3_query()`/`sha3_agg()` (ext/misc/shathree.c),
//! `readfile()`/`writefile()`/`realpath()` (ext/misc/fileio.c) and `usleep()`.

use graphitesql::{Connection, Error, Result, Value};
use std::cell::Cell;

thread_local! {
    /// `tryeval()` nesting depth (the "tryeval-extension-depth" client data).
    static TRYEVAL_DEPTH: Cell<u32> = const { Cell::new(0) };
    /// A `sha3_query()` is running (its recursion guard).
    static SHA3_QUERY_ACTIVE: Cell<bool> = const { Cell::new(false) };
}

fn err(m: impl Into<String>) -> Error {
    Error::Error(m.into())
}

/// The text of a value as `sqlite3_value_text` gives it (`None` for NULL).
fn value_text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::Text(t) => Some(t.as_str().to_string()),
        Value::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
        other => Some(super::qrf_text(other)),
    }
}

fn value_int(v: &Value) -> i64 {
    match v {
        Value::Integer(i) => *i,
        Value::Real(r) => *r as i64,
        Value::Text(t) => super::leading_int(t.as_str().trim()).unwrap_or(0),
        _ => 0,
    }
}

/// Register the extension functions. File-touching ones (and `tryeval()`)
/// are omitted in safe mode, as `open_db` does.
pub fn register(conn: &mut Connection, safe: bool) {
    conn.register_function_with_conn("diskused", |c, args| {
        if args.len() != 1 {
            return Err(err("wrong number of arguments to function diskused()"));
        }
        diskused(c, value_text(&args[0]).as_deref())
    });
    conn.register_function_with_conn("sha3_query", |c, args| {
        if args.is_empty() || args.len() > 2 {
            return Err(err("wrong number of arguments to function sha3_query()"));
        }
        sha3_query(c, args)
    });
    conn.register_function("usleep", |args| {
        if args.len() != 1 {
            return Err(err("wrong number of arguments to function usleep()"));
        }
        let us = value_int(&args[0]);
        if us > 0 {
            std::thread::sleep(std::time::Duration::from_micros(us as u64));
        }
        Ok(args[0].clone())
    });
    if safe {
        return;
    }
    // ext/misc/tryeval.c: tryeval() and expire().
    conn.register_function_with_conn("tryeval", tryeval);
    conn.register_function("expire", |args| {
        if args.is_empty() || args.len() > 2 {
            return Err(err("wrong number of arguments to function expire()"));
        }
        Ok(args[0].clone())
    });
    conn.register_function("readfile", |args| {
        if args.len() != 1 {
            return Err(err("wrong number of arguments to function readfile()"));
        }
        if super::ext::safe_function_violation("readfile") {
            return Err(err("not authorized"));
        }
        let Some(f) = value_text(&args[0]) else {
            return Ok(Value::Null);
        };
        Ok(match std::fs::read(&f) {
            Ok(b) => Value::Blob(b),
            Err(_) => Value::Null,
        })
    });
    conn.register_function("writefile", |args| {
        if args.len() < 2 || args.len() > 4 {
            return Err(err("wrong number of arguments to function writefile()"));
        }
        let Some(f) = value_text(&args[0]) else {
            return Ok(Value::Null);
        };
        let mode: u32 = match args.get(2) {
            Some(m) => value_i64(m) as i32 as u32,
            None => 0,
        };
        let mtime: i64 = args.get(3).map_or(-1, value_i64);
        let mut res = write_file(&f, &args[1], mode, mtime);
        if let Err((1, Some(std::io::ErrorKind::NotFound))) = res {
            res = if make_directory(&f) {
                write_file(&f, &args[1], mode, mtime)
            } else {
                Err((1, None))
            };
        }
        match res {
            Ok(r) => Ok(r),
            Err(_) if args.len() > 2 => {
                let what = match mode & 0o170000 {
                    0o120000 => "failed to create symlink",
                    0o040000 => "failed to create directory",
                    _ => "failed to write file",
                };
                Err(err(format!("{what}: {f}")))
            }
            Err(_) => Ok(Value::Null),
        }
    });
    conn.register_function("realpath", |args| {
        if args.len() != 1 {
            return Err(err("wrong number of arguments to function realpath()"));
        }
        if super::ext::safe_function_violation("realpath") {
            return Err(err("not authorized"));
        }
        let Some(f) = value_text(&args[0]) else {
            return Ok(Value::Null);
        };
        Ok(match realpath_func(f.as_bytes()) {
            Some(p) => Value::Text(String::from_utf8_lossy(&p).as_ref().into()),
            None => Value::Null,
        })
    });
}

/// `sqlite3_value_int64`.
fn value_i64(v: &Value) -> i64 {
    match v {
        Value::Null => 0,
        Value::Integer(i) => *i,
        Value::Real(r) => *r as i64,
        other => {
            let t = super::qrf_text(other);
            super::leading_int(&t).unwrap_or(0)
        }
    }
}

/// `makeDirectory` (fileio.c): create the missing parent directories of
/// `z` (mode 0777); false when one cannot be made.
fn make_directory(z: &str) -> bool {
    let b = z.as_bytes();
    if b.is_empty() {
        return false;
    }
    let mut i = 1;
    loop {
        while i < b.len() && b[i] != b'/' {
            i += 1;
        }
        if i >= b.len() {
            return true;
        }
        let prefix = String::from_utf8_lossy(&b[..i]).into_owned();
        match std::fs::metadata(&prefix) {
            Err(_) => {
                if std::fs::create_dir(&prefix).is_err() {
                    return false;
                }
            }
            Ok(m) if !m.is_dir() => return false,
            Ok(_) => {}
        }
        i += 1;
    }
}

/// `writeFile` (fileio.c): `Ok(result)` (the byte count of a file, NULL for
/// a directory or link), `Err((1, errno kind))` for a failure the caller may
/// retry after creating the parent directories, `Err((2, _))` otherwise.
fn write_file(
    z: &str,
    data: &Value,
    mode: u32,
    mtime: i64,
) -> std::result::Result<Value, (i32, Option<std::io::ErrorKind>)> {
    let fail = |e: std::io::Error| (1, Some(e.kind()));
    let mut result = Value::Null;
    let s_ifmt = mode & 0o170000;
    if s_ifmt == 0o120000 {
        #[cfg(any(unix, target_os = "fullrust"))]
        {
            let Some(to) = value_text(data) else {
                return Err((1, None));
            };
            let _ = std::fs::remove_file(z);
            std::os::unix::fs::symlink(&to, z).map_err(fail)?;
        }
        #[cfg(not(any(unix, target_os = "fullrust")))]
        return Err((1, None));
    } else if s_ifmt == 0o040000 {
        let mut b = std::fs::DirBuilder::new();
        #[cfg(any(unix, target_os = "fullrust"))]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, mode & 0o7777);
        if let Err(e) = b.create(z) {
            let ok = e.kind() == std::io::ErrorKind::AlreadyExists
                && std::fs::metadata(z).is_ok_and(|m| {
                    if !m.is_dir() {
                        return false;
                    }
                    #[cfg(any(unix, target_os = "fullrust"))]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if m.permissions().mode() & 0o777 != mode & 0o777 {
                            return std::fs::set_permissions(
                                z,
                                std::fs::Permissions::from_mode(mode & 0o777),
                            )
                            .is_ok();
                        }
                    }
                    true
                });
            if !ok {
                return Err(fail(e));
            }
        }
    } else {
        let bytes: Option<Vec<u8>> = match data {
            Value::Null => None,
            Value::Blob(b) => Some(b.to_vec()),
            v => value_text(v).map(String::into_bytes),
        };
        let mut out = std::fs::File::create(z).map_err(fail)?;
        let mut rc = false;
        let n = bytes.as_ref().map_or(0, Vec::len);
        if let Some(b) = &bytes {
            use std::io::Write;
            rc = out.write_all(b).is_err();
        }
        drop(out);
        #[cfg(any(unix, target_os = "fullrust"))]
        if !rc && mode != 0 {
            use std::os::unix::fs::PermissionsExt;
            rc =
                std::fs::set_permissions(z, std::fs::Permissions::from_mode(mode & 0o777)).is_err();
        }
        if rc {
            return Err((2, None));
        }
        result = Value::Integer(n as i64);
    }
    if mtime >= 0 && s_ifmt != 0o120000 {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime as u64);
        let times = std::fs::FileTimes::new()
            .set_accessed(std::time::SystemTime::now())
            .set_modified(t);
        let f = std::fs::File::options()
            .read(true)
            .open(z)
            .or_else(|_| std::fs::File::options().write(true).open(z));
        match f {
            Ok(f) if f.set_times(times).is_ok() => {}
            _ => return Err((1, None)),
        }
    }
    Ok(result)
}

/// `portable_realpath`: the system `realpath()` (the path must exist).
fn portable_realpath(z: &[u8]) -> Option<Vec<u8>> {
    let p = std::fs::canonicalize(String::from_utf8_lossy(z).as_ref()).ok()?;
    Some(p.to_string_lossy().as_bytes().to_vec())
}

/// `realpathFunc` (ext/misc/fileio.c): the absolute path of `z`, which need
/// not exist — `realpath()` of the longest existing prefix with the rest
/// appended, then `/./` and `/../` simplified. `None` when even that fails.
fn realpath_func(z: &[u8]) -> Option<Vec<u8>> {
    let z: &[u8] = if z.is_empty() { b"." } else { z };
    let mut copy = z.to_vec();
    let mut len = copy.len();
    while len > 1 && copy[len - 1] == b'/' {
        len -= 1;
    }
    copy.truncate(len);
    // The text after `len` once the prefix is cut at a separator.
    let mut c_sep = 0u8;
    let mut out: Option<Vec<u8>>;
    loop {
        out = portable_realpath(&copy[..len]);
        if c_sep != 0 {
            copy[len] = c_sep;
        }
        if let Some(o) = out.as_mut() {
            if c_sep != 0 {
                o.extend_from_slice(&copy[len..]);
            }
            break;
        }
        let mut i = len.saturating_sub(1);
        while i > 0 && copy[i] != b'/' {
            i -= 1;
        }
        if i == 0 {
            if copy.first() == Some(&b'/') {
                out = Some(copy.clone());
            } else if let Some(mut cwd) = portable_realpath(b".") {
                cwd.push(b'/');
                cwd.extend_from_slice(&copy);
                out = Some(cwd);
            }
            break;
        }
        c_sep = copy[i];
        copy[i] = 0;
        len = i;
    }
    let o = out?;
    // Simplify "//", "/./" and "/../".
    let n = o.len();
    let mut r: Vec<u8> = Vec::with_capacity(n);
    let mut i = 0;
    while i < n {
        if o[i] == b'/' {
            if o.get(i + 1) == Some(&b'/') {
                i += 1;
                continue;
            }
            if o.get(i + 1) == Some(&b'.') && i + 2 < n && o[i + 2] == b'/' {
                i += 2;
                continue;
            }
            if o.get(i + 1) == Some(&b'.') && i + 3 < n && o[i + 2] == b'.' && o[i + 3] == b'/' {
                while r.last().is_some_and(|&c| c != b'/') {
                    r.pop();
                }
                r.pop();
                i += 3;
                continue;
            }
        }
        r.push(o[i]);
        i += 1;
    }
    Some(r)
}

/// `tryeval(SQL, ...)`: the first non-NULL first column of the first row of
/// the first statement that succeeds; errors are ignored unless the
/// preceding argument was `'FAIL'`.
fn tryeval(conn: &Connection, args: &[Value]) -> Result<Value> {
    let depth = TRYEVAL_DEPTH.with(|d| d.get()) + 1;
    if depth > 10 {
        return Err(err("tryeval() nested too deep"));
    }
    TRYEVAL_DEPTH.with(|d| d.set(depth));
    let mut fail = false;
    let mut result = Ok(Value::Null);
    for a in args {
        let Some(sql) = value_text(a) else {
            continue;
        };
        if sql == "FAIL" {
            fail = true;
            continue;
        }
        match conn.query(&sql) {
            Ok(r) => {
                if let Some(v) = r
                    .rows
                    .iter()
                    .filter_map(|row| row.first())
                    .find(|v| !matches!(v, Value::Null))
                {
                    result = Ok(v.clone());
                    break;
                }
            }
            Err(e) if fail => {
                result = Err(err(super::raw_error_message(&e)));
                break;
            }
            Err(_) => {}
        }
    }
    TRYEVAL_DEPTH.with(|d| d.set(depth - 1));
    result
}

/// Split SQL text into statements, each keeping its trailing `;` (the text
/// `sqlite3_sql()` reports for a prepared statement).
pub fn split_with_semis(sql: &str) -> Vec<&str> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                i += 1;
            }
            b'[' => {
                while i < b.len() && b[i] != b']' {
                    i += 1;
                }
                i += 1;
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
                i += 2;
            }
            b';' => {
                i += 1;
                out.push(&sql[start..i.min(sql.len())]);
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < sql.len() && !sql[start..].trim().is_empty() {
        out.push(&sql[start..]);
    }
    out
}

/// `sha3UpdateFromValue`.
fn sha3_value(buf: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Null => buf.push(b'N'),
        Value::Integer(i) => {
            buf.push(b'I');
            buf.extend_from_slice(&i.to_be_bytes());
        }
        Value::Real(r) => {
            buf.push(b'F');
            buf.extend_from_slice(&r.to_bits().to_be_bytes());
        }
        Value::Text(t) => {
            buf.extend_from_slice(format!("T{}:", t.as_str().len()).as_bytes());
            buf.extend_from_slice(t.as_str().as_bytes());
        }
        Value::Blob(b) => {
            buf.extend_from_slice(format!("B{}:", b.len()).as_bytes());
            buf.extend_from_slice(b);
        }
    }
}

/// `sha3_query(SQL [, SIZE])`.
fn sha3_query(conn: &Connection, args: &[Value]) -> Result<Value> {
    let size = if args.len() == 1 {
        256
    } else {
        let s = value_int(&args[1]);
        if !matches!(s, 224 | 256 | 384 | 512) {
            return Err(err("SHA3 size should be one of: 224 256 384 512"));
        }
        s
    };
    let Some(sql) = value_text(&args[0]) else {
        return Ok(Value::Null);
    };
    if SHA3_QUERY_ACTIVE.with(|a| a.get()) {
        return Err(err("recursive use of sha3_query()"));
    }
    let mut buf = Vec::new();
    for stmt in split_with_semis(&sql) {
        let body = stmt.trim();
        if body.is_empty() || body == ";" {
            continue;
        }
        SHA3_QUERY_ACTIVE.with(|a| a.set(true));
        let r = conn.query(stmt);
        SHA3_QUERY_ACTIVE.with(|a| a.set(false));
        let r = match r {
            Ok(r) => r,
            Err(graphitesql::Error::Unsupported(m)) if m.contains("use execute()") => {
                return Err(err(format!("non-query: [{stmt}]")));
            }
            Err(e) => {
                return Err(err(format!(
                    "error SQL statement [{stmt}]: {}",
                    super::raw_error_message(&e)
                )));
            }
        };
        buf.extend_from_slice(format!("S{}:", stmt.len()).as_bytes());
        buf.extend_from_slice(stmt.as_bytes());
        for row in &r.rows {
            buf.push(b'R');
            for v in row {
                sha3_value(&mut buf, v);
            }
        }
    }
    Ok(Value::Blob(graphitesql::util::sha::sha3(&buf, size as u16)))
}

// --- diskused() -------------------------------------------------------------

/// One row of diskused's `space_used` table.
#[derive(Default, Clone)]
struct SpaceUsed {
    name: String,
    tblname: String,
    is_index: bool,
    is_without_rowid: bool,
    nentry: i64,
    leaf_entries: i64,
    depth: i64,
    payload: i64,
    ovfl_payload: i64,
    ovfl_cnt: i64,
    mx_payload: i64,
    int_pages: i64,
    leaf_pages: i64,
    ovfl_pages: i64,
    int_unused: i64,
    leaf_unused: i64,
    ovfl_unused: i64,
    int_entries: i64,
}

/// SQLite's `%.<prec>g`.
pub fn fmt_g(v: f64, prec: usize) -> String {
    if v == 0.0 {
        return "0".into();
    }
    if !v.is_finite() {
        return if v.is_nan() {
            "NaN".into()
        } else if v > 0.0 {
            "Inf".into()
        } else {
            "-Inf".into()
        };
    }
    let prec = prec.max(1);
    let e = format!("{:.*e}", prec - 1, v);
    let (mant, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if exp < -4 || exp >= prec as i32 {
        let mut m = mant.to_string();
        if m.contains('.') {
            while m.ends_with('0') {
                m.pop();
            }
            if m.ends_with('.') {
                m.pop();
            }
        }
        format!("{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    } else {
        let decimals = (prec as i32 - 1 - exp).max(0) as usize;
        let mut s = format!("{v:.decimals$}");
        if s.contains('.') {
            while s.ends_with('0') {
                s.pop();
            }
            if s.ends_with('.') {
                s.pop();
            }
        }
        s
    }
}

struct Report {
    out: String,
}

impl Report {
    fn title(&mut self, t: &str) {
        self.out.push_str(if self.out.is_empty() {
            "/** "
        } else {
            "\n*** "
        });
        let n = t.len();
        self.out.push_str(t);
        if n >= 75 {
            self.out.push_str("\n\n");
        } else {
            self.out.push(' ');
            self.out.push_str(&"*".repeat(74 - n));
            self.out.push_str("\n\n");
        }
    }
    fn line(&mut self, desc: &str, val: &str) {
        self.out.push_str(desc);
        if desc.len() < 50 {
            self.out.push_str(&".".repeat(50 - desc.len()));
        }
        self.out.push(' ');
        self.out.push_str(val);
    }
    fn line_n(&mut self, desc: &str, n: i64) {
        self.line(desc, &format!("{n}\n"));
    }
    fn line_pct(&mut self, desc: &str, n: i64, num: i64, denom: i64) {
        self.line(desc, &format!("{n:<11} "));
        self.percent(num, denom);
    }
    fn percent(&mut self, num: i64, denom: i64) {
        let r = if num == 0 {
            0.0
        } else if denom == 0 {
            self.out.push('\n');
            return;
        } else {
            num as f64 * 100.0 / denom as f64
        };
        let mut z = if r > 0.0 && r < 0.0001 {
            String::from("<0.0001")
        } else {
            fmt_g(r, if r >= 10.0 { 3 } else { 2 })
        };
        let lead = match z.find('.') {
            Some(p) => p,
            None => {
                let l = z.len();
                z.push_str(".0");
                l
            }
        };
        if lead < 3 {
            self.out.push_str(&" ".repeat(3 - lead));
        }
        self.out.push_str(&z);
        self.out.push_str("%\n");
    }

    fn subreport(&mut self, title: &str, rows: &[&SpaceUsed], pgsz: i64, n_page: i64) {
        self.title(title);
        let sum = |f: fn(&SpaceUsed) -> i64| rows.iter().map(|r| f(r)).sum::<i64>();
        let nentry: i64 = rows
            .iter()
            .map(|r| {
                if r.is_without_rowid || r.is_index {
                    r.nentry
                } else {
                    r.leaf_entries
                }
            })
            .sum();
        let payload = sum(|r| r.payload);
        let ovfl_payload = sum(|r| r.ovfl_payload);
        let mx_payload = rows.iter().map(|r| r.mx_payload).max().unwrap_or(0);
        let ovfl_cnt = sum(|r| r.ovfl_cnt);
        let leaf_pages = sum(|r| r.leaf_pages);
        let int_pages = sum(|r| r.int_pages);
        let ovfl_pages = sum(|r| r.ovfl_pages);
        let leaf_unused = sum(|r| r.leaf_unused);
        let int_unused = sum(|r| r.int_unused);
        let ovfl_unused = sum(|r| r.ovfl_unused);
        let depth = rows.iter().map(|r| r.depth).max().unwrap_or(0);
        let cnt = rows.len() as i64;
        let int_cell = sum(|r| r.int_entries);

        let total_pages = leaf_pages + int_pages + ovfl_pages;
        self.line(
            "Percentage of total database",
            &format!(
                "{}%\n",
                fmt_g((total_pages as f64 * 100.0) / n_page as f64, 3)
            ),
        );
        self.line_n("Number of entries", nentry);
        let storage = total_pages * pgsz;
        self.line_n("Bytes of storage consumed", storage);
        self.line_pct("Bytes of payload", payload, payload, storage);
        if ovfl_cnt > 0 {
            self.line_pct(
                "Bytes of payload in overflow",
                ovfl_payload,
                ovfl_payload,
                payload,
            );
        }
        let total_unused = leaf_unused + int_unused + ovfl_unused;
        let total_meta = storage - payload - total_unused;
        self.line_pct("Bytes of metadata", total_meta, total_meta, storage);
        if cnt == 1 {
            self.line_n("B-tree depth", depth);
            if int_cell > 1 {
                self.line(
                    "Average fanout",
                    &format!("{:.1}\n", (int_cell + int_pages) as f64 / int_pages as f64),
                );
            }
        }
        if nentry > 0 {
            self.line(
                "Average payload per entry",
                &format!("{:.1}\n", payload as f64 / nentry as f64),
            );
            self.line(
                "Average unused bytes per entry",
                &format!("{:.1}\n", total_unused as f64 / nentry as f64),
            );
            self.line(
                "Average metadata per entry",
                &format!("{:.1}\n", total_meta as f64 / nentry as f64),
            );
        }
        self.line_n("Maximum single-entry payload", mx_payload);
        if nentry > 0 {
            self.line_pct("Entries that use overflow", ovfl_cnt, ovfl_cnt, nentry);
        }
        if int_pages > 0 {
            self.line_n("Index pages used", int_pages);
        }
        self.line_n("Primary pages used", leaf_pages);
        if ovfl_cnt != 0 {
            self.line_n("Overflow pages used", ovfl_pages);
        }
        self.line_n("Total pages used", total_pages);
        if int_pages > 0 {
            self.line_n("Unused bytes on index pages", int_unused);
        }
        self.line_n("Unused bytes on primary pages", leaf_unused);
        if ovfl_cnt != 0 {
            self.line_n("Unused bytes on overflow pages", ovfl_unused);
        }
        self.line_pct(
            "Unused bytes on all pages",
            total_unused,
            total_unused,
            storage,
        );
    }
}

fn q_int(conn: &Connection, sql: &str) -> Result<i64> {
    let r = conn.query(sql)?;
    Ok(match r.rows.first().and_then(|row| row.first()) {
        Some(Value::Integer(i)) => *i,
        Some(Value::Real(f)) => *f as i64,
        Some(Value::Text(t)) => super::leading_int(t.as_str()).unwrap_or(0),
        _ => 0,
    })
}

fn quote_lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// `diskused(SCHEMA)`: the space-utilization report.
pub fn diskused(conn: &Connection, schema: Option<&str>) -> Result<Value> {
    let schema = schema.unwrap_or("main");
    if super::ext::str_like("temp", schema) {
        return Ok(Value::Text("cannot analyze \"temp\"".into()));
    }
    let dbl = conn.query("PRAGMA database_list")?;
    let Some(entry) = dbl.rows.iter().find(
        |r| matches!(r.get(1), Some(Value::Text(t)) if t.as_str().eq_ignore_ascii_case(schema)),
    ) else {
        return Ok(Value::Text("no such database".into()));
    };
    // graphite's dbstat reports the main database only; analyze another
    // schema through its own connection to the same file.
    let other;
    let (db, sname): (&Connection, String) = if schema.eq_ignore_ascii_case("main") {
        (conn, String::from("main"))
    } else {
        let file = super::text_of(entry.get(2));
        if file.is_empty() {
            return Err(err(format!(
                "diskused() cannot analyze the in-memory database \"{schema}\""
            )));
        }
        other = Connection::open_readonly(&file).map_err(|e| err(super::raw_error_message(&e)))?;
        (&other, String::from("main"))
    };
    let sw = format!("\"{}\"", sname.replace('"', "\"\""));
    let su = collect_space_used(db, &sw)?;
    let n_page = q_int(db, &format!("PRAGMA {sw}.page_count"))?;
    // SQLite allocates no pages until the first write; graphitesql always
    // materializes page 1, so a pristine one-page database counts as empty.
    let pristine = n_page == 1
        && q_int(db, &format!("SELECT count(*) FROM {sw}.sqlite_schema"))? == 0
        && q_int(db, &format!("PRAGMA {sw}.user_version"))? == 0
        && q_int(db, &format!("PRAGMA {sw}.application_id"))? == 0;
    if n_page <= 0 || pristine {
        return Ok(Value::Text("empty database".into()));
    }
    let mut rp = Report { out: String::new() };
    rp.title("Database storage utilization report");
    let pgsz = q_int(db, &format!("PRAGMA {sw}.page_size"))?;
    rp.line_n("Page size in bytes", pgsz);
    rp.line_n("Pages in the database", n_page);
    let in_use: i64 = su
        .iter()
        .map(|r| r.leaf_pages + r.int_pages + r.ovfl_pages)
        .sum();
    rp.line_pct("Pages that store data", in_use, in_use, n_page);
    let n_free = q_int(db, &format!("PRAGMA {sw}.freelist_count"))?;
    rp.line_pct("Pages on the freelist", n_free, n_free, n_page);
    let av = q_int(db, &format!("PRAGMA {sw}.auto_vacuum"))?;
    let av_pages = if av == 0 || n_page <= 1 {
        0
    } else {
        let ptrs = (pgsz / 5) as f64;
        ((n_page as f64 - 1.0) / (ptrs + 1.0)).ceil() as i64
    };
    rp.line_pct("Pages of auto-vacuum overhead", av_pages, av_pages, n_page);
    let n_tables = q_int(
        db,
        &format!("SELECT count(*)+1 FROM {sw}.sqlite_schema WHERE type='table'"),
    )?;
    rp.line_n("Number of tables", n_tables);
    let n_wo = q_int(
        db,
        &format!("SELECT count(*) FROM {sw}.pragma_table_list WHERE wr"),
    )?;
    if n_wo > 0 {
        rp.line_n("Number of WITHOUT ROWID tables", n_wo);
        rp.line_n("Number of rowid tables", n_tables - n_wo);
    }
    let n_index = q_int(
        db,
        &format!("SELECT count(*) FROM {sw}.sqlite_schema WHERE type='index'"),
    )?;
    rp.line_n("Number of indexes", n_index);
    let n_auto = q_int(
        db,
        &format!(
            "SELECT count(*) FROM {sw}.sqlite_schema WHERE name GLOB 'sqlite_autoindex_*' AND type='index'"
        ),
    )?;
    rp.line_n("Number of defined indexes", n_index - n_auto);
    rp.line_n("Number of implied indexes", n_auto);
    rp.line_n("Size of the database in bytes", pgsz * n_page);
    let tbl_payload: i64 = su
        .iter()
        .filter(|r| !r.is_index && !r.name.eq_ignore_ascii_case("sqlite_schema"))
        .map(|r| r.payload)
        .sum();
    rp.line_pct("Bytes of payload", tbl_payload, tbl_payload, pgsz * n_page);

    // Page counts grouped by upper(KEY), ordered by count desc then name.
    let page_counts = |key: fn(&SpaceUsed) -> &str| -> Vec<(String, i64)> {
        let mut m: Vec<(String, i64)> = Vec::new();
        for r in &su {
            let k = key(r).to_ascii_uppercase();
            let n = r.int_pages + r.leaf_pages + r.ovfl_pages;
            match m.iter_mut().find(|(x, _)| *x == k) {
                Some(e) => e.1 += n,
                None => m.push((k, n)),
            }
        }
        m.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.0.as_bytes().cmp(b.0.as_bytes()))
        });
        m
    };
    rp.title("Page counts for all tables with their indexes");
    for (k, n) in page_counts(|r| &r.tblname) {
        rp.line_pct(&k, n, n, n_page);
    }
    rp.title("Page counts for all tables and indexes separately");
    for (k, n) in page_counts(|r| &r.name) {
        rp.line_pct(&k, n, n, n_page);
    }
    let all: Vec<&SpaceUsed> = su.iter().collect();
    rp.subreport("All tables and indexes", &all, pgsz, n_page);
    let sel = |f: &dyn Fn(&SpaceUsed) -> bool| su.iter().filter(|r| f(r)).collect::<Vec<_>>();
    rp.subreport("All tables", &sel(&|r| !r.is_index), pgsz, n_page);
    if n_wo > 0 {
        rp.subreport(
            "All WITHOUT ROWID tables",
            &sel(&|r| r.is_without_rowid),
            pgsz,
            n_page,
        );
        rp.subreport(
            "All rowid tables",
            &sel(&|r| !r.is_without_rowid && !r.is_index),
            pgsz,
            n_page,
        );
    }
    rp.subreport("All indexes", &sel(&|r| r.is_index), pgsz, n_page);

    // Per-table sections, grouped by upper(tblname).
    let mut groups: Vec<(String, String, i64)> = Vec::new();
    for r in &su {
        let k = r.tblname.to_ascii_uppercase();
        match groups.iter_mut().find(|(x, _, _)| *x == k) {
            Some(g) => {
                g.1 = r.tblname.clone();
                g.2 += r.is_index as i64;
            }
            None => groups.push((k, r.tblname.clone(), r.is_index as i64)),
        }
    }
    groups.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    for (upper, name, n_sub) in &groups {
        if *n_sub == 0 {
            rp.subreport(
                &format!("Table {upper}"),
                &sel(&|r| r.name == *name),
                pgsz,
                n_page,
            );
        } else {
            rp.subreport(
                &format!("Table {upper} and all its indexes"),
                &sel(&|r| r.tblname == *name),
                pgsz,
                n_page,
            );
            rp.subreport(
                &format!("Table {upper} w/o any indexes"),
                &sel(&|r| r.name == *name),
                pgsz,
                n_page,
            );
            if *n_sub > 1 {
                rp.subreport(
                    &format!("All indexes of table {upper}"),
                    &sel(&|r| r.tblname == *name && r.is_index),
                    pgsz,
                    n_page,
                );
            }
            for idx in su.iter().filter(|r| r.is_index && r.tblname == *name) {
                rp.subreport(
                    &format!("Index {}", idx.name.to_ascii_uppercase()),
                    &sel(&|r| r.name == idx.name),
                    pgsz,
                    n_page,
                );
            }
        }
    }

    rp.title("Raw data used to generate this report");
    rp.out.push_str(
        "The following SQL will create a table named \"space_used\" which\n\
         contains most of the information used to generate the report above.\n",
    );
    let mut out = rp.out.replace("*/", "+/");
    out.push_str(
        "*/\n\
BEGIN;\n\
CREATE TABLE space_used(\n   name text,                -- A table or index\n   tblname text,             -- Table that owns name\n   is_index boolean,         -- TRUE if it is an index\n   is_without_rowid boolean, -- TRUE if WITHOUT ROWID table\n   nentry int,               -- Number of entries in the BTree\n   leaf_entries int,         -- Number of leaf entries\n   depth int,                -- Depth of the b-tree\n   payload int,              -- Total data in this table/index\n   ovfl_payload int,         -- Total data on overflow pages\n   ovfl_cnt int,             -- Entries that use overflow\n   mx_payload int,           -- Maximum payload size\n   int_pages int,            -- Interior pages used\n   leaf_pages int,           -- Leaf pages used\n   ovfl_pages int,           -- Overflow pages used\n   int_unused int,           -- Unused bytes on interior pages\n   leaf_unused int,          -- Unused bytes on primary pages\n   ovfl_unused int,          -- Unused bytes on overflow pages\n   int_entries int           -- B-tree entries on internal pages\n);\n\
INSERT INTO space_used VALUES\n",
    );
    let rows: Vec<String> = su
        .iter()
        .map(|r| {
            format!(
                " ({},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{})",
                quote_lit(&r.name),
                quote_lit(&r.tblname),
                r.is_index as i64,
                r.is_without_rowid as i64,
                r.nentry,
                r.leaf_entries,
                r.depth,
                r.payload,
                r.ovfl_payload,
                r.ovfl_cnt,
                r.mx_payload,
                r.int_pages,
                r.leaf_pages,
                r.ovfl_pages,
                r.int_unused,
                r.leaf_unused,
                r.ovfl_unused,
                r.int_entries
            )
        })
        .collect();
    out.push_str(&rows.join(",\n"));
    out.push_str(";\nCOMMIT;");
    Ok(Value::Text(out.as_str().into()))
}

/// Build the `space_used` rows: one per b-tree, aggregated from `dbstat`,
/// in name order (the `GROUP BY allname` of diskused.c).
fn collect_space_used(db: &Connection, sw: &str) -> Result<Vec<SpaceUsed>> {
    let objs = db.query(&format!(
        "SELECT name, tbl_name, type FROM {sw}.sqlite_schema"
    ))?;
    let wr = db.query(&format!("SELECT name FROM {sw}.pragma_table_list WHERE wr"))?;
    let wr_names: Vec<String> = wr.rows.iter().map(|r| super::text_of(r.first())).collect();
    let mut allobj: Vec<(String, String, bool, bool)> =
        vec![("sqlite_schema".into(), "sqlite_schema".into(), false, false)];
    for r in &objs.rows {
        let name = super::text_of(r.first());
        let tbl = super::text_of(r.get(1));
        let ty = super::text_of(r.get(2));
        let isworowid = ty == "table" && wr_names.contains(&name);
        allobj.push((name, tbl, ty == "index", isworowid));
    }
    let stat =
        db.query("SELECT name, path, pagetype, ncell, payload, unused, mx_payload FROM dbstat")?;
    let mut out: Vec<SpaceUsed> = Vec::new();
    for r in &stat.rows {
        let name = super::text_of(r.first());
        let Some(obj) = allobj.iter().find(|o| o.0 == name) else {
            continue;
        };
        let path = super::text_of(r.get(1));
        let ptype = super::text_of(r.get(2));
        let int = |k: usize| match r.get(k) {
            Some(Value::Integer(i)) => *i,
            _ => 0,
        };
        let (ncell, payload, unused, mx) = (int(3), int(4), int(5), int(6));
        let pos = match out.iter().position(|s| s.name == name) {
            Some(p) => p,
            None => {
                out.push(SpaceUsed {
                    name: name.clone(),
                    tblname: obj.1.clone(),
                    is_index: obj.2,
                    is_without_rowid: obj.3,
                    ..Default::default()
                });
                out.len() - 1
            }
        };
        let s = &mut out[pos];
        s.nentry += ncell;
        let depth_path = if path.contains('+') {
            ""
        } else {
            path.as_str()
        };
        s.depth = s.depth.max((depth_path.len() as i64 + 3) / 4);
        s.payload += payload;
        s.mx_payload = s.mx_payload.max(mx);
        if path.ends_with("+000000") {
            s.ovfl_cnt += 1;
        }
        match ptype.as_str() {
            "leaf" => {
                s.leaf_entries += ncell;
                s.leaf_pages += 1;
                s.leaf_unused += unused;
            }
            "internal" => {
                s.int_pages += 1;
                s.int_unused += unused;
                s.int_entries += ncell;
            }
            "overflow" => {
                s.ovfl_payload += payload;
                s.ovfl_pages += 1;
                s.ovfl_unused += unused;
            }
            _ => {}
        }
    }
    out.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    Ok(out)
}
