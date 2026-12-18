//! The SQL functions of the C shell's zlib extensions: the `zipfile()`
//! aggregate and the `zipfile_cds()` overload (ext/misc/zipfile.c), and
//! `sqlar_compress()` / `sqlar_uncompress()` (ext/misc/sqlar.c). The
//! `zipfile` virtual table itself is the library's (registered with
//! `Connection::register_shell_modules`). Like `open_db`, none of these
//! exist under `--safe`.

use super::shellfuncs::{value_int64, value_text};
use graphitesql::util::deflate;
use graphitesql::util::zip;
use graphitesql::{AggregateFunction, Connection, Error, Result, Value};

fn err(m: impl Into<String>) -> Error {
    Error::Error(m.into())
}

/// `sqlite3_value_bytes`.
fn value_bytes(v: &Value) -> usize {
    value_text(v).map_or(0, |b| b.len())
}

/// `zipfileTime`.
fn zipfile_time() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as u32)
}

/// `zipfileGetTime`.
fn get_time(v: Option<&Value>) -> u32 {
    match v {
        None | Some(Value::Null) => zipfile_time(),
        Some(v) => value_int64(v) as u32,
    }
}

/// `ZipfileCtx`: the archive being assembled by `zipfile()`.
#[derive(Default)]
struct ZipAgg {
    n_entry: usize,
    body: Vec<u8>,
    cds: Vec<u8>,
}

impl AggregateFunction for ZipAgg {
    /// `zipfileStep`.
    fn step(&mut self, args: &[Value]) -> Result<()> {
        let n_val = args.len();
        if n_val != 2 && n_val != 4 && n_val != 5 {
            return Err(err("wrong number of arguments to function zipfile()"));
        }
        let p_name = &args[0];
        let (p_mode, p_mtime, p_data, p_method) = if n_val == 2 {
            (None, None, &args[1], None)
        } else {
            (Some(&args[1]), Some(&args[2]), &args[3], args.get(4))
        };
        let Some(mut name) = value_text(p_name) else {
            return Err(err("first argument to zipfile() must be non-NULL"));
        };
        if name.len() > zip::MX_NAME {
            return Err(err(format!(
                "filename argument to zipfile() too big; max: {} bytes",
                zip::MX_NAME
            )));
        }
        if self.n_entry >= zip::MX_ENTRY {
            return Err(err(format!(
                "too many entries for zipfile(); max: {}",
                zip::MX_ENTRY
            )));
        }
        let mut i_method: i32 = -1;
        if let Some(m) = p_method
            && !matches!(m, Value::Null)
        {
            i_method = value_int64(m) as i32;
            if i_method != 0 && i_method != 8 {
                return Err(err(format!("illegal method value: {i_method}")));
            }
        }
        let is_dir;
        let mut data: Vec<u8> = Vec::new();
        let mut sz_uncompressed = 0usize;
        let mut crc = 0u32;
        if matches!(p_data, Value::Null) {
            is_dir = true;
            i_method = 0;
        } else {
            is_dir = false;
            data = value_text(p_data).unwrap_or_default();
            sz_uncompressed = data.len();
            crc = deflate::crc32(0, &data);
            if i_method < 0 || i_method == 8 {
                let out = deflate::deflate_raw(&data, 9);
                if i_method == 8 || out.len() < data.len() {
                    data = out;
                    i_method = 8;
                } else {
                    i_method = 0;
                }
            }
        }
        let mode_text = p_mode.and_then(value_text);
        let mode_int = p_mode.map_or(0, value_int64) as i32;
        let mode =
            zip::get_mode(mode_text.as_deref(), mode_int, is_dir).map_err(|e| err(e.message()))?;
        let mtime = get_time(p_mtime);
        if !is_dir {
            if name.last() == Some(&b'/') {
                return Err(err("non-directory name must not end with /"));
            }
        } else if name.last() != Some(&b'/') {
            // sqlite3_mprintf("%s/"): the name up to its first NUL.
            if let Some(n) = name.iter().position(|&c| c == 0) {
                name.truncate(n);
            }
            name.push(b'/');
        } else {
            let mut n = name.len();
            while n > 1 && name[n - 2] == b'/' {
                n -= 1;
            }
            name.truncate(n);
        }
        let mut cds = zip::new_cds(
            &name,
            i_method as u16,
            mtime,
            crc,
            data.len() as u32,
            sz_uncompressed as u32,
            mode,
            self.body.len() as u32,
        );
        zip::serialize_lfh(&mut cds, mtime, &mut self.body);
        self.body.extend_from_slice(&data);
        zip::serialize_cds(&cds, None, mtime, &mut self.cds);
        self.n_entry += 1;
        Ok(())
    }

    /// `zipfileFinal`.
    fn finalize(&mut self) -> Result<Value> {
        if self.n_entry == 0 {
            return Ok(Value::Null);
        }
        let eocd = zip::Eocd {
            n_entry: self.n_entry as u16,
            n_entry_total: self.n_entry as u16,
            n_size: self.cds.len() as u32,
            offset: self.body.len() as u32,
            ..zip::Eocd::default()
        };
        let mut out = std::mem::take(&mut self.body);
        out.extend_from_slice(&self.cds);
        zip::serialize_eocd(&eocd, &mut out);
        Ok(Value::Blob(out))
    }
}

/// `sqlarCompressFunc`.
fn sqlar_compress(args: &[Value]) -> Result<Value> {
    if args.len() != 1 {
        return Err(err(
            "wrong number of arguments to function sqlar_compress()",
        ));
    }
    if let Value::Blob(b) = &args[0] {
        let out = deflate::compress(b, -1);
        if out.len() < b.len() {
            return Ok(Value::Blob(out));
        }
    }
    Ok(args[0].clone())
}

/// `sqlarUncompressFunc`.
fn sqlar_uncompress(args: &[Value]) -> Result<Value> {
    if args.len() != 2 {
        return Err(err(
            "wrong number of arguments to function sqlar_uncompress()",
        ));
    }
    let sz = value_int64(&args[1]);
    if sz <= 0 || sz as u64 == value_bytes(&args[0]) as u64 {
        return Ok(args[0].clone());
    }
    let data = value_text(&args[0]).unwrap_or_default();
    match deflate::uncompress(&data, sz as usize) {
        Some(out) => Ok(Value::Blob(out)),
        None => Err(err("error in uncompress()")),
    }
}

/// Register the functions as `sqlite3_zipfile_init` and `sqlite3_sqlar_init`
/// do (not under `--safe`).
pub fn register(conn: &mut Connection, safe: bool) {
    if safe {
        return;
    }
    // sqlite3_overload_function("zipfile_cds", -1): only a zipfile table's
    // xFindFunction gives it an implementation.
    conn.register_function("zipfile_cds", |_| {
        Err(err(
            "unable to use function zipfile_cds in the requested context",
        ))
    });
    conn.register_aggregate_function("zipfile", || Box::<ZipAgg>::default());
    conn.register_function("sqlar_compress", sqlar_compress);
    conn.register_function("sqlar_uncompress", sqlar_uncompress);
}
