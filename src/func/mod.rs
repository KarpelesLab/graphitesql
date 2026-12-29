//! The built-in SQL functions (func.c, date.c, json.c, …): the scalar
//! functions [`call_scalar`] runs for the VM's `OP_Function` /
//! `OP_PureFunc`, the aggregate accumulators of `OP_AggStep` (`agg`), the
//! date/time ([`datetime`]) and JSON ([`json`]) libraries, and SQLite's value
//! semantics they share ([`ops`]).

pub(crate) mod agg;
pub mod datetime;
pub mod json;
pub mod ops;
#[cfg(feature = "std")]
mod tz;

use crate::error::{Error, Result};
use crate::value::Value;
use alloc::string::String;
use alloc::vec::Vec;
use ops as eval;

/// Defines [`Fid`] from `variant = "name"` pairs.
macro_rules! builtin_fids {
    ($($id:ident = $name:literal,)*) => {
        /// The built-in scalar function a `FuncDef` names, resolved once when
        /// the statement is prepared (as `sqlite3FindFunction` resolves the
        /// `FuncDef` whose `xSFunc` the `OP_Function` calls), so that a call
        /// dispatches on this id rather than on the function's name.
        /// [`Fid::Other`]: no built-in body here (an application function,
        /// an internal or extension function with its own body).
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
        #[repr(u16)]
        pub enum Fid {
            /// Not one of the built-in scalar functions of [`call_scalar`].
            #[default]
            Other,
            $(
                #[doc = concat!("`", $name, "()`.")]
                $id,
            )*
        }

        impl Fid {
            /// The id of the built-in scalar function `name` (lower case).
            pub fn from_name(name: &str) -> Fid {
                match name {
                    $($name => Fid::$id,)*
                    _ => Fid::Other,
                }
            }
        }
    };
}

builtin_fids! {
    last_insert_rowid = "last_insert_rowid",
    changes = "changes",
    total_changes = "total_changes",
    random = "random",
    randomblob = "randomblob",
    coalesce = "coalesce",
    ifnull = "ifnull",
    json_quote = "json_quote",
    arrow = "->",
    arrow_text = "->>",
    abs = "abs",
    length = "length",
    octet_length = "octet_length",
    glob = "glob",
    regexpi = "regexpi",
    regexp = "regexp",
    lower = "lower",
    upper = "upper",
    trim = "trim",
    ltrim = "ltrim",
    rtrim = "rtrim",
    soundex = "soundex",
    r#typeof = "typeof",
    nullif = "nullif",
    substr = "substr",
    substring = "substring",
    instr = "instr",
    replace = "replace",
    round = "round",
    min = "min",
    max = "max",
    hex = "hex",
    base64 = "base64",
    is_base85 = "is_base85",
    base85 = "base85",
    ieee754 = "ieee754",
    ieee754_mantissa = "ieee754_mantissa",
    ieee754_exponent = "ieee754_exponent",
    ieee754_to_blob = "ieee754_to_blob",
    ieee754_inc = "ieee754_inc",
    ieee754_to_int = "ieee754_to_int",
    ieee754_from_int = "ieee754_from_int",
    ieee754_from_blob = "ieee754_from_blob",
    sha1 = "sha1",
    sha1b = "sha1b",
    sha3 = "sha3",
    char = "char",
    unicode = "unicode",
    iif = "iif",
    r#if = "if",
    sqlite_version = "sqlite_version",
    sqlite_source_id = "sqlite_source_id",
    sqlite_compileoption_used = "sqlite_compileoption_used",
    sqlite_compileoption_get = "sqlite_compileoption_get",
    zeroblob = "zeroblob",
    quote = "quote",
    unistr = "unistr",
    unistr_quote = "unistr_quote",
    subtype = "subtype",
    sign = "sign",
    concat = "concat",
    concat_ws = "concat_ws",
    like = "like",
    likely = "likely",
    unlikely = "unlikely",
    likelihood = "likelihood",
    unhex = "unhex",
    pi = "pi",
    ceil = "ceil",
    ceiling = "ceiling",
    floor = "floor",
    trunc = "trunc",
    sqrt = "sqrt",
    exp = "exp",
    ln = "ln",
    log2 = "log2",
    sin = "sin",
    cos = "cos",
    tan = "tan",
    asin = "asin",
    acos = "acos",
    atan = "atan",
    sinh = "sinh",
    cosh = "cosh",
    tanh = "tanh",
    asinh = "asinh",
    acosh = "acosh",
    atanh = "atanh",
    degrees = "degrees",
    radians = "radians",
    log10 = "log10",
    log = "log",
    pow = "pow",
    power = "power",
    atan2 = "atan2",
    r#mod = "mod",
    json = "json",
    jsonb = "jsonb",
    json_valid = "json_valid",
    json_error_position = "json_error_position",
    json_pretty = "json_pretty",
    json_type = "json_type",
    json_array_length = "json_array_length",
    json_extract = "json_extract",
    jsonb_extract = "jsonb_extract",
    json_array = "json_array",
    jsonb_array = "jsonb_array",
    json_object = "json_object",
    jsonb_object = "jsonb_object",
    json_set = "json_set",
    json_insert = "json_insert",
    json_replace = "json_replace",
    jsonb_set = "jsonb_set",
    jsonb_insert = "jsonb_insert",
    jsonb_replace = "jsonb_replace",
    json_array_insert = "json_array_insert",
    jsonb_array_insert = "jsonb_array_insert",
    json_remove = "json_remove",
    jsonb_remove = "jsonb_remove",
    json_patch = "json_patch",
    jsonb_patch = "jsonb_patch",
    decimal = "decimal",
    decimal_exp = "decimal_exp",
    decimal_pow2 = "decimal_pow2",
    decimal_add = "decimal_add",
    decimal_sub = "decimal_sub",
    decimal_mul = "decimal_mul",
    decimal_cmp = "decimal_cmp",
    date = "date",
    time = "time",
    datetime = "datetime",
    current_date = "current_date",
    current_time = "current_time",
    current_timestamp = "current_timestamp",
    julianday = "julianday",
    unixepoch = "unixepoch",
    strftime = "strftime",
    timediff = "timediff",
    geopoly_json = "geopoly_json",
    geopoly_blob = "geopoly_blob",
    geopoly_area = "geopoly_area",
    geopoly_bbox = "geopoly_bbox",
    geopoly_ccw = "geopoly_ccw",
    geopoly_regular = "geopoly_regular",
    geopoly_contains_point = "geopoly_contains_point",
    geopoly_overlap = "geopoly_overlap",
    geopoly_within = "geopoly_within",
    geopoly_svg = "geopoly_svg",
    geopoly_xform = "geopoly_xform",
    printf = "printf",
    format = "format",
}

impl Fid {
    /// One of the geopoly functions (whose bodies `crate::vtab::vm_geopoly`
    /// provides to the VM).
    pub fn is_geopoly(self) -> bool {
        matches!(
            self,
            Fid::geopoly_json
                | Fid::geopoly_blob
                | Fid::geopoly_area
                | Fid::geopoly_bbox
                | Fid::geopoly_ccw
                | Fid::geopoly_regular
                | Fid::geopoly_contains_point
                | Fid::geopoly_overlap
                | Fid::geopoly_within
                | Fid::geopoly_svg
                | Fid::geopoly_xform
        )
    }
}

/// SQLite's default `SQLITE_MAX_LENGTH`: the largest string/blob a single value
/// may hold. `zeroblob`/`randomblob` error with "string or blob too big" past it
/// rather than attempting a multi-gigabyte allocation.
const MAX_BLOB_LEN: usize = 1_000_000_000;

/// Lower-case hexadecimal digits, for rendering the `sha1()` digest as text
/// (sqlite's `sha1()` returns the hash as lower-case hex, like its extension).
const HEX_DIGITS: [u8; 16] = *b"0123456789abcdef";

/// The calling context of a scalar function (`sqlite3_context`): the
/// connection services it may reach, which arguments carry the JSON subtype
/// (`sqlite3_value_subtype(argv[i]) == JSON_SUBTYPE`), and the collating
/// sequence of a `SQLITE_FUNC_NEEDCOLL` function (`pCtx->pColl`).
#[derive(Clone, Default)]
pub struct ScalarCtx<'a> {
    /// The connection, when one is in scope.
    pub host: Option<&'a dyn crate::vm::vdbe::host::FuncHost>,
    /// Per argument: whether it carries the JSON subtype (shorter than the
    /// argument list when the trailing ones do not).
    pub json_args: &'a [bool],
    /// `pCtx->pColl` (BINARY unless the function needs a collation).
    pub coll: crate::value::Collation,
}

impl ScalarCtx<'_> {
    /// Whether argument `i` carries the JSON subtype.
    pub fn json_arg(&self, i: usize) -> bool {
        self.json_args.get(i).copied().unwrap_or(false)
    }
}

/// Whether the result of `call_scalar_fid(fid, …, args, ctx)` carries the JSON
/// subtype (`sqlite3_result_subtype(ctx, JSON_SUBTYPE)`): the JSON
/// constructors and editors, `->`, `json_extract` of several paths, and
/// `json_extract` of one path that selects an object or array.
pub fn result_has_json_subtype(fid: Fid, args: &[Value]) -> bool {
    match fid {
        Fid::json
        | Fid::json_quote
        | Fid::json_array
        | Fid::json_object
        | Fid::json_insert
        | Fid::json_replace
        | Fid::json_set
        | Fid::json_patch
        | Fid::json_remove
        | Fid::json_array_insert
        | Fid::arrow => true,
        Fid::json_extract if args.len() >= 3 => true,
        Fid::json_extract if args.len() == 2 => {
            !matches!(args[1], Value::Null)
                && matches!(json_root(&args[0]), Ok(Some(root)) if matches!(
                    json::navigate(&root, &json::jtext(&args[1])),
                    Some(json::Json::Array(_) | json::Json::Object(_))
                ))
        }
        _ => false,
    }
}

/// Call the built-in scalar function `lname` (lower case) with the
/// argument values `args` (`OP_Function` / `OP_PureFunc` of a built-in
/// `FuncDef`; the `xSFunc` of func.c, date.c, json.c, …). A name that is no
/// built-in reaches the application functions of `ctx.host`.
pub fn call_scalar(lname: &str, args: &[Value], ctx: &ScalarCtx) -> Result<Value> {
    call_scalar_fid(Fid::from_name(lname), lname, args, ctx)
}

/// [`call_scalar`] of the built-in `fid` (`Fid::from_name(lname)`, resolved
/// when the statement was prepared).
pub fn call_scalar_fid(fid: Fid, lname: &str, args: &[Value], ctx: &ScalarCtx) -> Result<Value> {
    // Connection-state functions: read counters off the connection.
    match fid {
        Fid::last_insert_rowid | Fid::changes | Fid::total_changes => {
            arity(lname, args, 0)?;
            let n = ctx.host.map_or(0, |s| match lname {
                "last_insert_rowid" => s.last_insert_rowid(),
                "changes" => s.changes(),
                _ => s.total_changes(),
            });
            return Ok(Value::Integer(n));
        }
        Fid::random => {
            arity(lname, args, 0)?;
            return Ok(Value::Integer(ctx.host.map_or(0, |s| s.next_random())));
        }
        Fid::randomblob => {
            arity(lname, args, 1)?;
            // SQLite coerces the argument to an integer (NULL/non-numeric text
            // become 0, reals truncate) and clamps N < 1 to a single byte — so
            // randomblob(NULL) is a 1-byte blob, not NULL.
            let n = eval::to_int_value(&args[0]);
            let len = if n < 1 { 1 } else { n as usize };
            if len > MAX_BLOB_LEN {
                return Err(Error::Error("string or blob too big".into()));
            }
            let mut bytes = Vec::new();
            if let Some(s) = ctx.host {
                while bytes.len() < len {
                    bytes.extend_from_slice(&s.next_random().to_le_bytes());
                }
                bytes.truncate(len);
            } else {
                bytes.resize(len, 0);
            }
            return Ok(Value::Blob(bytes));
        }
        _ => {}
    }

    // (The code generator codes `coalesce` / `ifnull` inline, short
    // circuiting; called as functions they take the first non-NULL value.)
    match fid {
        Fid::coalesce => {
            // SQLite requires at least two arguments.
            if args.len() < 2 {
                return Err(wrong_arg_count("coalesce"));
            }
            return Ok(args
                .iter()
                .find(|v| !matches!(v, Value::Null))
                .cloned()
                .unwrap_or(Value::Null));
        }
        Fid::ifnull => {
            arity(lname, args, 2)?;
            return Ok(if matches!(args[0], Value::Null) {
                args[1].clone()
            } else {
                args[0].clone()
            });
        }
        // `json_quote(X)` returns a JSON-subtyped argument as-is (it is already
        // JSON text), and only quotes a value that is *not* JSON. graphite has no
        // value subtypes, so it decides the subtype from the source expression: a
        // JSON-producing call (`json`, `json_array`, …) or a single-path
        // `json_extract` that yields a container (`carries_json_subtype`, runtime).
        // Anything else falls through to the quoting arm below.
        Fid::json_quote if args.len() == 1 && ctx.json_arg(0) => {
            let val = args[0].clone();
            // A JSONB blob (e.g. `json_quote(jsonb('[1,2]'))`) renders as its JSON
            // text; any other blob is rejected.
            if let Value::Blob(b) = &val {
                let j = json::jsonb_might_be_binary(b)
                    .then(|| json::Json::from_jsonb(b))
                    .flatten()
                    .ok_or_else(|| Error::Error("JSON cannot hold BLOB values".into()))?;
                return Ok(json::text_out(j.quote()));
            }
            return Ok(val);
        }
        _ => {}
    }

    let v = args;

    Ok(match fid {
        // The JSON operators `->` and `->>` (json.c `jsonExtractFunc`).
        Fid::arrow | Fid::arrow_text => {
            arity(lname, args, 2)?;
            json::arrow(&v[0], &v[1], lname == "->>")?
        }
        Fid::abs => {
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Null => Value::Null,
                // `abs(-9223372036854775808)` has no i64 result — SQLite errors.
                Value::Integer(i) => match i.checked_abs() {
                    Some(a) => Value::Integer(a),
                    None => return Err(Error::Error("integer overflow".into())),
                },
                // `+ 0.0` normalises a negative-zero result to `0.0`, matching
                // SQLite (`abs(-0.0)` is `0.0`, not `-0.0`).
                Value::Real(r) => Value::Real(crate::util::float::abs(*r) + 0.0),
                // A text/blob argument is coerced to a real (SQLite gives
                // `abs('5')` = 5.0, not 5).
                other => Value::Real(crate::util::float::abs(eval::to_f64(other)) + 0.0),
            }
        }
        Fid::length => {
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Null => Value::Null,
                Value::Blob(b) => Value::Integer(b.len() as i64),
                // Faithful port of SQLite's `lengthFunc` for TEXT: count the
                // characters (a byte with the continuation bytes after it),
                // stopping at the first NUL (C-string semantics) — so
                // `length('A'||char(0)||'B')` is 1. Reading the raw bytes (not a
                // lossy UTF-8 decode) makes a non-UTF-8 text count leniently like
                // SQLite (`length(x'ff'||x'fe')` is 2) instead of collapsing to 0.
                Value::Text(s) => {
                    // A byte from 0x80 up counts with the continuation bytes
                    // that follow it (a stray one counts on its own).
                    let z = s.as_bytes();
                    let (mut i, mut n) = (0usize, 0i64);
                    while let Some(&c) = z.get(i) {
                        if c == 0 {
                            break;
                        }
                        i += 1;
                        n += 1;
                        if c >= 0x80 {
                            while z.get(i).is_some_and(|&b| b & 0xc0 == 0x80) {
                                i += 1;
                            }
                        }
                    }
                    Value::Integer(n)
                }
                // Numbers stringify without NULs or continuation bytes.
                other => Value::Integer(eval::to_text(other).chars().count() as i64),
            }
        }
        Fid::octet_length => {
            arity(lname, args, 1)?;
            // Number of bytes in the value's encoding (SQLite's `sqlite3_value_bytes`
            // — the full stored length, *not* NUL-truncated): blobs as-is, a
            // byte-backed text by its raw byte length (so a non-UTF-8 text counts
            // its bytes rather than collapsing through a lossy decode), everything
            // else as the UTF-8 length of its text representation.
            match &v[0] {
                Value::Null => Value::Null,
                Value::Blob(b) => Value::Integer(b.len() as i64),
                Value::Text(s) => Value::Integer(s.byte_len() as i64),
                other => Value::Integer(eval::to_text(other).len() as i64),
            }
        }
        Fid::glob => {
            // glob(pattern, text) is the function form of `text GLOB pattern`.
            arity(lname, args, 2)?;
            if v.iter().take(2).any(|x| matches!(x, Value::Null)) {
                Value::Null
            } else {
                let m = eval::glob_match_bytes(&eval::text_bytes(&v[0]), &eval::text_bytes(&v[1]));
                Value::Integer(m as i64)
            }
        }
        // regexpi(pattern, subject): the case-insensitive regexp() of
        // ext/misc/regexp.c (the pattern is compiled first, so a bad one errors
        // even with a NULL subject).
        Fid::regexpi => {
            arity(lname, args, 2)?;
            if matches!(v[0], Value::Null) {
                Value::Null
            } else {
                let re = crate::util::regex::compile(&eval::text_bytes(&v[0]), true)
                    .map_err(|e| Error::Error(String::from(e)))?;
                match &v[1] {
                    Value::Null => Value::Null,
                    s => Value::Integer(i64::from(re.is_match(&eval::text_bytes(s), true))),
                }
            }
        }
        Fid::regexp => {
            // regexp(pattern, subject) is the function form of `subject REGEXP
            // pattern` (the parser desugars `X REGEXP Y` to `regexp(Y, X)`, so the
            // pattern is the FIRST argument). Uses SQLite's own regex engine; an
            // invalid pattern raises the same error text sqlite reports.
            arity(lname, args, 2)?;
            if v.iter().take(2).any(|x| matches!(x, Value::Null)) {
                Value::Null
            } else {
                let matched = crate::util::regex::regexp_match(
                    &eval::text_bytes(&v[0]),
                    &eval::text_bytes(&v[1]),
                )
                .map_err(|e| Error::Error(String::from(e)))?;
                Value::Integer(matched as i64)
            }
        }
        Fid::lower => {
            arity(lname, args, 1)?;
            // Stock sqlite3's lower()/upper() fold ASCII A–Z/a–z only; the optional
            // `unicode` feature switches to full Unicode case-folding
            // (`CAFÉ` → `café`), like a sqlite3 built with the ICU extension.
            // `str::to_lowercase` provides it in core+alloc, so no dependency is
            // needed. Default (feature off) stays byte-for-byte stock-sqlite3.
            // A *non-UTF-8* text always folds byte-wise ASCII (its invalid bytes
            // preserved) — Unicode case-folding is undefined over invalid bytes, so
            // both feature modes match stock sqlite's byte-wise `tolower` there.
            case_map(&v[0], false)
        }
        Fid::upper => {
            arity(lname, args, 1)?;
            case_map(&v[0], true)
        }
        Fid::trim | Fid::ltrim | Fid::rtrim => {
            // SQLite's trim family takes 1 (string) or 2 (string, chars) arguments.
            if args.is_empty() || args.len() > 2 {
                return Err(wrong_arg_count(lname));
            }
            let (left, right) = match lname {
                "ltrim" => (true, false),
                "rtrim" => (false, true),
                _ => (true, true),
            };
            trim_fn(v, left, right)
        }
        Fid::soundex => {
            arity(lname, args, 1)?;
            // NULL/non-alpha input yields "?000" (SQLite does not propagate NULL).
            Value::Text(soundex(&c_text(&v[0])).into())
        }
        Fid::r#typeof => {
            arity(lname, args, 1)?;
            Value::Text(String::from(type_name(&v[0])).into())
        }
        Fid::nullif => {
            arity(lname, args, 2)?;
            // The comparison follows the standard binary-comparison collation
            // rule: an explicit `COLLATE` on either operand wins (left-preferred),
            // else a column's declared collation, else BINARY — so
            // `NULLIF('a','A' COLLATE NOCASE)` is NULL.
            if crate::value::cmp_values_coll_ref(&v[0], &v[1], &ctx.coll)
                == core::cmp::Ordering::Equal
            {
                Value::Null
            } else {
                v[0].clone()
            }
        }
        Fid::substr | Fid::substring => substr(v)?,
        Fid::instr => instr(v)?,
        Fid::replace => replace(v)?,
        Fid::round => round(v)?,
        Fid::min => scalar_min_max(v, true)?,
        Fid::max => scalar_min_max(v, false)?,
        Fid::hex => {
            arity(lname, args, 1)?;
            Value::Text(hex_encode(&v[0]).into())
        }
        // The `base64` extension: a BLOB is encoded to base64 text, TEXT is
        // decoded back to a BLOB; any other type (incl. NULL) is an error —
        // matching `ext/misc/base64.c`.
        Fid::base64 => {
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Blob(b) => Value::Text(crate::util::base64::encode(b).into()),
                Value::Text(t) => Value::Blob(crate::util::base64::decode(t.as_bytes())),
                _ => {
                    return Err(Error::Error(String::from(
                        "base64 accepts only blob or text",
                    )));
                }
            }
        }
        // The `base85` extension: BLOB → base85 text, TEXT → decoded BLOB; any
        // other type (incl. NULL) errors. The message ends with a period, unlike
        // base64 — matching `ext/misc/base85.c` verbatim.
        // is_base85(T): 1 when T holds only base85 numerals and whitespace
        // (up to a NUL), NULL for NULL, an error for any other type.
        Fid::is_base85 => {
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Null => Value::Null,
                Value::Text(t) => {
                    Value::Integer(i64::from(crate::util::base85::is_base85(t.as_bytes())))
                }
                _ => {
                    return Err(Error::Error(String::from(
                        "is_base85 accepts only text or NULL",
                    )));
                }
            }
        }
        Fid::base85 => {
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Blob(b) => Value::Text(crate::util::base85::encode(b).into()),
                Value::Text(t) => Value::Blob(crate::util::base85::decode(t.as_bytes())),
                _ => {
                    return Err(Error::Error(String::from(
                        "base85 accepts only blob or text.",
                    )));
                }
            }
        }
        // The `ieee754` extension: decompose/recompose a double into an exact
        // `mantissa · 2^exponent`, and convert doubles to/from their 8-byte blob.
        // An 8-byte BLOB argument to the 1-arg forms is reinterpreted as the
        // double; other/NULL arguments coerce via value_double/int64 (NULL → 0),
        // matching sqlite (so `ieee754(NULL)` is `'ieee754(0,-1075)'`).
        Fid::ieee754 => match args.len() {
            1 => {
                let (m, e) = crate::util::ieee754::parts(ieee754_double_arg(&v[0]));
                Value::Text(alloc::format!("ieee754({m},{e})").into())
            }
            2 => match crate::util::ieee754::compose(
                eval::to_int_value(&v[0]),
                eval::to_int_value(&v[1]),
            ) {
                Some(r) => Value::Real(r),
                None => Value::Null,
            },
            _ => return Err(wrong_arg_count(lname)),
        },
        Fid::ieee754_mantissa => {
            arity(lname, args, 1)?;
            Value::Integer(crate::util::ieee754::parts(ieee754_double_arg(&v[0])).0)
        }
        Fid::ieee754_exponent => {
            arity(lname, args, 1)?;
            Value::Integer(crate::util::ieee754::parts(ieee754_double_arg(&v[0])).1 as i64)
        }
        Fid::ieee754_to_blob => {
            arity(lname, args, 1)?;
            // Only an INTEGER or REAL argument converts; anything else is NULL.
            match &v[0] {
                Value::Integer(i) => Value::Blob(crate::util::ieee754::to_blob(*i as f64).to_vec()),
                Value::Real(r) => Value::Blob(crate::util::ieee754::to_blob(*r).to_vec()),
                _ => Value::Null,
            }
        }
        Fid::ieee754_inc => {
            arity(lname, args, 2)?;
            Value::Real(crate::util::ieee754::inc(
                real_arg(&v[0]).unwrap_or(0.0),
                eval::to_int_value(&v[1]),
            ))
        }
        // ieee754_to_int(R) / ieee754_from_int(I): reinterpret the 64 bits of
        // a REAL as an INTEGER and back; any other argument type gives NULL.
        Fid::ieee754_to_int => {
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Real(r) => Value::Integer(r.to_bits() as i64),
                _ => Value::Null,
            }
        }
        Fid::ieee754_from_int => {
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Integer(i) => Value::Real(f64::from_bits(*i as u64)),
                _ => Value::Null,
            }
        }
        Fid::ieee754_from_blob => {
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Blob(b) => match crate::util::ieee754::from_blob(b) {
                    Some(r) => Value::Real(r),
                    None => Value::Null,
                },
                _ => Value::Null,
            }
        }
        // sha1(X): SHA-1 of X's bytes as 40 characters of lower-case hex text
        // (`ext/misc/sha1.c` `sha1Func`); sha1b(X) is the 20-byte binary
        // digest. A BLOB hashes as-is; any other non-NULL type hashes its UTF-8
        // text rendering (sqlite's `value_text`); NULL yields NULL.
        Fid::sha1 | Fid::sha1b => {
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Null => Value::Null,
                other => {
                    let digest = crate::util::sha::sha1(&eval::text_bytes(other));
                    if lname == "sha1b" {
                        Value::Blob(digest.to_vec())
                    } else {
                        let mut hex = String::with_capacity(40);
                        for byte in digest {
                            hex.push(char::from(HEX_DIGITS[(byte >> 4) as usize]));
                            hex.push(char::from(HEX_DIGITS[(byte & 0x0f) as usize]));
                        }
                        Value::Text(hex.into())
                    }
                }
            }
        }
        // sha3(X[, size]): SHA3/Keccak digest of X's bytes, `size` in bits
        // (224/256/384/512, default 256). Byte handling matches sha1. Port of
        // `ext/misc/shathree.c` `sha3Func` — the size is validated before the
        // NULL short-circuit, so `sha3(NULL, 999)` still errors.
        Fid::sha3 => {
            if args.len() != 1 && args.len() != 2 {
                return Err(wrong_arg_count("sha3"));
            }
            let bits: u16 = if args.len() == 2 {
                match eval::to_int_value(&v[1]) {
                    224 => 224,
                    256 => 256,
                    384 => 384,
                    512 => 512,
                    _ => {
                        return Err(Error::Error(
                            "SHA3 size should be one of: 224 256 384 512".into(),
                        ));
                    }
                }
            } else {
                256
            };
            match &v[0] {
                Value::Null => Value::Null,
                other => Value::Blob(crate::util::sha::sha3(&eval::text_bytes(other), bits)),
            }
        }
        Fid::char => char_fn(v),
        Fid::unicode => {
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Null => Value::Null,
                // A byte-backed text may not be valid UTF-8; decode its first
                // character with SQLite's own lenient reader rather than a lossy
                // `to_text` (which would drop the whole string and wrongly return
                // NULL). A leading NUL still truncates the C string to empty → NULL.
                Value::Text(s) => {
                    let bytes = s.as_bytes();
                    match bytes.first() {
                        None | Some(0) => Value::Null,
                        Some(_) => Value::Integer(i64::from(utf8_read_first(bytes))),
                    }
                }
                other => {
                    // SQLite reads the argument as a NUL-terminated C string
                    // (`sqlite3_value_text`), so an embedded NUL truncates it —
                    // `unicode(char(0))` / `unicode(char(0)||'A')` see an empty
                    // string and return NULL, not codepoint 0.
                    let text = eval::to_text(other);
                    text.split('\0')
                        .next()
                        .unwrap_or("")
                        .chars()
                        .next()
                        .map(|c| Value::Integer(c as i64))
                        .unwrap_or(Value::Null)
                }
            }
        }
        // `if` is SQLite's alias for `iif`. The parser keeps the call a
        // function; the code generator codes it inline (`INLINEFUNC_iif`,
        // short-circuiting like a CASE), so this arm only serves calls
        // evaluated outside generated code. It has the same semantics:
        // `(when, then)` pairs with an optional trailing ELSE.
        Fid::iif | Fid::r#if => {
            if args.len() < 2 {
                return Err(wrong_arg_count(lname));
            }
            let n = v.len();
            let mut out = if n % 2 == 1 {
                v[n - 1].clone()
            } else {
                Value::Null
            };
            let mut i = 0;
            while i + 1 < n {
                if eval::truth(&v[i]) == Some(true) {
                    out = v[i + 1].clone();
                    break;
                }
                i += 2;
            }
            out
        }
        // The SQLite release graphitesql tracks and writes into new file headers
        // (`SQLITE_VERSION_NUMBER` 3_055_000 = 3.55.0).
        Fid::sqlite_version => {
            arity(lname, args, 0)?;
            Value::Text(crate::TARGET_SQLITE_VERSION.into())
        }
        // Independent reimplementation: this is graphitesql's own identifier in
        // SQLite's `YYYY-MM-DD HH:MM:SS <hash>` shape, not a C build's id.
        Fid::sqlite_source_id => {
            arity(lname, args, 0)?;
            Value::Text(crate::TARGET_SQLITE_SOURCE_ID.into())
        }
        // `sqlite_compileoption_used(X)` — 1 if X names one of graphite's
        // compile-time options, else 0. Faithful port of `compileoptionusedFunc`
        // / `sqlite3_compileoption_used`: the `SQLITE_` prefix on X is optional,
        // the match is case-insensitive, and X must span a whole option (the
        // char after the match must not be an identifier char, so `X=value`
        // suffixes still match on `X`). A NULL argument yields NULL (sqlite's
        // wrapper leaves the result unset — a NULL — when `sqlite3_value_text`
        // returns 0).
        Fid::sqlite_compileoption_used => {
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Null => Value::Null,
                other => {
                    let name = eval::to_text(other);
                    Value::Integer(compileoption_used(&name) as i64)
                }
            }
        }
        // `sqlite_compileoption_get(N)` — the Nth compile-time option string
        // (0-indexed, in graphite's own order) or NULL when N is out of range.
        // Port of `compileoptiongetFunc` / `sqlite3_compileoption_get`; N is read
        // as an integer (NULL → 0).
        Fid::sqlite_compileoption_get => {
            arity(lname, args, 1)?;
            let n = eval::to_int_value(&v[0]);
            let opts = crate::connection::compile_option_names();
            if n >= 0 && (n as usize) < opts.len() {
                Value::Text(opts[n as usize].into())
            } else {
                Value::Null
            }
        }
        Fid::zeroblob => {
            arity(lname, args, 1)?;
            // SQLite reads the length via `sqlite3_value_int64`, which maps NULL to
            // 0 — so `zeroblob(NULL)` is an empty blob, not NULL.
            let n = eval::to_int_value(&v[0]).max(0) as usize;
            if n > MAX_BLOB_LEN {
                return Err(Error::Error("string or blob too big".into()));
            }
            Value::Blob(alloc::vec![0u8; n])
        }
        Fid::quote => {
            arity(lname, args, 1)?;
            match &v[0] {
                // A byte-backed text may not be valid UTF-8; render the literal
                // over its raw bytes so `quote(x'ff'||x'fe')` round-trips exactly
                // rather than passing through a lossy `String`. Matches SQLite: the
                // text is read as a NUL-terminated C string (an embedded NUL
                // truncates the literal) and embedded single quotes are doubled.
                Value::Text(s) => {
                    let bytes = s.as_bytes();
                    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
                    let mut out = alloc::vec::Vec::with_capacity(end + 2);
                    out.push(b'\'');
                    for &b in &bytes[..end] {
                        if b == b'\'' {
                            out.push(b'\'');
                        }
                        out.push(b);
                    }
                    out.push(b'\'');
                    Value::Text(crate::value::Text::from_bytes(out))
                }
                other => Value::Text(quote_value(other).into()),
            }
        }
        Fid::unistr => {
            // Decode `\uXXXX` / `\UXXXXXXXX` / `\\` escapes in the argument's
            // text. NULL passes through; any other escape errors, as in SQLite.
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Null => Value::Null,
                other => {
                    let z = eval::to_text(other);
                    Value::Text(crate::value::Text::from_bytes(unistr_decode(z.as_bytes())?))
                }
            }
        }
        Fid::unistr_quote => {
            // Like quote(), except a text value containing a control character
            // (< U+0020) is rendered as `unistr('…')` with those characters
            // escaped `\uXXXX`. Non-text values match quote() exactly.
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Text(s) if s.chars().any(|c| (c as u32) < 0x20) => {
                    Value::Text(unistr_quote_text(s).into())
                }
                other => Value::Text(quote_value(other).into()),
            }
        }
        Fid::subtype => {
            // The value's subtype. graphite has no runtime subtype field, but the
            // only subtype SQLite exposes here is the JSON subtype (74), which we
            // decide from the argument's source expression (`carries_json_subtype`,
            // the same rule the JSON constructors use). Ordinary values → 0.
            arity(lname, args, 1)?;
            let is_json = ctx.json_arg(0);
            Value::Integer(if is_json { 74 } else { 0 })
        }
        Fid::sign => {
            arity(lname, args, 1)?;
            // Numeric (or losslessly-numeric text) only; otherwise NULL.
            let num = match &v[0] {
                Value::Integer(i) => Some(*i as f64),
                Value::Real(r) => Some(*r),
                Value::Text(s) => eval::parse_decimal_f64(s.trim()),
                _ => None,
            };
            match num {
                Some(r) if r > 0.0 => Value::Integer(1),
                Some(r) if r < 0.0 => Value::Integer(-1),
                Some(_) => Value::Integer(0),
                None => Value::Null,
            }
        }
        Fid::concat => {
            // SQLite 3.44+: concatenate all args, treating NULL as empty.
            // At least one argument is required. Concatenate the raw text bytes
            // (like the `||` operator) so a non-UTF-8 argument is preserved.
            if v.is_empty() {
                return Err(wrong_arg_count("concat"));
            }
            let mut out: Vec<u8> = Vec::new();
            for x in v {
                if !matches!(x, Value::Null) {
                    out.extend_from_slice(&eval::text_bytes(x));
                }
            }
            Value::Text(crate::value::Text::from_bytes(out))
        }
        Fid::concat_ws => {
            // A separator plus at least one value argument are required. Join the
            // non-NULL arguments' raw text bytes with the separator's bytes, so a
            // non-UTF-8 separator or value is preserved.
            if v.len() < 2 {
                return Err(wrong_arg_count("concat_ws"));
            }
            if matches!(v[0], Value::Null) {
                Value::Null
            } else {
                let sep = eval::text_bytes(&v[0]);
                let mut out: Vec<u8> = Vec::new();
                let mut first = true;
                for x in &v[1..] {
                    if matches!(x, Value::Null) {
                        continue;
                    }
                    if !first {
                        out.extend_from_slice(&sep);
                    }
                    out.extend_from_slice(&eval::text_bytes(x));
                    first = false;
                }
                Value::Text(crate::value::Text::from_bytes(out))
            }
        }
        Fid::like => {
            // like(pattern, text[, escape]) — the function form of `text LIKE
            // pattern`. NULL operand → NULL.
            if v.len() < 2 || v.len() > 3 {
                return Err(wrong_arg_count("like"));
            }
            // likeFunc: the escape is checked first — a NULL one yields
            // NULL, and one that is not exactly one character is an error
            // ("ESCAPE expression must be a single character"), whatever
            // the pattern and text — then a NULL pattern or text yields
            // NULL.
            let escape = match v.get(2) {
                Some(Value::Null) => return Ok(Value::Null),
                Some(e) => {
                    let s = eval::to_text(e);
                    let mut it = s.chars();
                    match (it.next(), it.next()) {
                        (Some(c), None) => Some(c),
                        _ => {
                            return Err(Error::Error(
                                "ESCAPE expression must be a single character".into(),
                            ));
                        }
                    }
                }
                None => None,
            };
            if v[..2].iter().any(|x| matches!(x, Value::Null)) {
                Value::Null
            } else {
                let m = eval::like_match_escape_bytes(
                    &eval::text_bytes(&v[0]),
                    &eval::text_bytes(&v[1]),
                    escape,
                    ctx.host.is_some_and(|s| s.case_sensitive_like()),
                );
                Value::Integer(m as i64)
            }
        }
        // Optimizer hints that are no-ops at the value level (return the operand).
        Fid::likely | Fid::unlikely => {
            arity(lname, args, 1)?;
            v[0].clone()
        }
        Fid::likelihood => {
            arity(lname, args, 2)?;
            // (The probability, a literal, is checked when the call is
            // resolved: `exprProbability`.)
            v[0].clone()
        }
        Fid::unhex => {
            if v.is_empty() || v.len() > 2 {
                return Err(wrong_arg_count("unhex"));
            }
            // A NULL hex string or NULL ignore-set both yield NULL.
            let ignore = match v.get(1) {
                Some(Value::Null) => return Ok(Value::Null),
                // The ignore set is itself coerced as a C string (NUL-terminated).
                Some(set) => Some(c_text(set)),
                None => None,
            };
            match &v[0] {
                Value::Null => Value::Null,
                // The hex input is read as a NUL-terminated C string, matching
                // SQLite's `unhexFunc` (`sqlite3_value_text`).
                other => match unhex(&c_text(other), ignore.as_deref()) {
                    Some(b) => Value::Blob(b),
                    None => Value::Null,
                },
            }
        }
        // Math functions (SQLite's `-DSQLITE_ENABLE_MATH_FUNCTIONS` set; the CLI
        // ships with these enabled). Each coerces its argument(s) to a real and
        // returns NULL when an argument is NULL or the result is not finite,
        // matching SQLite.
        Fid::pi => {
            arity(lname, args, 0)?;
            Value::Real(crate::util::float::PI)
        }
        Fid::ceil | Fid::ceiling => math_round_to_int(lname, v, crate::util::float::ceil)?,
        Fid::floor => math_round_to_int(lname, v, crate::util::float::floor)?,
        Fid::trunc => math_round_to_int(lname, v, crate::util::float::trunc)?,
        Fid::sqrt => math1(lname, v, crate::util::float::sqrt)?,
        Fid::exp => math1(lname, v, crate::util::float::exp)?,
        Fid::ln => math1(lname, v, crate::util::float::ln)?,
        Fid::log2 => math1(lname, v, crate::util::float::log2)?,
        Fid::sin => math1(lname, v, crate::util::float::sin)?,
        Fid::cos => math1(lname, v, crate::util::float::cos)?,
        Fid::tan => math1(lname, v, crate::util::float::tan)?,
        Fid::asin => math1(lname, v, crate::util::float::asin)?,
        Fid::acos => math1(lname, v, crate::util::float::acos)?,
        Fid::atan => math1(lname, v, crate::util::float::atan)?,
        Fid::sinh => math1(lname, v, crate::util::float::sinh)?,
        Fid::cosh => math1(lname, v, crate::util::float::cosh)?,
        Fid::tanh => math1(lname, v, crate::util::float::tanh)?,
        Fid::asinh => math1(lname, v, crate::util::float::asinh)?,
        Fid::acosh => math1(lname, v, crate::util::float::acosh)?,
        Fid::atanh => math1(lname, v, crate::util::float::atanh)?,
        Fid::degrees => math1(lname, v, crate::util::float::degrees)?,
        Fid::radians => math1(lname, v, crate::util::float::radians)?,
        // `log(X)` is base-10; `log(B, X)` is base B. `log10` is base-10.
        Fid::log10 => math1(lname, v, crate::util::float::log10)?,
        Fid::log => {
            if v.len() == 1 {
                math_finite(real_arg(&v[0]).map(crate::util::float::log10))
            } else {
                arity(lname, args, 2)?;
                match (real_arg(&v[0]), real_arg(&v[1])) {
                    // `log(B, X)` is NULL unless `B > 0`, `B != 1`, and `X > 0`
                    // (SQLite). A base of 1 makes `ln(B) == 0`, which the bare
                    // division would turn into ±Inf instead of NULL, so guard it.
                    (Some(1.0), Some(_)) => Value::Null,
                    (Some(b), Some(x)) => {
                        math_finite(Some(crate::util::float::ln(x) / crate::util::float::ln(b)))
                    }
                    _ => Value::Null,
                }
            }
        }
        Fid::pow | Fid::power => {
            arity(lname, args, 2)?;
            match (real_arg(&v[0]), real_arg(&v[1])) {
                (Some(b), Some(e)) => math_finite(Some(crate::util::float::pow(b, e))),
                _ => Value::Null,
            }
        }
        Fid::atan2 => {
            arity(lname, args, 2)?;
            match (real_arg(&v[0]), real_arg(&v[1])) {
                (Some(y), Some(x)) => math_finite(Some(crate::util::float::atan2(y, x))),
                _ => Value::Null,
            }
        }
        Fid::r#mod => {
            arity(lname, args, 2)?;
            match (real_arg(&v[0]), real_arg(&v[1])) {
                (Some(x), Some(y)) => math_finite(Some(crate::util::float::fmod(x, y))),
                _ => Value::Null,
            }
        }
        // JSON functions (see `super::json`).
        Fid::json => {
            arity(lname, args, 1)?;
            match json_root(&v[0])? {
                None => Value::Null,
                Some(j) => json::text_out(j.serialize()),
            }
        }
        // `jsonb(X)` — the JSONB (binary) form of `json(X)`: parse the JSON/JSON5
        // text (or pass a JSONB blob through) and return its JSONB encoding.
        Fid::jsonb => {
            arity(lname, args, 1)?;
            match json_root(&v[0])? {
                None => Value::Null,
                Some(j) => Value::Blob(j.to_jsonb()),
            }
        }
        Fid::json_valid => {
            if v.is_empty() || v.len() > 2 {
                return Err(Error::Error(
                    "wrong number of arguments to function json_valid()".into(),
                ));
            }
            // The optional flags select which well-formedness checks count, and
            // must be 1..=15 (sqlite errors otherwise): 0x01 = strict RFC-8259
            // JSON text, 0x02 = JSON5 text, 0x04 = a BLOB that looks like JSONB,
            // 0x08 = a BLOB that is fully-valid JSONB. The 1-argument form is 0x01
            // (strict JSON only) — JSON5 acceptance needs the explicit flag.
            let flags = match v.get(1) {
                None => 1,
                Some(f) => {
                    let n = eval::to_int_value(f);
                    if !(1..=15).contains(&n) {
                        return Err(Error::Error(
                            "FLAGS parameter to json_valid() must be between 1 and 15".into(),
                        ));
                    }
                    n
                }
            };
            match &v[0] {
                Value::Null => Value::Null,
                // A BLOB is only ever judged against the JSONB flag bits; text bits
                // do not apply (and vice versa for a text value).
                // `jsonArgIsJsonb`: 0x04 accepts it as is, 0x08 after
                // jsonbValidityCheck; the text flags do not apply.
                Value::Blob(b) if json::jsonb_arg_is_jsonb(b) => Value::Integer(
                    (flags & 0x04 != 0
                        || (flags & 0x08 != 0 && json::jsonb_validity_check(b, 0, b.len(), 1) == 0))
                        as i64,
                ),
                // Not JSONB: the blob is read as JSON text (the legacy
                // behavior SQLite keeps, tag-20240123-a).
                Value::Blob(b) => {
                    let text = json::text_in(b);
                    let ok = (flags & 0x01 != 0 && json::is_strict_json(&text))
                        || (flags & 0x02 != 0 && json::parse(&text).is_some());
                    Value::Integer(ok as i64)
                }
                other => {
                    let text = json::jtext(other);
                    let ok = (flags & 0x01 != 0 && json::is_strict_json(&text))
                        || (flags & 0x02 != 0 && json::parse(&text).is_some());
                    Value::Integer(ok as i64)
                }
            }
        }
        // `json_error_position(X)` — the 1-based byte position of the first JSON
        // syntax error in X, or 0 when X is well-formed JSON. NULL yields NULL,
        // matching sqlite3.
        Fid::json_error_position => {
            arity(lname, args, 1)?;
            match &v[0] {
                Value::Null => Value::Null,
                Value::Blob(b) if json::jsonb_arg_is_jsonb(b) => {
                    Value::Integer(json::jsonb_validity_check(b, 0, b.len(), 1) as i64)
                }
                other => {
                    let text = json::jtext(other);
                    let pos = match json::parse_with_error_position(&text) {
                        Ok(_) => 0,
                        // The byte offset as a character offset: the bytes
                        // before it that are no UTF-8 continuation byte.
                        Err(off) => {
                            let head = json::text_bytes(text.get(..off).unwrap_or(&text));
                            head.iter().filter(|&&b| b & 0xc0 != 0x80).count() as i64 + 1
                        }
                    };
                    Value::Integer(pos)
                }
            }
        }
        // `json_pretty(X [, indent])` — reformat with indentation (default 4
        // spaces). Empty arrays/objects and scalars stay compact, like SQLite.
        Fid::json_pretty => {
            if v.is_empty() || v.len() > 2 {
                return Err(wrong_arg_count("json_pretty"));
            }
            match &v[0] {
                Value::Null => Value::Null,
                other => {
                    let indent = match v.get(1) {
                        Some(Value::Null) | None => alloc::string::String::from("    "),
                        Some(iv) => json::jtext(iv),
                    };
                    let _ = other;
                    match json_root(&v[0])? {
                        None => Value::Null,
                        Some(j) => json::text_out(j.pretty(&indent)),
                    }
                }
            }
        }
        Fid::json_quote => {
            arity(lname, args, 1)?;
            // A BLOB that decodes as JSONB renders as its JSON text (so
            // `json_quote(x'01')` → `true`, `json_quote(jsonb('[1,2]'))` →
            // `[1,2]`); any other BLOB is rejected. graphite has no value
            // subtypes, so it falls back to "does it parse as JSONB", matching
            // sqlite.
            let j = match &v[0] {
                Value::Blob(b) => json::jsonb_might_be_binary(b)
                    .then(|| json::Json::from_jsonb(b))
                    .flatten()
                    .ok_or_else(|| Error::Error("JSON cannot hold BLOB values".into()))?,
                other => json::value_to_json(other),
            };
            json::text_out(j.quote())
        }
        Fid::json_type => {
            if v.is_empty() || v.len() > 2 {
                return Err(wrong_arg_count("json_type"));
            }
            match json_root(&v[0])? {
                None => Value::Null,
                Some(root) => {
                    let target = if v.len() == 2 {
                        check_path(&v[1])?;
                        json::navigate(&root, &json::jtext(&v[1]))
                    } else {
                        Some(&root)
                    };
                    match target {
                        Some(j) => Value::Text(String::from(j.type_name()).into()),
                        None => Value::Null,
                    }
                }
            }
        }
        Fid::json_array_length => {
            if v.is_empty() || v.len() > 2 {
                return Err(wrong_arg_count("json_array_length"));
            }
            match json_root(&v[0])? {
                None => Value::Null,
                Some(root) => {
                    let target = if v.len() == 2 {
                        check_path(&v[1])?;
                        json::navigate(&root, &json::jtext(&v[1]))
                    } else {
                        Some(&root)
                    };
                    match target {
                        Some(json::Json::Array(items)) => Value::Integer(items.len() as i64),
                        Some(_) => Value::Integer(0),
                        None => Value::Null,
                    }
                }
            }
        }
        Fid::json_extract | Fid::jsonb_extract => {
            // SQLite's json_extract is variadic: with fewer than two arguments
            // it returns NULL without even parsing the document (so an invalid
            // or absent first argument is NOT an error here).
            if v.len() < 2 {
                return Ok(Value::Null);
            }
            match json_root(&v[0])? {
                None => Value::Null,
                Some(root) => json_extract(&root, &v[1..], lname.starts_with("jsonb"))?,
            }
        }
        Fid::json_array | Fid::jsonb_array => {
            let mut items = Vec::with_capacity(v.len());
            for (i, val) in v.iter().enumerate() {
                items.push(json_value_arg(val, ctx.json_arg(i))?);
            }
            json_doc_result(lname, &json::Json::Array(items))
        }
        Fid::json_object | Fid::jsonb_object => {
            if !v.len().is_multiple_of(2) {
                return Err(Error::Error(
                    "json_object() requires an even number of arguments".into(),
                ));
            }
            let mut members = Vec::with_capacity(v.len() / 2);
            // A value JSON cannot hold records its error and the loop goes
            // on: a later label that is not TEXT replaces it.
            let mut value_err = None;
            for pair in v.chunks(2).enumerate() {
                let (i, kv) = pair;
                // SQLite requires object labels to be TEXT (a NULL, numeric, or
                // BLOB key is an error), and rejects BLOB values.
                let Value::Text(key) = &kv[0] else {
                    return Err(Error::Error("json_object() labels must be TEXT".into()));
                };
                match json_value_arg(&kv[1], ctx.json_arg(2 * i + 1)) {
                    // A key built from a SQL TEXT arg carries no escape provenance.
                    Ok(val) => {
                        members.push((json::text_in(key.as_bytes()).into_owned(), None, val))
                    }
                    Err(e) => {
                        value_err.get_or_insert(e);
                    }
                }
            }
            if let Some(e) = value_err {
                return Err(e);
            }
            json_doc_result(lname, &json::Json::Object(members))
        }
        Fid::json_set
        | Fid::json_insert
        | Fid::json_replace
        | Fid::jsonb_set
        | Fid::jsonb_insert
        | Fid::jsonb_replace => {
            // sqlite: zero args → NULL; an even arg count is a hard error (the
            // message always names the text-output `json_*` form, even for the
            // `jsonb_*` blob variants); an odd count is the document followed by
            // zero or more (path, value) pairs (a bare document is a no-op).
            if v.is_empty() {
                return Ok(Value::Null);
            }
            if v.len().is_multiple_of(2) {
                let report = lname
                    .strip_prefix("jsonb_")
                    .map_or_else(|| String::from(lname), |rest| alloc::format!("json_{rest}"));
                return Err(Error::Error(alloc::format!(
                    "{report}() needs an odd number of arguments"
                )));
            }
            let mode = if lname.ends_with("set") {
                json::SetMode::Set
            } else if lname.ends_with("insert") {
                json::SetMode::Insert
            } else {
                json::SetMode::Replace
            };
            match json_root(&v[0])? {
                None => Value::Null,
                Some(mut root) => {
                    let mut i = 1;
                    while i + 1 < v.len() {
                        check_path(&v[i])?;
                        let path = json::jtext(&v[i]);
                        let val = json_edit_value_arg(&v[i + 1], ctx.json_arg(i + 1))?;
                        json::set_path(&mut root, &path, val, mode);
                        i += 2;
                    }
                    json_doc_result(lname, &root)
                }
            }
        }
        Fid::json_array_insert | Fid::jsonb_array_insert => {
            if v.is_empty() {
                return Ok(Value::Null);
            }
            if v.len().is_multiple_of(2) {
                return Err(Error::Error(
                    "json_array_insert() needs an odd number of arguments".into(),
                ));
            }
            match json_root(&v[0])? {
                None => Value::Null,
                Some(mut root) => {
                    let mut i = 1;
                    while i + 1 < v.len() {
                        if !matches!(v[i], Value::Null) {
                            let path = json::jtext(&v[i]);
                            let val = json_edit_value_arg(&v[i + 1], ctx.json_arg(i + 1))?;
                            if let Err(e) = json::array_insert_path(&mut root, &path, val) {
                                return Err(Error::Error(match e {
                                    json::ArrayInsertError::NotArray => {
                                        alloc::format!(
                                            "not an array element: {}",
                                            json::path_q(&path)
                                        )
                                    }
                                    json::ArrayInsertError::BadPath => {
                                        alloc::format!("bad JSON path: {}", json::path_q(&path))
                                    }
                                }));
                            }
                        }
                        i += 2;
                    }
                    json_doc_result(lname, &root)
                }
            }
        }
        Fid::json_remove | Fid::jsonb_remove => {
            if v.is_empty() {
                return Err(Error::Error("json_remove() requires a document".into()));
            }
            match json_root(&v[0])? {
                None => Value::Null,
                Some(mut root) => {
                    let mut removed = Value::Text(String::new().into());
                    for p in &v[1..] {
                        // A NULL path collapses the whole call to NULL (scanning
                        // left to right, so a malformed path *before* it still
                        // errors via check_path first), discarding any removals
                        // already applied — matching sqlite's json_remove.
                        if matches!(p, Value::Null) {
                            removed = Value::Null;
                            break;
                        }
                        check_path(p)?;
                        // Removing the whole document (`$`) yields SQL NULL.
                        if matches!(p, Value::Text(s) if s == "$") {
                            removed = Value::Null;
                            continue;
                        }
                        json::remove_path(&mut root, &json::jtext(p));
                    }
                    if matches!(removed, Value::Null) {
                        Value::Null
                    } else {
                        json_doc_result(lname, &root)
                    }
                }
            }
        }
        Fid::json_patch | Fid::jsonb_patch => {
            arity(lname, args, 2)?;
            match (json_root(&v[0])?, json_root(&v[1])?) {
                (Some(mut root), Some(patch)) => {
                    json::merge_patch(&mut root, &patch);
                    json_doc_result(lname, &root)
                }
                _ => Value::Null,
            }
        }
        // Arbitrary-precision decimal arithmetic (SQLite's `decimal` extension).
        // `decimal(X [, N])` / `decimal_exp(X [, N])`: an optional N rounds to
        // N significant digits (`decimal_round`); `decimal_exp` also keeps at
        // least N digits in its scientific rendering.
        Fid::decimal | Fid::decimal_exp => {
            if v.is_empty() || v.len() > 2 {
                return Err(wrong_arg_count(lname));
            }
            let mut d = decimal_from_value(&v[0]);
            let mut n = 0i64;
            if v.len() == 2 {
                n = decimal_safe_int(&v[1])?;
                if let Some(d) = d.as_mut() {
                    d.round(n);
                }
            }
            match d {
                Some(d) if lname == "decimal_exp" => Value::Text(d.to_sci_string_n(n).into()),
                Some(d) => Value::Text(d.to_decimal_string().into()),
                None => Value::Null,
            }
        }
        Fid::decimal_pow2 => {
            arity(lname, args, 1)?;
            // `decimal_pow2(N)` acts only on an INTEGER argument; any other
            // storage class (text/real/blob/NULL) leaves the result unset → NULL.
            // N must fit in 32 bits (`decimalSafeInt`), and `|N| > 20000` yields
            // NULL (`decimalPow2` fails, so no result is set).
            match &v[0] {
                Value::Integer(_) => {
                    let n = decimal_safe_int(&v[0])?;
                    match crate::util::decimal::Decimal::pow2(n) {
                        Some(d) => Value::Text(d.to_sci_string().into()),
                        None => Value::Null,
                    }
                }
                _ => Value::Null,
            }
        }
        Fid::decimal_add | Fid::decimal_sub => {
            arity(lname, args, 2)?;
            // `decimal_new(_, bTextOnly=1)`: every input is interpreted as text,
            // so `NULL` yields no Decimal object at all. SQLite's add/sub then
            // hit `decimal_result(NULL)`, which reports an out-of-memory error
            // rather than propagating NULL — replicate that exactly.
            match (decimal_text(&v[0]), decimal_text(&v[1])) {
                (Some(mut a), Some(b)) => {
                    if lname == "decimal_sub" {
                        a.sub(b);
                    } else {
                        a.add(b);
                    }
                    Value::Text(a.to_decimal_string().into())
                }
                // A NULL operand yields no Decimal, so no result is set: NULL.
                _ => Value::Null,
            }
        }
        Fid::decimal_mul => {
            arity(lname, args, 2)?;
            match (decimal_text(&v[0]), decimal_text(&v[1])) {
                (Some(mut a), Some(b)) => {
                    a.mul(&b);
                    Value::Text(a.to_decimal_string().into())
                }
                _ => Value::Null,
            }
        }
        Fid::decimal_cmp => {
            arity(lname, args, 2)?;
            match (decimal_text(&v[0]), decimal_text(&v[1])) {
                (Some(a), Some(b)) => Value::Integer(a.compare(&b) as i64),
                _ => Value::Null,
            }
        }
        // Date/time functions (see `super::datetime`).
        Fid::date => datetime::date(v),
        Fid::time => datetime::time(v),
        Fid::datetime => datetime::datetime(v),
        // `CURRENT_DATE` / `CURRENT_TIME` / `CURRENT_TIMESTAMP`
        // (`ctimeFunc` & co.: the date functions on 'now').
        Fid::current_date | Fid::current_time | Fid::current_timestamp => {
            arity(lname, args, 0)?;
            let now = [Value::Text("now".into())];
            match lname {
                "current_date" => datetime::date(&now),
                "current_time" => datetime::time(&now),
                _ => datetime::datetime(&now),
            }
        }
        Fid::julianday => datetime::julianday(v),
        Fid::unixepoch => datetime::unixepoch(v),
        Fid::strftime => datetime::strftime(v),
        Fid::timediff => {
            arity(lname, args, 2)?;
            datetime::timediff(&v[0], &v[1])
        }
        Fid::geopoly_json => {
            arity(lname, args, 1)?;
            match crate::geopoly::parse_value(&v[0]) {
                Some(p) => Value::Text(p.to_json().into()),
                None => Value::Null,
            }
        }
        Fid::geopoly_blob => {
            arity(lname, args, 1)?;
            match crate::geopoly::parse_value(&v[0]) {
                Some(p) => Value::Blob(p.to_blob()),
                None => Value::Null,
            }
        }
        Fid::geopoly_area => {
            arity(lname, args, 1)?;
            match crate::geopoly::parse_value(&v[0]) {
                Some(p) => Value::Real(p.area()),
                None => Value::Null,
            }
        }
        Fid::geopoly_bbox => {
            arity(lname, args, 1)?;
            match crate::geopoly::parse_value(&v[0]) {
                Some(p) => Value::Blob(p.bbox().to_blob()),
                None => Value::Null,
            }
        }
        Fid::geopoly_ccw => {
            arity(lname, args, 1)?;
            match crate::geopoly::parse_value(&v[0]) {
                Some(p) => Value::Blob(p.ccw().to_blob()),
                None => Value::Null,
            }
        }
        Fid::geopoly_regular => {
            arity(lname, args, 4)?;
            // A NULL argument yields NULL (SQLite's `sqlite3_value_double`/`int`
            // treat NULL as 0, but n<3 or r<=0 then returns NULL anyway; an
            // explicit NULL check keeps the common cases NULL-clean).
            if v.iter().any(|x| matches!(x, Value::Null)) {
                Value::Null
            } else {
                let cx = eval::to_f64(&v[0]);
                let cy = eval::to_f64(&v[1]);
                let r = eval::to_f64(&v[2]);
                let n = eval::to_int_value(&v[3]);
                match crate::geopoly::regular(cx, cy, r, n) {
                    Some(p) => Value::Blob(p.to_blob()),
                    None => Value::Null,
                }
            }
        }
        Fid::geopoly_contains_point => {
            arity(lname, args, 3)?;
            match crate::geopoly::parse_value(&v[0]) {
                Some(p) => {
                    Value::Integer(p.contains_point(eval::to_f64(&v[1]), eval::to_f64(&v[2])))
                }
                None => Value::Null,
            }
        }
        Fid::geopoly_overlap => {
            arity(lname, args, 2)?;
            match (
                crate::geopoly::parse_value(&v[0]),
                crate::geopoly::parse_value(&v[1]),
            ) {
                (Some(p1), Some(p2)) => Value::Integer(crate::geopoly::overlap(&p1, &p2)),
                _ => Value::Null,
            }
        }
        Fid::geopoly_within => {
            arity(lname, args, 2)?;
            match (
                crate::geopoly::parse_value(&v[0]),
                crate::geopoly::parse_value(&v[1]),
            ) {
                (Some(p1), Some(p2)) => Value::Integer(crate::geopoly::within(&p1, &p2)),
                _ => Value::Null,
            }
        }
        Fid::geopoly_svg => {
            // geopoly_svg(X, ...) is variadic. With no arguments SQLite's
            // implementation simply returns NULL (`if(argc<1) return;`) rather
            // than raising an arity error.
            if args.is_empty() {
                return Ok(Value::Null);
            }
            match crate::geopoly::parse_value(&v[0]) {
                Some(p) => {
                    let extra: Vec<Option<String>> = v[1..]
                        .iter()
                        .map(|x| match x {
                            Value::Null => None,
                            other => Some(eval::to_text(other)),
                        })
                        .collect();
                    Value::Text(p.to_svg(&extra).into())
                }
                None => Value::Null,
            }
        }
        Fid::geopoly_xform => {
            arity(lname, args, 7)?;
            match crate::geopoly::parse_value(&v[0]) {
                Some(p) => Value::Blob(
                    p.xform(
                        eval::to_f64(&v[1]),
                        eval::to_f64(&v[2]),
                        eval::to_f64(&v[3]),
                        eval::to_f64(&v[4]),
                        eval::to_f64(&v[5]),
                        eval::to_f64(&v[6]),
                    )
                    .to_blob(),
                ),
                None => Value::Null,
            }
        }
        Fid::printf | Fid::format => datetime::printf_checked(v)
            .map_err(|_| Error::Error("string or blob too big".into()))?,
        _ => {
            // A user-defined function registered via `register_function`. Builtins
            // above take precedence; this fires only for an otherwise-unknown name.
            if let Some(result) = ctx.host.and_then(|s| s.call_udf(lname, v)) {
                return result;
            }
            // A built-in window/ranking function used outside an `OVER` clause is
            // "misuse of window function NAME()" in SQLite, not "no such function".
            if is_window_function_name(lname) {
                return Err(Error::Error(alloc::format!(
                    "misuse of window function {lname}()"
                )));
            }
            // `RAISE(...)` parses into a canonical `raise(...)` call. A real
            // trigger program intercepts it before evaluation (see `fire_raise`);
            // reaching scalar dispatch means it was used outside a trigger, which
            // SQLite rejects with this dedicated message rather than "no such
            // function".
            if lname == "raise" {
                return Err(Error::Error(alloc::string::String::from(
                    "RAISE() may only be used within a trigger-program",
                )));
            }
            return Err(Error::Error(alloc::format!("no such function: {lname}")));
        }
    })
}

/// Render a value as a SQL literal, like SQLite's `quote()`.
fn quote_value(v: &Value) -> String {
    match v {
        Value::Null => String::from("NULL"),
        Value::Integer(i) => alloc::format!("{i}"),
        // `quote()` renders an infinity as `±9.0e+999` (unlike plain text output,
        // which prints `Inf`).
        Value::Real(r) if !r.is_finite() => {
            String::from(if *r < 0.0 { "-9.0e+999" } else { "9.0e+999" })
        }
        // `quote()` renders a finite real at round-trip precision (`%!0.15g`,
        // falling back to `%!0.20e`), unlike the 15-significant-digit column
        // rendering `format_real` produces — so a dumped real reparses exactly.
        Value::Real(r) => crate::util::fpdecode::quote_real(*r),
        Value::Text(s) => {
            // SQLite's `quote()` reads the text through `sqlite3_value_text`, a
            // NUL-terminated C string, so an embedded NUL truncates the rendered
            // literal (the stored value keeps its full bytes). Match that.
            let s = s.split('\0').next().unwrap_or("");
            alloc::format!("'{}'", s.replace('\'', "''"))
        }
        Value::Blob(b) => {
            // SQLite renders blob literals as `X'ABCD'` — uppercase `X` and
            // uppercase hex digits.
            let mut s = String::from("X'");
            for byte in b {
                s.push_str(&alloc::format!("{byte:02X}"));
            }
            s.push('\'');
            s
        }
    }
}

/// Decode SQLite `unistr()` escapes: `\uXXXX` (4 hex), `\UXXXXXXXX` (8 hex), and
/// `\\` (a literal backslash). Any other backslash sequence — including a `\u`/
/// `\U` with too few hex digits or a trailing `\` — is an error, matching
/// SQLite's "invalid Unicode escape". A code point Rust cannot represent (a lone
/// surrogate or one past U+10FFFF) becomes the replacement char `U+FFFD`; SQLite
/// emits raw WTF-8 there, an extreme edge graphite cannot store in a `String`.
fn unistr_decode(s: &[u8]) -> Result<alloc::vec::Vec<u8>> {
    // unistrFunc (func.c): `\\`, `\XXXX`, `\+XXXXXX`, `\uXXXX` and
    // `\UXXXXXXXX`, each code point written by sqlite3AppendOneUtf8Character
    // (which encodes surrogates and values past U+10FFFF as they come).
    let invalid = || Error::Error(String::from("invalid Unicode escape"));
    let n_hex = |at: usize, n: usize| -> Option<u32> {
        let d = s.get(at..at + n)?;
        d.iter()
            .try_fold(0u32, |v, &c| (c as char).to_digit(16).map(|x| (v << 4) + x))
    };
    let mut out = alloc::vec::Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == 0 {
            // `strchr` finds no further backslash: the rest is copied as is.
            out.extend_from_slice(&s[i..]);
            break;
        }
        if s[i] != b'\\' {
            out.push(s[i]);
            i += 1;
            continue;
        }
        let next = s.get(i + 1).copied().unwrap_or(0);
        let v = if next == b'\\' {
            out.push(b'\\');
            i += 2;
            continue;
        } else if next.is_ascii_hexdigit() {
            let v = n_hex(i + 1, 4).ok_or_else(invalid)?;
            i += 5;
            v
        } else if next == b'+' {
            let v = n_hex(i + 2, 6).ok_or_else(invalid)?;
            i += 8;
            v
        } else if next == b'u' {
            let v = n_hex(i + 2, 4).ok_or_else(invalid)?;
            i += 6;
            v
        } else if next == b'U' {
            let v = n_hex(i + 2, 8).ok_or_else(invalid)?;
            i += 10;
            v
        } else {
            return Err(invalid());
        };
        if v < 0x80 {
            out.push(v as u8);
        } else if v < 0x800 {
            out.extend_from_slice(&[0xc0 + ((v >> 6) & 0x1f) as u8, 0x80 + (v & 0x3f) as u8]);
        } else if v < 0x10000 {
            out.extend_from_slice(&[
                0xe0 + ((v >> 12) & 0x0f) as u8,
                0x80 + ((v >> 6) & 0x3f) as u8,
                0x80 + (v & 0x3f) as u8,
            ]);
        } else {
            out.extend_from_slice(&[
                0xf0 + ((v >> 18) & 0x07) as u8,
                0x80 + ((v >> 12) & 0x3f) as u8,
                0x80 + ((v >> 6) & 0x3f) as u8,
                0x80 + (v & 0x3f) as u8,
            ]);
        }
    }
    Ok(out)
}

/// Render a control-character-bearing text value as SQLite's `unistr('…')`: each
/// character below U+0020 becomes `\uXXXX`, a backslash doubles, a single quote
/// doubles, everything else (including non-ASCII) is kept literal.
fn unistr_quote_text(s: &str) -> String {
    let mut out = String::from("unistr('");
    for c in s.chars() {
        let cp = c as u32;
        if cp < 0x20 {
            out.push_str(&alloc::format!("\\u{cp:04x}"));
        } else if c == '\\' {
            out.push_str("\\\\");
        } else if c == '\'' {
            out.push_str("''");
        } else {
            out.push(c);
        }
    }
    out.push_str("')");
    out
}

/// Decode a hex string to bytes, returning `None` on malformed input. A faithful
/// port of SQLite's `unhexFunc`:
///
/// - with no ignore set (`ignore` is `None`), the input must be an even number of
///   hex digits and nothing else;
/// - with an ignore set (the 2-argument form), characters from `ignore` may
///   appear *before*, *between*, and *after* complete byte pairs, but never
///   *within* a pair — so `unhex('AB CD', ' ')` is `X'ABCD'` while
///   `unhex('A BCD', ' ')` is `NULL`. Any character that is neither a hex digit
///   nor in the ignore set fails the whole decode.
fn unhex(s: &str, ignore: Option<&str>) -> Option<alloc::vec::Vec<u8>> {
    let hexval = |c: char| -> Option<u8> {
        match c {
            '0'..='9' => Some(c as u8 - b'0'),
            'a'..='f' => Some(c as u8 - b'a' + 10),
            'A'..='F' => Some(c as u8 - b'A' + 10),
            _ => None,
        }
    };
    let ignored = |c: char| -> bool { ignore.is_some_and(|set| set.contains(c)) };
    let mut out = alloc::vec::Vec::new();
    // The hex text is read as a C string: a NUL ends it.
    let mut it = s.split('\0').next().unwrap_or_default().chars();
    loop {
        // Skip any leading/inter-pair ignore characters. A non-ignored,
        // non-hex-digit character (or running out of input) ends this phase.
        let hi = loop {
            match it.next() {
                None => return Some(out),
                Some(c) if hexval(c).is_some() => break c,
                Some(c) if ignored(c) => continue,
                Some(_) => return None,
            }
        };
        // The second nibble must immediately follow the first.
        let lo = it.next()?;
        out.push((hexval(hi)? << 4) | hexval(lo)?);
    }
}

/// Whether an identifier character terminates a compile-option name, per
/// sqlite's `sqlite3IsIdChar` (`[A-Za-z0-9_$]`). Used to require that
/// `sqlite_compileoption_used(X)` matches a whole option word.
fn is_id_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// Port of `sqlite3_compileoption_used`: strip an optional leading `SQLITE_`
/// prefix (case-insensitive) from `name`, then return true if it matches the
/// start of one of graphite's compile options such that the option ends there
/// (the following char, if any, is not an identifier char — so `THREADSAFE=1`
/// would still match `THREADSAFE`). graphite's options carry no `SQLITE_`
/// prefix and no `=value` suffix, so in practice this is a case-insensitive
/// whole-word equality, but the boundary rule is ported verbatim.
fn compileoption_used(name: &str) -> bool {
    let stripped = name
        .get(..7)
        .filter(|p| p.eq_ignore_ascii_case("SQLITE_"))
        .map(|_| &name[7..])
        .unwrap_or(name);
    let n = stripped.len();
    let needle = stripped.as_bytes();
    crate::connection::compile_option_names().iter().any(|opt| {
        let ob = opt.as_bytes();
        ob.len() >= n
            && ob[..n].eq_ignore_ascii_case(needle)
            && ob.get(n).map(|&b| !is_id_char(b)).unwrap_or(true)
    })
}

fn arity<T>(name: &str, args: &[T], n: usize) -> Result<()> {
    if args.len() == n {
        Ok(())
    } else {
        Err(wrong_arg_count(name))
    }
}

/// SQLite's universal arity-error message: `wrong number of arguments to
/// function NAME()` — no "(want N, got M)" suffix, for every built-in.
fn wrong_arg_count(name: &str) -> Error {
    Error::Error(alloc::format!(
        "wrong number of arguments to function {name}()"
    ))
}

/// The built-in ranking/value window functions, which are only valid inside an
/// `OVER` clause. Called as a plain scalar, SQLite reports "misuse of window
/// function NAME()". `name` must already be lowercased.
fn is_window_function_name(name: &str) -> bool {
    matches!(
        name,
        "row_number"
            | "rank"
            | "dense_rank"
            | "percent_rank"
            | "cume_dist"
            | "ntile"
            | "first_value"
            | "last_value"
            | "nth_value"
            | "lag"
            | "lead"
    )
}

/// SQLite's `soundex(X)`: the phonetic code of the first word in `X` — the first
/// letter followed by up to three digits, padded with `0`. Input with no letters
/// (including NULL, which `to_text` maps to "") yields `"?000"`. Faithful port of
/// `soundexFunc`: each letter maps to a digit; a digit is emitted only when it is
/// nonzero and differs from the previous letter's code; a zero-code character
/// (vowel, `H`/`W`/`Y`, or non-letter) resets the running code.
fn soundex(s: &str) -> String {
    // Code for a-z (index `c.to_ascii_lowercase() - b'a'`); 0 = not coded.
    const CODE: [u8; 26] = [
        0, 1, 2, 3, 0, 1, 2, 0, 0, 2, 2, 4, 5, 5, 0, 1, 2, 6, 2, 3, 0, 1, 0, 2, 0, 2,
    ];
    let code_of = |c: u8| -> u8 {
        if c.is_ascii_alphabetic() {
            CODE[(c.to_ascii_lowercase() - b'a') as usize]
        } else {
            0
        }
    };
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && !b[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i >= b.len() {
        return String::from("?000");
    }
    let mut out = String::with_capacity(4);
    out.push(b[i].to_ascii_uppercase() as char);
    let mut prev = code_of(b[i]);
    let mut j = 1;
    while j < 4 && i < b.len() {
        let code = code_of(b[i]);
        if code > 0 {
            if code != prev {
                prev = code;
                out.push((b'0' + code) as char);
                j += 1;
            }
        } else {
            prev = 0;
        }
        i += 1;
    }
    while j < 4 {
        out.push('0');
        j += 1;
    }
    out
}

/// Coerce a value to text for the string functions (`trim`/`upper`/`lower`/
/// `replace`/`substr`/`soundex`).
///
/// When the value is a BLOB, SQLite reads it as a NUL-terminated C string
/// (`sqlite3_value_text`), so an embedded `NUL` byte truncates the coerced
/// text: `trim(X'00200041…')` is `''`, not `'   A   '`. We reproduce that for
/// the blob path. A genuine TEXT value keeps its embedded NULs: this engine's
/// TEXT model is NUL-preserving (e.g. the JSON5 `\0` escape stores a real NUL
/// character — see `tests/json5.rs`), and `length`/`unicode` count through it,
/// so truncating TEXT here would be inconsistent with the rest of the engine.
/// `decimalSafeInt`: the value as an `i64` (`sqlite3_value_int64`), which must
/// fit in 32 bits.
fn decimal_safe_int(v: &Value) -> Result<i64> {
    let ii = eval::to_i64(v);
    if !(-2147483648..=2147483647).contains(&ii) {
        return Err(Error::Error(alloc::format!(
            "value {ii} is too large: range limit -2147483648..+2147483647"
        )));
    }
    Ok(ii)
}

/// Build a `Decimal` from a value the way SQLite's `decimal_new(_, bTextOnly=1)`
/// does: every non-NULL input is parsed as decimal text (integers/reals via
/// their text rendering, blobs as their raw bytes). NULL yields `None`, which
/// the caller maps to SQLite's per-function NULL behavior.
fn decimal_text(v: &Value) -> Option<crate::util::decimal::Decimal> {
    match v {
        Value::Null => None,
        Value::Text(t) => Some(crate::util::decimal::Decimal::from_bytes(t.as_bytes())),
        Value::Blob(b) => Some(crate::util::decimal::Decimal::from_bytes(b)),
        other => Some(crate::util::decimal::Decimal::from_bytes(
            eval::to_text(other).as_bytes(),
        )),
    }
}

/// Build a `Decimal` from a value the way SQLite's `decimal_new(_, bTextOnly=0)`
/// does (used by `decimal(X)`): text/integer parse as decimal text, a real is
/// expanded to its exact binary value, an 8-byte blob is read big-endian as an
/// IEEE-754 double and likewise expanded, and any other blob length (or NULL, or
/// a non-finite float) yields `None`.
fn decimal_from_value(v: &Value) -> Option<crate::util::decimal::Decimal> {
    use crate::util::decimal::Decimal;
    match v {
        Value::Null => None,
        Value::Text(t) => Some(Decimal::from_bytes(t.as_bytes())),
        Value::Integer(_) => Some(Decimal::from_bytes(eval::to_text(v).as_bytes())),
        Value::Real(r) => Decimal::from_double(*r),
        Value::Blob(b) => {
            if b.len() == 8 {
                let bits = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                Decimal::from_double(f64::from_bits(bits))
            } else {
                None
            }
        }
    }
}

fn c_text(v: &Value) -> String {
    match v {
        Value::Blob(b) => {
            let end = b.iter().position(|&x| x == 0).unwrap_or(b.len());
            String::from_utf8_lossy(&b[..end]).into_owned()
        }
        // Non-UTF-8 text keeps a character for each bad byte (one that is no
        // hex digit), as `Utf8Read` reads one.
        Value::Text(t) => String::from_utf8_lossy(t.as_bytes()).into_owned(),
        other => eval::to_text(other),
    }
}

/// `upper()` / `lower()` (upperFunc / lowerFunc): every byte of the
/// argument's text form (`sqlite3_value_bytes`, NULs included) is folded.
fn case_map(v: &Value, upper: bool) -> Value {
    if matches!(v, Value::Null) {
        return Value::Null;
    }
    let b = eval::text_bytes(v);
    #[cfg(feature = "unicode")]
    if let Ok(s) = core::str::from_utf8(&b) {
        return Value::Text(
            if upper {
                s.to_uppercase()
            } else {
                s.to_lowercase()
            }
            .into(),
        );
    }
    let f = if upper {
        u8::to_ascii_uppercase
    } else {
        u8::to_ascii_lowercase
    };
    Value::Text(crate::value::Text::from_bytes(b.iter().map(f).collect()))
}

/// A numeric argument to a math function: `None` for SQL `NULL`, else the value
/// coerced to `f64` (SQLite applies REAL affinity to math-function arguments).
/// Coerce a math-function argument to `f64` using SQLite's
/// `sqlite3_value_numeric_type` rule: an INTEGER / REAL — or a text that is wholly
/// numeric (`'4'`, `'  9  '`, `'2e2'`) — yields its numeric value, while a
/// non-numeric text, a blob, or NULL yields `None` (so the caller returns SQL
/// NULL). This is *not* the lax `to_f64`, which would turn `'abc'` or a blob into
/// `0.0` and silently feed it to `sqrt`/`log`/`pow`/…
fn real_arg(v: &Value) -> Option<f64> {
    eval::to_number_strict(v).map(|n| eval::to_f64(&n))
}

/// The double a 1-argument `ieee754`/`ieee754_mantissa`/`ieee754_exponent` reads:
/// an exactly-8-byte BLOB is reinterpreted (big-endian) as the raw bits of a
/// double; anything else coerces via `sqlite3_value_double` (NULL / non-numeric
/// → `0.0`). Mirrors the blob branch of `ieee754func`.
fn ieee754_double_arg(v: &Value) -> f64 {
    match v {
        Value::Blob(b) if b.len() == 8 => crate::util::ieee754::from_blob(b).unwrap_or(0.0),
        other => real_arg(other).unwrap_or(0.0),
    }
}

/// Wrap a computed math result, matching SQLite's split between a *domain error*
/// and an *overflow*:
///
/// - a missing argument or a `NaN` result (`sqrt(-1)`, `ln(0)`, `acos(2)`, …)
///   becomes SQL `NULL`;
/// - a `±∞` result is kept as a `REAL` — both genuine overflow (`exp(710)`,
///   `pow(2,2000)`) and poles (`pow(0,-1)`, `atanh(1)`) render as `Inf`/`-Inf`,
///   exactly as SQLite reports them.
///
/// Each underlying `float` routine is responsible for returning `NaN` (not `±∞`)
/// on a domain error, so that the NULL-vs-Inf decision is made consistently here.
fn math_finite(r: Option<f64>) -> Value {
    match r {
        Some(x) if x.is_nan() => Value::Null,
        Some(x) => Value::Real(x),
        None => Value::Null,
    }
}

/// A one-argument math function: arity-check, coerce, apply, finiteness-guard.
fn math1(name: &str, v: &[Value], f: impl Fn(f64) -> f64) -> Result<Value> {
    if v.len() != 1 {
        return Err(Error::Error(alloc::format!(
            "wrong number of arguments to function {name}()"
        )));
    }
    Ok(math_finite(real_arg(&v[0]).map(f)))
}

/// `ceil`/`ceiling`/`floor`/`trunc`: SQLite dispatches on `sqlite3_value_numeric_type`
/// — an INTEGER argument is returned UNCHANGED (so its exact value, incl. i64
/// extremes, survives), a REAL is rounded to a REAL, and a non-numeric text / blob
/// / NULL argument yields NULL. This differs from the other `math1` functions,
/// which always coerce to a real (and read a blob's bytes as a number).
fn math_round_to_int(name: &str, v: &[Value], f: impl Fn(f64) -> f64) -> Result<Value> {
    if v.len() != 1 {
        return Err(Error::Error(alloc::format!(
            "wrong number of arguments to function {name}()"
        )));
    }
    Ok(match eval::to_number_strict(&v[0]) {
        Some(Value::Integer(i)) => Value::Integer(i),
        Some(Value::Real(r)) => math_finite(Some(f(r))),
        _ => Value::Null,
    })
}

/// Parse the first argument of a JSON function as a document: `NULL` → `None`;
/// malformed JSON is an error (matching SQLite).
/// Render a JSON document result as text (`json_*`) or as a JSONB blob
/// (`jsonb_*`), chosen by the function name.
fn json_doc_result(lname: &str, j: &json::Json) -> Value {
    if lname.starts_with("jsonb") {
        Value::Blob(j.to_jsonb())
    } else {
        json::text_out(j.serialize())
    }
}

fn json_root(v: &Value) -> Result<Option<json::Json>> {
    match v {
        Value::Null => Ok(None),
        // A BLOB document is JSONB (SQLite's binary JSON); text is JSON/JSON5.
        Value::Blob(b) => match json::blob_doc(b) {
            Some(j) => Ok(Some(j)),
            None => Err(Error::Error("malformed JSON".into())),
        },
        other => match json::parse(&json::jtext(other)) {
            Some(j) => Ok(Some(j)),
            None => Err(Error::Error("malformed JSON".into())),
        },
    }
}

/// Validate a JSON path argument, raising SQLite's `bad JSON path: '<path>'`
/// error if it is malformed. A `NULL` path is left for the caller to treat as a
/// missing lookup (SQLite returns NULL rather than erroring on a NULL path).
fn check_path(p: &Value) -> Result<()> {
    // A NULL path is not validated — callers treat it as a missing lookup
    // (SQLite returns NULL rather than erroring). Every other type is coerced to
    // text first (SQLite applies its usual text conversion before parsing the
    // path), so an integer/real/blob argument is validated as the path it spells
    // — e.g. `json_extract(j, 1)` raises `bad JSON path: '1'`, just like sqlite.
    if matches!(p, Value::Null) {
        return Ok(());
    }
    let s = json::jtext(p);
    if !json::path_is_valid(&s) {
        return Err(Error::Error(alloc::format!(
            "bad JSON path: {}",
            json::path_q(&s)
        )));
    }
    Ok(())
}

/// Convert a *value* argument of a JSON/JSONB constructor or mutator to JSON. A
/// BLOB is embedded as its JSON when it decodes as JSONB (so `jsonb_*` results
/// compose, e.g. `jsonb_object('a', jsonb_array(1,2))`) and otherwise rejected —
/// graphite has no value subtypes, so it falls back to "does it parse as JSONB".
///
/// This is `jsonAppendSqlValue`, shared with the `json_group_*` aggregates:
/// a non-finite REAL renders as `%!0.15g` does, `±9.0e+999`.
pub(crate) fn json_value_arg(val: &Value, subtype: bool) -> Result<json::Json> {
    match val {
        Value::Blob(b) => json::jsonb_might_be_binary(b)
            .then(|| json::Json::from_jsonb(b))
            .flatten()
            .ok_or_else(|| Error::Error("JSON cannot hold BLOB values".into())),
        Value::Real(r) if r.is_infinite() => Ok(json::Json::Real(
            *r,
            Some(String::from(if *r < 0.0 {
                "-9.0e+999"
            } else {
                "9.0e+999"
            })),
        )),
        _ => Ok(arg_to_json_with_subtype(val, subtype)),
    }
}

/// The *value* argument of `json_set`/`json_insert`/`json_replace` (and their
/// `jsonb_*` forms). Identical to [`json_value_arg`] except that a plain
/// (non-JSON-subtype) SQL TEXT value becomes a **TEXTRAW** element — the raw
/// UTF-8 bytes stored verbatim, unescaped — matching sqlite's
/// `jsonFunctionArgToBlob`, which serves exactly this argument position (the
/// JSON *text* constructors `json_object`/`json_array` instead escape a plain
/// string into a `TEXT`/`TEXTJ` node when their output is re-encoded).
fn json_edit_value_arg(val: &Value, subtype: bool) -> Result<json::Json> {
    if let Value::Blob(b) = val {
        return json::jsonb_might_be_binary(b)
            .then(|| json::Json::from_jsonb(b))
            .flatten()
            .ok_or_else(|| Error::Error("JSON cannot hold BLOB values".into()));
    }
    // A JSON-subtype TEXT value (the output of a json-producing expression) is
    // parsed as JSON; any other plain TEXT is stored raw (TEXTRAW).
    if let Value::Text(s) = val
        && !subtype
    {
        return Ok(json::Json::text_raw(&json::text_in(s.as_bytes())));
    }
    Ok(arg_to_json_with_subtype(val, subtype))
}

/// `json_extract`: one path returns the SQL value at that path (objects/arrays as
/// minified JSON text); multiple paths return a JSON array of the extracted
/// elements (missing paths become JSON `null`). `jsonb_extract` is the same but
/// returns object/array results (and the multi-path array) as JSONB blobs.
fn json_extract(root: &json::Json, paths: &[Value], jsonb: bool) -> Result<Value> {
    // SQLite scans the paths left to right: a NULL path collapses the whole
    // result to NULL (even when a *later* path is malformed), but a malformed
    // non-NULL path that comes *first* still errors before the NULL is reached.
    for p in paths {
        if matches!(p, Value::Null) {
            return Ok(Value::Null);
        }
        check_path(p)?;
    }
    // A non-scalar single-path result is JSONB under jsonb_extract; scalars are
    // returned as their SQL value either way.
    let scalar_or_doc = |j: &json::Json| -> Value {
        match j {
            json::Json::Array(_) | json::Json::Object(_) if jsonb => Value::Blob(j.to_jsonb()),
            _ => j.to_sql(),
        }
    };
    if paths.len() == 1 {
        return Ok(match json::navigate(root, &json::jtext(&paths[0])) {
            Some(j) => scalar_or_doc(j),
            None => Value::Null,
        });
    }
    let items = paths
        .iter()
        .map(|p| match json::navigate(root, &json::jtext(p)) {
            Some(j) => j.clone(),
            None => json::Json::Null,
        })
        .collect();
    let arr = json::Json::Array(items);
    Ok(if jsonb {
        Value::Blob(arr.to_jsonb())
    } else {
        json::text_out(arr.serialize())
    })
}

/// Convert a constructor argument to JSON: when `subtype` holds (the argument
/// carries SQLite's JSON subtype — see [`carries_json_subtype`]), a TEXT value is
/// spliced in as parsed JSON rather than quoted as a string.
pub(crate) fn arg_to_json_with_subtype(val: &Value, subtype: bool) -> json::Json {
    if let Value::Text(s) = val
        && subtype
        && let Some(j) = json::parse(&json::text_in(s.as_bytes()))
    {
        return j;
    }
    json::value_to_json(val)
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Integer(_) => "integer",
        Value::Real(_) => "real",
        Value::Text(_) => "text",
        Value::Blob(_) => "blob",
    }
}

fn trim_fn(v: &[Value], left: bool, right: bool) -> Value {
    match trim_range(v, left, right) {
        None => Value::Null,
        Some((lo, hi)) => Value::Text(crate::value::Text::from_bytes(
            text_cow(&v[0])[lo..hi].to_vec(),
        )),
    }
}

/// trimFunc (func.c) as the byte range `lo..hi` of the first argument's
/// text form that is the result, `None` for NULL: the trim set (default: a
/// single space) is split into `SQLITE_SKIP_UTF8` character units, and
/// while a unit byte-matches the start (ltrim) or the end (rtrim) of what
/// is left of the subject's bytes, it is removed.
fn trim_range(v: &[Value], left: bool, right: bool) -> Option<(usize, usize)> {
    if v.is_empty() || matches!(v[0], Value::Null) {
        return None;
    }
    // A NULL trim-set yields NULL, like any other NULL argument (sqlite:
    // `trim(X, NULL)` / `ltrim` / `rtrim` are all NULL).
    if v.len() >= 2 && matches!(v[1], Value::Null) {
        return None;
    }
    let s = text_cow(&v[0]);
    let set_text;
    let set: &[u8] = if v.len() >= 2 {
        set_text = text_cow(&v[1]);
        &set_text
    } else {
        b" "
    };
    Some(trim_bytes_range(&s, set, left, right))
}

/// trimFunc (func.c) of the subject `s` (text form) with the trim set `set`
/// (its text form; `b" "` by default), neither NULL: the result as the byte
/// range `lo..hi` of `s`.
pub(crate) fn trim_bytes_range(s: &[u8], set: &[u8], left: bool, right: bool) -> (usize, usize) {
    // trimFunc scans the trim set as a C string: it ends at the first NUL.
    let set = &set[..set.iter().position(|&b| b == 0).unwrap_or(set.len())];
    // The units of the trim set, in order.
    let units = || {
        let mut i = 0;
        core::iter::from_fn(move || {
            if i >= set.len() {
                return None;
            }
            let start = i;
            i += 1;
            if set[start] >= 0xc0 {
                while i < set.len() && set[i] & 0xc0 == 0x80 {
                    i += 1;
                }
            }
            Some(&set[start..i])
        })
    };
    let (mut lo, mut hi) = (0usize, s.len());
    if left {
        while lo < hi {
            match units().find(|u| s[lo..hi].starts_with(u)) {
                Some(u) => lo += u.len(),
                None => break,
            }
        }
    }
    if right {
        while hi > lo {
            match units().find(|u| s[lo..hi].ends_with(u)) {
                Some(u) => hi -= u.len(),
                None => break,
            }
        }
    }
    (lo, hi)
}

/// The built-ins whose result is a piece of their first argument: trimFunc
/// and substrFunc. For a call of `fid` with `args` whose first argument
/// is a text or a blob, `Some` of the result as the byte range `lo..hi` of
/// that argument's bytes (as a blob: `true`), `None` inside for NULL; the
/// caller cuts the result out of the argument in place.
pub(crate) fn first_arg_slice(
    fid: Fid,
    args: &[Value],
) -> Option<Result<Option<(bool, usize, usize)>>> {
    let (left, right) = match fid {
        Fid::substr | Fid::substring => {
            if args.len() < 2 || args.len() > 3 {
                return None;
            }
            if !matches!(args.first(), Some(Value::Text(_) | Value::Blob(_))) {
                return None;
            }
            return Some(substr_range(args));
        }
        Fid::trim => (true, true),
        Fid::ltrim => (true, false),
        Fid::rtrim => (false, true),
        _ => return None,
    };
    if !matches!(args.first(), Some(Value::Text(_) | Value::Blob(_))) {
        return None;
    }
    if args.len() > 2 {
        return None;
    }
    Some(Ok(
        trim_range(args, left, right).map(|(lo, hi)| (false, lo, hi))
    ))
}

/// `sqlite3_value_text` / `sqlite3_value_blob` bytes of `v`: a text or a
/// blob borrowed, a number rendered.
fn text_cow(v: &Value) -> alloc::borrow::Cow<'_, [u8]> {
    match v {
        Value::Blob(b) => alloc::borrow::Cow::Borrowed(b),
        Value::Text(s) => alloc::borrow::Cow::Borrowed(s.as_bytes()),
        other => alloc::borrow::Cow::Owned(eval::to_text(other).into_bytes()),
    }
}

/// Decode the first UTF-8 character of `bytes` to its codepoint — a faithful port
/// of SQLite's `sqlite3Utf8Read` (util/utf.c). It is deliberately lenient: a lead
/// byte below 0xC0 (ASCII or a stray continuation byte) yields the byte value
/// itself, and a malformed multi-byte sequence (overlong, surrogate, or a
/// non-character) yields U+FFFD — never a decode failure. `bytes` must be
/// non-empty (callers check first). This lets `unicode()` of a non-UTF-8 text
/// return the same codepoint SQLite does instead of collapsing to NULL.
pub(crate) fn utf8_read_first(bytes: &[u8]) -> u32 {
    // `sqlite3Utf8Trans1`: the low bits contributed by each lead byte 0xC0..=0xFF.
    const TRANS1: [u8; 64] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d,
        0x1e, 0x1f, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c,
        0x0d, 0x0e, 0x0f, 0x00, 0x01, 0x02, 0x03, 0x00, 0x01, 0x02, 0x03, 0x00, 0x01, 0x02, 0x03,
        0x00, 0x01, 0x02, 0x03,
    ];
    let first = bytes[0];
    if first < 0xc0 {
        return u32::from(first);
    }
    let mut c = u32::from(TRANS1[(first - 0xc0) as usize]);
    let mut i = 1;
    while i < bytes.len() && (bytes[i] & 0xc0) == 0x80 {
        c = (c << 6) + u32::from(bytes[i] & 0x3f);
        i += 1;
    }
    if c < 0x80 || (c & 0xffff_f800) == 0xd800 || (c & 0xffff_fffe) == 0xfffe {
        0xfffd
    } else {
        c
    }
}

fn substr(v: &[Value]) -> Result<Value> {
    Ok(match substr_range(v)? {
        None => Value::Null,
        Some((blob, lo, hi)) => {
            let data = text_cow(&v[0]);
            if blob {
                Value::Blob(data[lo..hi].to_vec())
            } else {
                Value::Text(crate::value::Text::from_bytes(data[lo..hi].to_vec()))
            }
        }
    })
}

/// substrFunc (func.c) as the byte range `lo..hi` of the first argument's
/// text (or blob, `true`) form that is the result, `None` for NULL.
fn substr_range(v: &[Value]) -> Result<Option<(bool, usize, usize)>> {
    if v.len() < 2 || v.len() > 3 {
        return Err(wrong_arg_count("substr"));
    }
    if matches!(v[0], Value::Null) {
        return Ok(None);
    }
    // A faithful port of SQLite's `substrFunc` (src/func.c). A blob slices
    // bytes and returns a blob; anything else slices the characters of its
    // text form *as a C string* (a NUL ends it) and returns text.
    let blob = matches!(v[0], Value::Blob(_));
    let data = text_cow(&v[0]);
    let p1 = eval::to_int_value(&v[1]);
    let p2 = if v.len() == 3 {
        if matches!(v[2], Value::Null) {
            return Ok(None);
        }
        Some(eval::to_int_value(&v[2]))
    } else {
        None
    };
    if p1 == 0 && matches!(v[1], Value::Null) {
        return Ok(None);
    }
    Ok(Some(substr_bytes_range(&data, blob, p1, p2)))
}

/// substrFunc (func.c) of the subject `data` (its text form, or its bytes
/// when `blob`) from `p1` for `p2` characters (bytes) (`None`: two
/// arguments), the arguments being non-NULL: the result as the byte range
/// `lo..hi` of `data` (as a blob: `true`).
pub(crate) fn substr_bytes_range(
    data: &[u8],
    blob: bool,
    mut p1: i64,
    p2: Option<i64>,
) -> (bool, usize, usize) {
    let three = p2.is_some();
    // `z[i]`, with the C string's NUL terminator past the end.
    let at = |i: usize| data.get(i).copied().unwrap_or(0);
    // `SQLITE_SKIP_UTF8`-style step over one character at `i` (stops at the
    // terminator), or `None` at a NUL.
    let step = |i: usize| -> Option<usize> {
        let c = at(i);
        if c.wrapping_sub(1) < 0x7f {
            Some(i + 1)
        } else if c == 0 {
            None
        } else {
            let mut j = i + 1;
            while at(j) & 0xc0 == 0x80 {
                j += 1;
            }
            Some(j)
        }
    };
    let len: i64 = if blob {
        data.len() as i64
    } else if p1 < 0 {
        let (mut n, mut i) = (0i64, 0usize);
        while let Some(j) = step(i) {
            n += 1;
            i = j;
        }
        n
    } else {
        0
    };
    let mut p2 = p2.unwrap_or(i64::MAX);
    if p1 < 0 {
        p1 += len;
        if p1 < 0 {
            if p2 < 0 {
                p2 = 0;
            } else if three {
                p2 += p1;
            }
            p1 = 0;
        }
    } else if p1 > 0 {
        p1 -= 1;
    } else if p2 > 0 {
        p2 -= 1;
    }
    if p2 < 0 {
        if p2 < -p1 {
            p2 = p1;
        } else {
            p2 = -p2;
        }
        p1 -= p2;
    }
    // `p1 >= 0 && p2 >= 0` now holds.
    if blob {
        if p1 >= len {
            p1 = 0;
            p2 = 0;
        } else if p2 > len - p1 {
            p2 = len - p1;
        }
        let (s, n) = (p1 as usize, p2 as usize);
        return (true, s, s + n);
    }
    let mut z = 0usize;
    while p1 > 0 {
        match step(z) {
            Some(j) => z = j,
            None => break,
        }
        p1 -= 1;
    }
    let mut z2 = z;
    while p2 > 0 {
        match step(z2) {
            Some(j) => z2 = j,
            None => break,
        }
        p2 -= 1;
    }
    let z2 = z2.min(data.len());
    let z = z.min(z2);
    (false, z, z2)
}

fn instr(v: &[Value]) -> Result<Value> {
    if v.len() != 2 {
        return Err(wrong_arg_count("instr"));
    }
    if matches!(v[0], Value::Null) || matches!(v[1], Value::Null) {
        return Ok(Value::Null);
    }
    // Faithful port of SQLite's `instrFunc`. When BOTH arguments are blobs the
    // result is a 1-based BYTE offset; otherwise a 1-based CHARACTER offset into
    // the text form (0 when not found). The search advances the haystack one unit
    // at a time — a whole UTF-8 character for text (lenient `SKIP_UTF8` stepping,
    // so a non-UTF-8 operand is exact and a needle can only match on a character
    // boundary), a single byte for the both-blob case — and `memcmp`s at each
    // position, counting units advanced.
    let both_blob = matches!(v[0], Value::Blob(_)) && matches!(v[1], Value::Blob(_));
    let hay = eval::text_bytes(&v[0]);
    let needle = eval::text_bytes(&v[1]);
    Ok(Value::Integer(instr_bytes(&hay, &needle, both_blob)))
}

/// instrFunc (func.c) of two non-NULL arguments, given as their text (or,
/// `both_blob`, blob) bytes: the 1-based character (byte) offset of the
/// first `needle` in `hay`, 0 when there is none.
pub(crate) fn instr_bytes(hay: &[u8], needle: &[u8], both_blob: bool) -> i64 {
    let mut n: i64 = 0;
    let mut off = 0usize;
    let found = loop {
        if off + needle.len() <= hay.len() && hay[off..off + needle.len()] == needle[..] {
            break true;
        }
        if off >= hay.len() {
            break false;
        }
        off += 1;
        if !both_blob {
            while off < hay.len() && (hay[off] & 0xc0) == 0x80 {
                off += 1;
            }
        }
        n += 1;
    };
    if found { n + 1 } else { 0 }
}

fn replace(v: &[Value]) -> Result<Value> {
    if v.len() != 3 {
        return Err(wrong_arg_count("replace"));
    }
    // SQLite short-circuits in a specific order: a NULL subject or a NULL pattern
    // yields NULL, but an EMPTY pattern returns the subject (converted to text)
    // *before* the replacement argument is examined — so `replace('ab','',NULL)`
    // is `'ab'`, not NULL. Checking all three for NULL up front got this wrong.
    if matches!(v[0], Value::Null) || matches!(v[1], Value::Null) {
        return Ok(Value::Null);
    }
    // SQLite's `replace` works on the raw `value_text` bytes of each argument (a
    // byte-wise substring replace) and always returns text, so operate on bytes —
    // keeping a non-UTF-8 subject/pattern/replacement exact instead of collapsing
    // through a lossy decode.
    let s = eval::text_bytes(&v[0]);
    let from = eval::text_bytes(&v[1]);
    // `zPattern[0]==0`: an empty pattern, or one whose C string is empty
    // (a leading NUL), returns the subject unchanged.
    if from.first().is_none_or(|&b| b == 0) {
        return Ok(Value::Text(crate::value::Text::from_bytes(s)));
    }
    if matches!(v[2], Value::Null) {
        return Ok(Value::Null);
    }
    let to = eval::text_bytes(&v[2]);
    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with(&from[..]) {
            out.extend_from_slice(&to);
            i += from.len();
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    Ok(Value::Text(crate::value::Text::from_bytes(out)))
}

fn round(v: &[Value]) -> Result<Value> {
    if v.is_empty() || v.len() > 2 {
        return Err(wrong_arg_count("round"));
    }
    // A NULL value or NULL precision both yield NULL.
    if matches!(v[0], Value::Null) || matches!(v.get(1), Some(Value::Null)) {
        return Ok(Value::Null);
    }
    let x = eval::to_f64(&v[0]);
    let digits = if v.len() == 2 {
        eval::to_int_value(&v[1]).clamp(0, 30) as u32
    } else {
        0
    };
    let r = round_half_away(x, digits);
    // SQLite normalises a negative-zero result to positive zero
    // (`round(-0.4)` is `0.0`, not `-0.0`).
    Ok(Value::Real(if r == 0.0 { 0.0 } else { r }))
}

/// roundFunc (func.c): `x` rounded to `n` (at most 30) decimal places by
/// rendering it with `%#!.*f` and reading the text back (`sqlite3AtoF`); a
/// value beyond 2^52, which has no fractional part, is returned unchanged.
pub(crate) fn round_half_away(x: f64, n: u32) -> f64 {
    crate::util::fpdecode::round_real(x, n)
}

fn scalar_min_max(v: &[Value], want_min: bool) -> Result<Value> {
    // Scalar min()/max() take 2+ args (the 1-arg/`*` forms are aggregates,
    // routed elsewhere); 0 args is an error in SQLite.
    if v.is_empty() {
        let name = if want_min { "min" } else { "max" };
        return Err(Error::Error(alloc::format!(
            "wrong number of arguments to function {name}()"
        )));
    }
    // NULL if any arg is NULL.
    if v.iter().any(|x| matches!(x, Value::Null)) {
        return Ok(Value::Null);
    }
    // Mirror SQLite's `minmaxFunc`: scan left-to-right keeping the best so far.
    // For `min`, replace whenever `best >= candidate` (so on a tie the *later*
    // argument wins — `min(1.0,1)` is the integer `1`); for `max`, replace only
    // when `best < candidate` (so on a tie the *earlier* argument wins —
    // `max(1.0,1)` is the real `1.0`). This preserves the storage class of the
    // exact argument SQLite would return.
    let mut best = v[0].clone();
    for x in &v[1..] {
        let ord = eval::compare(&best, x);
        let take = if want_min {
            ord != core::cmp::Ordering::Less
        } else {
            ord == core::cmp::Ordering::Less
        };
        if take {
            best = x.clone();
        }
    }
    Ok(best)
}

fn hex_encode(v: &Value) -> String {
    let bytes = match v {
        Value::Blob(b) => b.clone(),
        Value::Text(s) => s.as_bytes().to_vec(),
        other => eval::to_text(other).into_bytes(),
    };
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(nibble(b >> 4));
        s.push(nibble(b & 0xf));
    }
    s
}

fn nibble(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        _ => (b'A' + n - 10) as char,
    }
}

fn char_fn(v: &[Value]) -> Value {
    // Faithful port of SQLite's `charFunc` (src/func.c): each argument is a code
    // point; an out-of-range value (negative or > U+10FFFF) becomes U+FFFD, then
    // the low 21 bits are UTF-8-encoded *without* the surrogate check the Rust
    // `char` type enforces — so `char(0xD800)` yields the raw 3-byte encoding
    // `ED A0 80` exactly like SQLite, which the byte-backed TEXT can now hold.
    let mut out: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    for x in v {
        let cp = eval::to_int_value(x);
        let cp = if (0..=0x10_ffff).contains(&cp) {
            cp
        } else {
            0xfffd
        };
        let c = (cp as u32) & 0x1f_ffff;
        if c < 0x80 {
            out.push(c as u8);
        } else if c < 0x800 {
            out.push(0xc0 + ((c >> 6) & 0x1f) as u8);
            out.push(0x80 + (c & 0x3f) as u8);
        } else if c < 0x1_0000 {
            out.push(0xe0 + ((c >> 12) & 0x0f) as u8);
            out.push(0x80 + ((c >> 6) & 0x3f) as u8);
            out.push(0x80 + (c & 0x3f) as u8);
        } else {
            out.push(0xf0 + ((c >> 18) & 0x07) as u8);
            out.push(0x80 + ((c >> 12) & 0x3f) as u8);
            out.push(0x80 + ((c >> 6) & 0x3f) as u8);
            out.push(0x80 + (c & 0x3f) as u8);
        }
    }
    Value::Text(crate::value::Text::from_bytes(out))
}
