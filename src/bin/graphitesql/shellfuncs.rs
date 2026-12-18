//! More SQL functions the C shell registers on every connection: `stmtrand()`
//! (ext/misc/stmtrand.c), `strdup()` (ext/misc/strdup.c), `lsmode()`
//! (ext/misc/fileio.c), `sha1_query()` (ext/misc/sha1.c), `sha3_agg()`
//! (ext/misc/shathree.c), and shell.c.in's own `strtod()`, `dtostr()`,
//! `shell_add_schema()`, `shell_module_schema()`, `shell_putsnl()`,
//! `shell_temp_filename()` and `edit()`.

use graphitesql::{AggregateFunction, Connection, Error, Result, Value};
use std::cell::{Cell, RefCell};

thread_local! {
    /// `stmtrand()`'s generator (`Stmtrand`, the statement's auxdata): reset
    /// when the shell starts a statement.
    static STMTRAND: Cell<Option<(u32, u32)>> = const { Cell::new(None) };
    /// A `sha1_query()` is running (its `"sha1_query()"` client data).
    static SHA1_QUERY_ACTIVE: Cell<bool> = const { Cell::new(false) };
    /// Set by a `sha1_query()` nested in a running one (`isRecursive`).
    static SHA1_QUERY_RECURSED: Cell<bool> = const { Cell::new(false) };
    /// Text `shell_putsnl()` printed while a statement ran, written to the
    /// shell's output before the statement's rows.
    static PUTS: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn err(m: impl Into<String>) -> Error {
    Error::Error(m.into())
}

fn wrong_args(name: &str) -> Error {
    err(format!("wrong number of arguments to function {name}()"))
}

/// `sqlite3_value_text` (`None` for NULL).
pub(super) fn value_text(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Text(t) => Some(t.as_bytes().to_vec()),
        Value::Blob(b) => Some(b.to_vec()),
        other => Some(super::qrf_text(other).into_bytes()),
    }
}

/// The longest prefix of `z` that is a decimal floating-point number
/// (`sqlite3AtoF` / C `strtod` without hex), parsed.
fn leading_real(z: &[u8]) -> Option<f64> {
    let mut i = 0;
    if matches!(z.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let d0 = i;
    while z.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let mut digits = i - d0;
    if z.get(i) == Some(&b'.') {
        let f0 = i + 1;
        let mut j = f0;
        while z.get(j).is_some_and(u8::is_ascii_digit) {
            j += 1;
        }
        if digits > 0 || j > f0 {
            digits += j - f0;
            i = j;
        }
    }
    if digits == 0 {
        return None;
    }
    if matches!(z.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(z.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        let e0 = j;
        while z.get(j).is_some_and(u8::is_ascii_digit) {
            j += 1;
        }
        if j > e0 {
            i = j;
        }
    }
    std::str::from_utf8(&z[..i]).ok()?.parse().ok()
}

/// `sqlite3_value_double`.
fn value_double(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Integer(i) => *i as f64,
        Value::Real(r) => *r,
        Value::Text(t) => leading_real(t.as_bytes().trim_ascii_start()).unwrap_or(0.0),
        Value::Blob(b) => leading_real(b.trim_ascii_start()).unwrap_or(0.0),
    }
}

/// `sqlite3_value_int64`.
pub(super) fn value_int64(v: &Value) -> i64 {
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

/// C `strtod(z, 0)`: leading whitespace, then a decimal or hexadecimal
/// floating-point number, `inf`/`infinity` or `nan`; 0.0 if none.
fn c_strtod(z: &[u8]) -> f64 {
    let z = z.trim_ascii_start();
    let (neg, body) = match z.first() {
        Some(b'-') => (true, &z[1..]),
        Some(b'+') => (false, &z[1..]),
        _ => (false, z),
    };
    let sign = |r: f64| if neg { -r } else { r };
    let lower: Vec<u8> = body.iter().take(8).map(u8::to_ascii_lowercase).collect();
    if lower.starts_with(b"inf") {
        return sign(f64::INFINITY);
    }
    if lower.starts_with(b"nan") {
        return sign(f64::NAN);
    }
    if lower.starts_with(b"0x") {
        let h = &body[2..];
        let mut m = 0f64;
        let mut i = 0;
        let mut any = false;
        let mut scale = 0i32;
        while let Some(d) = h.get(i).and_then(|c| (*c as char).to_digit(16)) {
            m = m * 16.0 + f64::from(d);
            any = true;
            i += 1;
        }
        if h.get(i) == Some(&b'.') {
            i += 1;
            while let Some(d) = h.get(i).and_then(|c| (*c as char).to_digit(16)) {
                m = m * 16.0 + f64::from(d);
                scale -= 4;
                any = true;
                i += 1;
            }
        }
        if !any {
            return sign(0.0);
        }
        if matches!(h.get(i), Some(b'p' | b'P')) {
            let mut j = i + 1;
            let eneg = h.get(j) == Some(&b'-');
            if matches!(h.get(j), Some(b'+' | b'-')) {
                j += 1;
            }
            let e0 = j;
            let mut e = 0i32;
            while let Some(d) = h.get(j).filter(|c| c.is_ascii_digit()) {
                e = e.saturating_mul(10).saturating_add(i32::from(d - b'0'));
                j += 1;
            }
            if j > e0 {
                scale = scale.saturating_add(if eneg { -e } else { e });
            }
        }
        return sign(m * 2f64.powi(scale));
    }
    sign(leading_real(body).unwrap_or(0.0))
}

/// C `printf("%#+.*e", n, r)`.
fn c_format_e(r: f64, n: usize) -> String {
    if r.is_nan() {
        return if r.is_sign_negative() { "-nan" } else { "+nan" }.into();
    }
    if r.is_infinite() {
        return if r < 0.0 { "-inf" } else { "+inf" }.into();
    }
    let s = format!("{:.*e}", n, r.abs());
    let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let sign = if r.is_sign_negative() { '-' } else { '+' };
    let esign = if exp < 0 { '-' } else { '+' };
    let mut mant = mant.to_string();
    if !mant.contains('.') {
        mant.push('.');
    }
    format!("{sign}{mant}e{esign}{:02}", exp.abs())
}

/// `lsModeFunc`: an `ls -l` style rendering of a `st_mode`.
fn ls_mode(mode: i64) -> String {
    let mode = mode as i32;
    let mut z = String::with_capacity(10);
    z.push(match mode & 0o170000 {
        0o120000 => 'l',
        0o100000 => '-',
        0o040000 => 'd',
        _ => '?',
    });
    for i in 0..3 {
        let m = mode >> ((2 - i) * 3);
        z.push(if m & 4 != 0 { 'r' } else { '-' });
        z.push(if m & 2 != 0 { 'w' } else { '-' });
        z.push(if m & 1 != 0 { 'x' } else { '-' });
    }
    z
}

/// A random `u64` (`sqlite3_randomness`).
fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    h.finish()
}

/// `stmtrandFunc`.
fn stmtrand(args: &[Value]) -> Value {
    let (mut x, mut y) = STMTRAND.with(|s| s.get()).unwrap_or_else(|| {
        let seed = args.first().map_or(0, |v| value_int64(v) as u32);
        (seed | 1, seed)
    });
    x = (x >> 1) ^ ((1u32.wrapping_add(!(x & 1))) & 0xd000_0001);
    y = y.wrapping_mul(1_103_515_245).wrapping_add(12345);
    STMTRAND.with(|s| s.set(Some((x, y))));
    Value::Integer(i64::from((x ^ y) & 0x7fff_ffff))
}

/// The shell starts a statement: `stmtrand()` reseeds (its auxdata belongs
/// to the prepared statement).
pub fn statement_start() {
    STMTRAND.with(|s| s.set(None));
}

/// Take the text `shell_putsnl()` printed since the last call.
pub fn take_puts() -> Vec<u8> {
    PUTS.with(|p| std::mem::take(&mut *p.borrow_mut()))
}

/// `sha3UpdateFromValue` / the per-value encoding of `sha1_query()`.
fn hash_value(buf: &mut Vec<u8>, v: &Value) {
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
            buf.extend_from_slice(format!("T{}:", t.as_bytes().len()).as_bytes());
            buf.extend_from_slice(t.as_bytes());
        }
        Value::Blob(b) => {
            buf.extend_from_slice(format!("B{}:", b.len()).as_bytes());
            buf.extend_from_slice(b);
        }
    }
}

/// `sha3_agg(Y [, SIZE])`'s accumulator: the encoded inputs, hashed by
/// `xFinal` (no row: NULL).
#[derive(Default)]
struct Sha3Agg {
    size: Option<u16>,
    buf: Vec<u8>,
}

impl AggregateFunction for Sha3Agg {
    fn step(&mut self, args: &[Value]) -> Result<()> {
        if args.is_empty() || args.len() > 2 {
            return Err(wrong_args("sha3_agg"));
        }
        if self.size.is_none() {
            let sz = match args.get(1).map(value_int64) {
                Some(s @ (224 | 384 | 512)) => s as u16,
                _ => 256,
            };
            self.size = Some(sz);
        }
        hash_value(&mut self.buf, &args[0]);
        Ok(())
    }
    fn finalize(&mut self) -> Result<Value> {
        Ok(match self.size {
            Some(sz) => Value::Blob(graphitesql::util::sha::sha3(&self.buf, sz)),
            None => Value::Null,
        })
    }
}

/// `sha1QueryFunc`.
fn sha1_query(conn: &Connection, args: &[Value]) -> Result<Value> {
    if args.len() != 1 {
        return Err(wrong_args("sha1_query"));
    }
    let Some(sql) = value_text(&args[0]) else {
        return Ok(Value::Null);
    };
    let sql = String::from_utf8_lossy(&sql).into_owned();
    if SHA1_QUERY_ACTIVE.with(|a| a.get()) {
        SHA1_QUERY_RECURSED.with(|r| r.set(true));
        return Ok(Value::Null);
    }
    SHA1_QUERY_RECURSED.with(|r| r.set(false));
    let mut buf = Vec::new();
    for stmt in super::funcs::split_with_semis(&sql) {
        let body = stmt.trim();
        if body.is_empty() || body == ";" {
            continue;
        }
        SHA1_QUERY_ACTIVE.with(|a| a.set(true));
        let r = conn.query(stmt);
        SHA1_QUERY_ACTIVE.with(|a| a.set(false));
        let r = match r {
            Ok(r) => r,
            Err(Error::Unsupported(m)) if m.contains("use execute()") => {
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
                hash_value(&mut buf, v);
            }
        }
    }
    if SHA1_QUERY_RECURSED.with(|r| r.replace(false)) {
        return Err(err("recursive use of sha1_query()"));
    }
    let digest = graphitesql::util::sha::sha1(&buf);
    Ok(Value::Text(
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            .into(),
    ))
}

/// `editFunc`: write the value to a temporary file, run the editor on it,
/// and return the file's new content.
fn edit(args: &[Value], on_disk: bool) -> Result<Value> {
    if args.is_empty() || args.len() > 2 {
        return Err(wrong_args("edit"));
    }
    let editor = match args.get(1) {
        Some(v) => value_text(v).map(|b| String::from_utf8_lossy(&b).into_owned()),
        None => std::env::var("VISUAL").ok(),
    };
    let Some(editor) = editor else {
        return Err(err("no editor for edit()"));
    };
    if matches!(args[0], Value::Null) {
        return Err(err("NULL input to edit()"));
    }
    // SQLITE_FCNTL_TEMPFILENAME: the unix VFS's temporary name for a
    // database on disk; "temp%llx" otherwise.
    let r = random_u64();
    let temp = if on_disk {
        std::env::temp_dir()
            .join(format!("etilqs_{r:x}"))
            .to_string_lossy()
            .into_owned()
    } else {
        format!("temp{r:x}")
    };
    let bin = matches!(args[0], Value::Blob(_));
    let data = value_text(&args[0]).unwrap_or_default();
    let has_crlf = !bin && data.windows(2).any(|w| w == b"\r\n");
    let result = (|| {
        if std::fs::write(&temp, &data).is_err() {
            return Err(err("edit() cannot open temp file"));
        }
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{editor} \"{temp}\""))
            .status();
        if !status.is_ok_and(|s| s.success()) {
            return Err(err("EDITOR returned non-zero"));
        }
        let Ok(mut p) = std::fs::read(&temp) else {
            return Err(err("edit() cannot reopen temp file after edit"));
        };
        if bin {
            return Ok(Value::Blob(p));
        }
        if !has_crlf {
            let mut out = Vec::with_capacity(p.len());
            let mut i = 0;
            while i < p.len() {
                if p[i] == b'\r' && p.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
                out.push(p[i]);
                i += 1;
            }
            p = out;
        }
        Ok(Value::Text(String::from_utf8_lossy(&p).as_ref().into()))
    })();
    let _ = std::fs::remove_file(&temp);
    result
}

/// `newTempFile`'s name: `$HOME/temp-<31 random base-36 digits>.<suffix>`.
fn temp_filename(suffix: &str) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut z = String::with_capacity(31);
    let mut r = 0u64;
    for i in 0..31 {
        if i % 12 == 0 {
            r = random_u64();
        }
        z.push(char::from(DIGITS[(r % 36) as usize]));
        r /= 36;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    format!("{home}/temp-{z}.{suffix}")
}

/// Register the functions. `on_disk`: the database is a file (for
/// `edit()`'s temporary file); `safe`: `--safe` (no fileio.c functions).
pub fn register(conn: &mut Connection, on_disk: bool, safe: bool) {
    if !safe {
        conn.register_function("lsmode", |args| {
            if args.len() != 1 {
                return Err(wrong_args("lsmode"));
            }
            Ok(Value::Text(ls_mode(value_int64(&args[0])).into()))
        });
    }
    conn.register_function("stmtrand", |args| {
        if args.len() > 1 {
            return Err(wrong_args("stmtrand"));
        }
        Ok(stmtrand(args))
    });
    conn.register_function("strdup", |args| {
        if args.len() != 1 {
            return Err(wrong_args("strdup"));
        }
        Ok(match &args[0] {
            Value::Null => Value::Null,
            Value::Blob(b) => Value::Blob(b.to_vec()),
            v => {
                let mut t = value_text(v).unwrap_or_default();
                if let Some(n) = t.iter().position(|&c| c == 0) {
                    t.truncate(n);
                }
                Value::Text(String::from_utf8_lossy(&t).as_ref().into())
            }
        })
    });
    conn.register_function("strtod", |args| {
        if args.len() != 1 {
            return Err(wrong_args("strtod"));
        }
        Ok(match value_text(&args[0]) {
            None => Value::Null,
            Some(z) => {
                let r = c_strtod(&z);
                if r.is_nan() {
                    Value::Null
                } else {
                    Value::Real(r)
                }
            }
        })
    });
    conn.register_function("dtostr", |args| {
        if args.is_empty() || args.len() > 2 {
            return Err(wrong_args("dtostr"));
        }
        let r = value_double(&args[0]);
        let nn = args.get(1).map_or(26, value_int64);
        Ok(Value::Text(c_format_e(r, nn.clamp(1, 350) as usize).into()))
    });
    conn.register_function_with_conn("shell_add_schema", |c, args| {
        if args.len() != 3 {
            return Err(wrong_args("shell_add_schema"));
        }
        let txt = |v: &Value| value_text(v).map(|b| String::from_utf8_lossy(&b).into_owned());
        let Some(sql) = txt(&args[0]) else {
            return Ok(args[0].clone());
        };
        let schema = txt(&args[1]);
        let name = txt(&args[2]).unwrap_or_default();
        let out = super::add_schema_name(c, &sql, schema.as_deref(), &name);
        if out == sql {
            return Ok(args[0].clone());
        }
        Ok(Value::Text(out.into()))
    });
    conn.register_function_with_conn("shell_module_schema", |c, args| {
        if args.len() != 1 {
            return Err(wrong_args("shell_module_schema"));
        }
        let Some(name) = value_text(&args[0]) else {
            return Ok(Value::Null);
        };
        let name = String::from_utf8_lossy(&name).into_owned();
        Ok(match super::fake_schema(c, None, &name) {
            Some(f) => Value::Text(format!("/* {f} */").into()),
            None => Value::Null,
        })
    });
    conn.register_function("shell_putsnl", |args| {
        if args.len() != 1 {
            return Err(wrong_args("shell_putsnl"));
        }
        let mut t = value_text(&args[0]).unwrap_or_else(|| b"(null)".to_vec());
        t.push(b'\n');
        PUTS.with(|p| p.borrow_mut().extend_from_slice(&t));
        Ok(args[0].clone())
    });
    conn.register_function("shell_temp_filename", |args| {
        if args.len() != 1 {
            return Err(wrong_args("shell_temp_filename"));
        }
        let suffix = value_text(&args[0]).unwrap_or_default();
        Ok(Value::Text(
            temp_filename(&String::from_utf8_lossy(&suffix)).into(),
        ))
    });
    conn.register_function("edit", move |args| edit(args, on_disk));
    conn.register_function_with_conn("sha1_query", sha1_query);
    conn.register_aggregate_function("sha3_agg", || Box::<Sha3Agg>::default());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_e_like_c() {
        assert_eq!(c_format_e(0.1, 3), "+1.000e-01");
        assert_eq!(c_format_e(-0.0, 2), "-0.00e+00");
        assert_eq!(c_format_e(1e300, 3), "+1.000e+300");
        assert_eq!(c_format_e(5.0, 1), "+5.0e+00");
    }

    #[test]
    fn strtod_forms() {
        assert_eq!(c_strtod(b"1.5e3x"), 1500.0);
        assert_eq!(c_strtod(b" 0x1p4"), 16.0);
        assert_eq!(c_strtod(b"abc"), 0.0);
        assert!(c_strtod(b"-inf").is_infinite());
    }

    #[test]
    fn lsmode_bits() {
        assert_eq!(ls_mode(16877), "drwxr-xr-x");
        assert_eq!(ls_mode(0), "?---------");
    }
}
