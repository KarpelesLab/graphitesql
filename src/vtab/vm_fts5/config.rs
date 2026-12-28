//! fts5_config.c: the `CREATE VIRTUAL TABLE … USING fts5(…)` arguments
//! (`Fts5Config`), the `%_config` settings, and `sqlite3Fts5Tokenize`.

use super::buffer::is_bareword;
use super::tokenize::{Fts5Tokenizer, TokenCb};
use crate::error::{Error, Result};
use crate::value::Value;
use crate::vm::vdbe::mem::Mem;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

/// `FTS5_DEFAULT_PAGE_SIZE`.
pub(crate) const FTS5_DEFAULT_PAGE_SIZE: i32 = 4050;
/// `FTS5_DEFAULT_AUTOMERGE`.
pub(crate) const FTS5_DEFAULT_AUTOMERGE: i32 = 4;
/// `FTS5_DEFAULT_USERMERGE`.
pub(crate) const FTS5_DEFAULT_USERMERGE: i32 = 4;
/// `FTS5_DEFAULT_CRISISMERGE`.
pub(crate) const FTS5_DEFAULT_CRISISMERGE: i32 = 16;
/// `FTS5_DEFAULT_HASHSIZE`.
pub(crate) const FTS5_DEFAULT_HASHSIZE: i32 = 1024 * 1024;
/// `FTS5_DEFAULT_DELETE_AUTOMERGE`.
pub(crate) const FTS5_DEFAULT_DELETE_AUTOMERGE: i32 = 10;
/// `FTS5_MAX_PAGE_SIZE`.
pub(crate) const FTS5_MAX_PAGE_SIZE: i32 = 64 * 1024;
/// `FTS5_MAX_PREFIX_INDEXES`.
pub(crate) const FTS5_MAX_PREFIX_INDEXES: usize = 31;
/// `FTS5_MAX_SEGMENT`.
pub(crate) const FTS5_MAX_SEGMENT: i32 = 2000;
/// `FTS5_MAX_TOKEN_SIZE`.
pub(crate) const FTS5_MAX_TOKEN_SIZE: usize = 32768;
/// `FTS5_DEFAULT_NEARDIST`.
pub(crate) const FTS5_DEFAULT_NEARDIST: i32 = 10;
/// `FTS5_DEFAULT_RANK`.
pub(crate) const FTS5_DEFAULT_RANK: &str = "bm25";
/// `FTS5_RANK_NAME`.
pub(crate) const FTS5_RANK_NAME: &str = "rank";
/// `FTS5_ROWID_NAME`.
pub(crate) const FTS5_ROWID_NAME: &str = "rowid";

/// `FTS5_CURRENT_VERSION`.
pub(crate) const FTS5_CURRENT_VERSION: i32 = 4;
/// `FTS5_CURRENT_VERSION_SECUREDELETE`.
pub(crate) const FTS5_CURRENT_VERSION_SECUREDELETE: i32 = 5;

/// `FTS5_CONTENT_NORMAL`.
pub(crate) const FTS5_CONTENT_NORMAL: i32 = 0;
/// `FTS5_CONTENT_NONE`.
pub(crate) const FTS5_CONTENT_NONE: i32 = 1;
/// `FTS5_CONTENT_EXTERNAL`.
pub(crate) const FTS5_CONTENT_EXTERNAL: i32 = 2;
/// `FTS5_CONTENT_UNINDEXED`.
pub(crate) const FTS5_CONTENT_UNINDEXED: i32 = 3;

/// `FTS5_DETAIL_FULL`.
pub(crate) const FTS5_DETAIL_FULL: i32 = 0;
/// `FTS5_DETAIL_NONE`.
pub(crate) const FTS5_DETAIL_NONE: i32 = 1;
/// `FTS5_DETAIL_COLUMNS`.
pub(crate) const FTS5_DETAIL_COLUMNS: i32 = 2;

/// `FTS5_PATTERN_NONE`.
pub(crate) const FTS5_PATTERN_NONE: i32 = 0;
/// `FTS5_PATTERN_LIKE` (== `SQLITE_INDEX_CONSTRAINT_LIKE`).
pub(crate) const FTS5_PATTERN_LIKE: i32 = 65;
/// `FTS5_PATTERN_GLOB` (== `SQLITE_INDEX_CONSTRAINT_GLOB`).
pub(crate) const FTS5_PATTERN_GLOB: i32 = 66;

/// `Fts5TokenizerConfig`.
#[derive(Default)]
pub(crate) struct Fts5TokenizerConfig {
    /// `pTok` (+ `pApi1` / `pApi2`): the tokenizer instance, created by
    /// `sqlite3Fts5LoadTokenizer` (lazily, on first use, as in C).
    pub tok: RefCell<Option<Box<dyn Fts5Tokenizer>>>,
    /// `azArg` / `nArg`: the `tokenize=` arguments (empty: the default).
    pub az_arg: Vec<String>,
    /// Whether a `tokenize=` directive was seen (`azArg != 0`).
    pub b_has_args: bool,
    /// `ePattern`: an `FTS5_PATTERN_*` constant.
    pub e_pattern: Cell<i32>,
    /// `pLocale` / `nLocale`: the locale of the current tokenization
    /// (`sqlite3Fts5SetLocale`).
    pub locale: RefCell<Option<Vec<u8>>>,
}

impl core::fmt::Debug for Fts5TokenizerConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Fts5TokenizerConfig")
            .field("az_arg", &self.az_arg)
            .finish()
    }
}

/// `struct Fts5Config`.
#[derive(Debug, Default)]
pub(crate) struct Fts5Config {
    /// `zDb`: the database holding the index (`main`, `temp`, …).
    pub z_db: String,
    /// `zName`: the table name.
    pub z_name: String,
    /// `nCol`.
    pub n_col: i32,
    /// `azCol`.
    pub az_col: Vec<String>,
    /// `abUnindexed`.
    pub ab_unindexed: Vec<u8>,
    /// `nPrefix`.
    pub n_prefix: i32,
    /// `aPrefix` (`nPrefix` entries).
    pub a_prefix: Vec<i32>,
    /// `eContent`: an `FTS5_CONTENT_*` value.
    pub e_content: i32,
    /// `bContentlessDelete`.
    pub b_contentless_delete: bool,
    /// `bContentlessUnindexed`.
    pub b_contentless_unindexed: bool,
    /// `zContent`: the content table (`"main"."t"` / `'main'.'x_content'`).
    pub z_content: Option<String>,
    /// `zContentRowid`.
    pub z_content_rowid: Option<String>,
    /// `bColumnsize`.
    pub b_columnsize: bool,
    /// `bTokendata`.
    pub b_tokendata: bool,
    /// `bLocale`.
    pub b_locale: bool,
    /// `eDetail`: an `FTS5_DETAIL_*` value.
    pub e_detail: i32,
    /// `zContentExprlist`.
    pub z_content_exprlist: String,
    /// `t`.
    pub t: Fts5TokenizerConfig,
    /// `bLock`: true while the table is preparing a statement.
    pub b_lock: Cell<i32>,
    /// `bInsttokenQuery`: the current query uses `fts5_insttoken()`.
    pub b_insttoken_query: Cell<bool>,
    // Values loaded from the %_config table.
    /// `iVersion`.
    pub i_version: i32,
    /// `iCookie`.
    pub i_cookie: i32,
    /// `pgsz`.
    pub pgsz: i32,
    /// `nAutomerge`.
    pub n_automerge: i32,
    /// `nCrisisMerge`.
    pub n_crisis_merge: i32,
    /// `nUsermerge`.
    pub n_usermerge: i32,
    /// `nHashSize`.
    pub n_hash_size: i32,
    /// `zRank`.
    pub z_rank: Option<String>,
    /// `zRankArgs`.
    pub z_rank_args: Option<String>,
    /// `bSecureDelete`.
    pub b_secure_delete: bool,
    /// `nDeleteMerge`.
    pub n_delete_merge: i32,
    /// `bInsttoken`.
    pub b_insttoken: bool,
    /// `*pzErrmsg`: the error message set by `sqlite3Fts5ConfigErrmsg`
    /// (the C pointer targets `sqlite3_vtab.zErrMsg`).
    pub err_msg: RefCell<Option<String>>,
    /// Whether `pzErrmsg` is set (messages are recorded only then).
    pub b_errmsg: Cell<bool>,
    /// Whether `pConfig->pzErrmsg` points at the table's `zErrMsg`
    /// (inside xFilter, xUpdate and xSync): `fts5StorageGetStmt` then
    /// reports the message of a statement it fails to prepare (see
    /// [`ErrmsgScope`]).
    pub auth_errmsg: alloc::rc::Rc<Cell<bool>>,
    /// `pGlobal->aLocaleHdr` (`FTS5_LOCALE_HDR`): the 16-byte header of
    /// `fts5_locale()` blobs.
    pub locale_hdr: [u8; 16],
}

/// `FTS5_LOCALE_HDR_SIZE`.
pub(crate) const FTS5_LOCALE_HDR_SIZE: usize = 16;

impl Fts5Config {
    /// `sqlite3Fts5IsLocaleValue`.
    pub fn is_locale_value(&self, v: &Value) -> bool {
        match v {
            Value::Blob(b) => b.len() > FTS5_LOCALE_HDR_SIZE && b[..16] == self.locale_hdr,
            _ => false,
        }
    }
}

/// `sqlite3Fts5DecodeLocaleValue`: `(text, locale)` of an `fts5_locale()`
/// blob; `Err` (`SQLITE_MISMATCH`) when the locale is not terminated.
pub(crate) fn decode_locale_value(b: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let n = b.len();
    let mut n_loc = FTS5_LOCALE_HDR_SIZE;
    while at(b, n_loc) != 0 {
        if n_loc == n - 1 {
            return Err(super::sqlite_mismatch());
        }
        n_loc += 1;
    }
    let loc = b[FTS5_LOCALE_HDR_SIZE..n_loc].to_vec();
    let text = b.get(n_loc + 1..).unwrap_or(&[]).to_vec();
    Ok((text, loc))
}

/// `fts5_iswhitespace`.
fn is_ws(x: u8) -> bool {
    x == b' '
}

/// `fts5_isopenquote`.
fn is_open_quote(x: u8) -> bool {
    matches!(x, b'"' | b'\'' | b'[' | b'`')
}

/// Byte `i` of `z`, 0 past the end (the NUL terminator).
fn at(z: &[u8], i: usize) -> u8 {
    z.get(i).copied().unwrap_or(0)
}

/// `fts5ConfigSkipWhitespace`.
fn skip_ws(z: &[u8], p: Option<usize>) -> Option<usize> {
    let mut p = p?;
    while is_ws(at(z, p)) {
        p += 1;
    }
    Some(p)
}

/// `fts5ConfigSkipBareword`.
fn skip_bareword(z: &[u8], p_in: usize) -> Option<usize> {
    let mut p = p_in;
    while at(z, p) != 0 && is_bareword(at(z, p)) {
        p += 1;
    }
    if p == p_in { None } else { Some(p) }
}

/// `fts5ConfigSkipLiteral`.
fn skip_literal(z: &[u8], p_in: usize) -> Option<usize> {
    let mut p = p_in;
    match at(z, p) {
        b'n' | b'N' => {
            if z.len() >= p + 4 && z[p..p + 4].eq_ignore_ascii_case(b"null") {
                Some(p + 4)
            } else {
                None
            }
        }
        b'x' | b'X' => {
            p += 1;
            if at(z, p) == b'\'' {
                p += 1;
                while at(z, p).is_ascii_hexdigit() {
                    p += 1;
                }
                if at(z, p) == b'\'' && (p - p_in).is_multiple_of(2) {
                    Some(p + 1)
                } else {
                    None
                }
            } else {
                None
            }
        }
        b'\'' => {
            p += 1;
            loop {
                if at(z, p) == b'\'' {
                    p += 1;
                    if at(z, p) != b'\'' {
                        break;
                    }
                } else if at(z, p) == 0 {
                    return None;
                }
                p += 1;
                if at(z, p) == 0 {
                    return None;
                }
            }
            Some(p)
        }
        _ => {
            if at(z, p) == b'+' || at(z, p) == b'-' {
                p += 1;
            }
            while at(z, p).is_ascii_digit() {
                p += 1;
            }
            if at(z, p) == b'.' && at(z, p + 1).is_ascii_digit() {
                p += 2;
                while at(z, p).is_ascii_digit() {
                    p += 1;
                }
            }
            if p == p_in { None } else { Some(p) }
        }
    }
}

/// `fts5Dequote`: the dequoted text of the quoted string at the start of
/// `z`, and the number of input bytes consumed.
fn dequote_n(z: &[u8]) -> (Vec<u8>, usize) {
    let mut q = z[0];
    if q == b'[' {
        q = b']';
    }
    let mut out = Vec::new();
    let mut i_in = 1;
    while at(z, i_in) != 0 {
        if z[i_in] == q {
            if at(z, i_in + 1) != q {
                i_in += 1;
                break;
            }
            i_in += 2;
            out.push(q);
        } else {
            out.push(z[i_in]);
            i_in += 1;
        }
    }
    (out, i_in)
}

/// `sqlite3Fts5Dequote`.
pub(crate) fn dequote(z: &[u8]) -> Vec<u8> {
    match z.first() {
        Some(b'[' | b'\'' | b'"' | b'`') => dequote_n(z).0,
        _ => z.to_vec(),
    }
}

/// `fts5ConfigGobbleWord`: the word (dequoted string or bareword) at
/// `z[p..]`, the offset after it and whether it was quoted.
fn gobble_word(z: &[u8], p: usize) -> Option<(Vec<u8>, usize, bool)> {
    if is_open_quote(at(z, p)) {
        let (w, n) = dequote_n(&z[p..]);
        Some((w, p + n, true))
    } else {
        let e = skip_bareword(z, p)?;
        Some((z[p..e].to_vec(), e, false))
    }
}

/// `%Q`: the text quoted with single quotes (doubling them).
pub(crate) fn quote_q(z: &str) -> String {
    format!("'{}'", z.replace('\'', "''"))
}

/// `%q`: single quotes doubled.
pub(crate) fn quote_lq(z: &str) -> String {
    z.replace('\'', "''")
}

/// `%w`: double quotes doubled.
pub(crate) fn quote_w(z: &str) -> String {
    z.replace('"', "\"\"")
}

fn lossy(z: &[u8]) -> String {
    String::from_utf8_lossy(z).into_owned()
}

/// `sqlite3_strnicmp(zA, zB, n) == 0` where `zB` is NUL-terminated at its
/// length: compare `n` bytes, the shorter string's NUL included.
fn strnicmp_eq(a: &str, b: &[u8], n: usize) -> bool {
    let a = a.as_bytes();
    for i in 0..n {
        let x = at(a, i).to_ascii_lowercase();
        let y = at(b, i).to_ascii_lowercase();
        if x != y {
            return false;
        }
        if x == 0 {
            return true;
        }
    }
    true
}

/// `sqlite3_value_numeric_type(pVal)==SQLITE_INTEGER ? sqlite3_value_int(pVal)`.
fn value_int_if_integer(v: &Value) -> Option<i32> {
    let mut m = Mem::null();
    m.set_value(v);
    if numeric_type_is_int(&mut m) {
        Some(m.int_value() as i32)
    } else {
        None
    }
}

/// `sqlite3_value_numeric_type(p) == SQLITE_INTEGER` (the value gets the
/// numeric affinity it would get: a TEXT that looks like a number).
pub(crate) fn numeric_type_is_int(m: &mut Mem) -> bool {
    if m.value_type() == 3 {
        m.apply_numeric_affinity(false);
    }
    m.value_type() == 1
}

/// `sqlite3_value_text` of a value (`None` for NULL).
pub(crate) fn value_text(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Text(t) => Some(t.as_bytes().to_vec()),
        Value::Blob(b) => Some(b.clone()),
        Value::Integer(i) => Some(format!("{i}").into_bytes()),
        Value::Real(_) => {
            let mut m = Mem::null();
            m.set_value(v);
            m.stringify(false);
            Some(m.z.clone())
        }
    }
}

impl Fts5Config {
    /// `sqlite3Fts5ConfigErrmsg`.
    pub fn errmsg(&self, msg: String) {
        if self.b_errmsg.get() || self.auth_errmsg.get() {
            *self.err_msg.borrow_mut() = Some(msg);
        }
    }

    /// The result of a method run with `pzErrmsg` pointing at the table's
    /// `zErrMsg` ([`ErrmsgScope`]): an `FTS5_CORRUPT` that came with no
    /// message of its own reaches the statement with the one
    /// `sqlite3Fts5ConfigErrmsg` recorded (`fts5: checksum mismatch …`,
    /// `fts5: corruption on page …`). The recorded message is consumed.
    pub(crate) fn errmsg_result<T>(&self, r: Result<T>) -> Result<T> {
        let msg = self.err_msg.borrow_mut().take();
        match (r, msg) {
            (Err(Error::Corrupt(m)), Some(msg)) if m == GENERIC_CORRUPT => Err(Error::Corrupt(msg)),
            (Err(Error::CorruptCode(m, c)), Some(msg)) if m == GENERIC_CORRUPT => {
                Err(Error::CorruptCode(msg, c))
            }
            (r, _) => r,
        }
    }

    /// `fts5ConfigParseSpecial`.
    fn parse_special(&mut self, z_cmd: &[u8], z_arg: &[u8]) -> core::result::Result<(), String> {
        let n_cmd = z_cmd.len();
        let arg01 = |what: &str| -> core::result::Result<bool, String> {
            if (at(z_arg, 0) != b'0' && at(z_arg, 0) != b'1') || at(z_arg, 1) != 0 {
                Err(format!("malformed {what}=... directive"))
            } else {
                Ok(at(z_arg, 0) == b'1')
            }
        };
        if strnicmp_eq("prefix", z_cmd, n_cmd) {
            let mut p = 0usize;
            let mut b_first = true;
            loop {
                let mut n_pre = 0i32;
                while at(z_arg, p) == b' ' {
                    p += 1;
                }
                if !b_first && at(z_arg, p) == b',' {
                    p += 1;
                    while at(z_arg, p) == b' ' {
                        p += 1;
                    }
                } else if at(z_arg, p) == 0 {
                    break;
                }
                if !at(z_arg, p).is_ascii_digit() {
                    return Err(String::from("malformed prefix=... directive"));
                }
                if self.n_prefix as usize == FTS5_MAX_PREFIX_INDEXES {
                    return Err(format!(
                        "too many prefix indexes (max {FTS5_MAX_PREFIX_INDEXES})"
                    ));
                }
                while at(z_arg, p).is_ascii_digit() && n_pre < 1000 {
                    n_pre = n_pre * 10 + i32::from(at(z_arg, p) - b'0');
                    p += 1;
                }
                if n_pre <= 0 || n_pre >= 1000 {
                    return Err(String::from("prefix length out of range (max 999)"));
                }
                self.a_prefix.push(n_pre);
                self.n_prefix += 1;
                b_first = false;
            }
            return Ok(());
        }
        if strnicmp_eq("tokenize", z_cmd, n_cmd) {
            if self.t.b_has_args {
                return Err(String::from("multiple tokenize=... directives"));
            }
            let mut args: Vec<String> = Vec::new();
            let mut p = Some(0usize);
            while let Some(pp) = p {
                if at(z_arg, pp) == 0 {
                    break;
                }
                let p2 = skip_ws(z_arg, Some(pp)).expect("offset");
                p = if at(z_arg, p2) == b'\'' {
                    skip_literal(z_arg, p2)
                } else {
                    skip_bareword(z_arg, p2)
                };
                if let Some(e) = p {
                    args.push(lossy(&dequote(&z_arg[p2..e])));
                    p = skip_ws(z_arg, Some(e));
                }
            }
            if p.is_none() {
                return Err(String::from("parse error in tokenize directive"));
            }
            self.t.az_arg = args;
            self.t.b_has_args = true;
            return Ok(());
        }
        if strnicmp_eq("content", z_cmd, n_cmd) {
            if self.e_content != FTS5_CONTENT_NORMAL {
                return Err(String::from("multiple content=... directives"));
            }
            if !z_arg.is_empty() {
                self.e_content = FTS5_CONTENT_EXTERNAL;
                self.z_content = Some(format!(
                    "{}.{}",
                    quote_q(&self.z_db),
                    quote_q(&lossy(z_arg))
                ));
            } else {
                self.e_content = FTS5_CONTENT_NONE;
            }
            return Ok(());
        }
        if strnicmp_eq("contentless_delete", z_cmd, n_cmd) {
            self.b_contentless_delete = arg01("contentless_delete")?;
            return Ok(());
        }
        if strnicmp_eq("contentless_unindexed", z_cmd, n_cmd) {
            // (sic) the C message names contentless_delete.
            self.b_contentless_unindexed = arg01("contentless_delete")?;
            return Ok(());
        }
        if strnicmp_eq("content_rowid", z_cmd, n_cmd) {
            if self.z_content_rowid.is_some() {
                return Err(String::from("multiple content_rowid=... directives"));
            }
            self.z_content_rowid = Some(lossy(z_arg));
            return Ok(());
        }
        if strnicmp_eq("columnsize", z_cmd, n_cmd) {
            self.b_columnsize = arg01("columnsize")?;
            return Ok(());
        }
        if strnicmp_eq("locale", z_cmd, n_cmd) {
            self.b_locale = arg01("locale")?;
            return Ok(());
        }
        if strnicmp_eq("detail", z_cmd, n_cmd) {
            // fts5ConfigSetEnum
            let n_enum = z_arg.len();
            let mut i_val = -1;
            for (name, e) in [
                ("none", FTS5_DETAIL_NONE),
                ("full", FTS5_DETAIL_FULL),
                ("columns", FTS5_DETAIL_COLUMNS),
            ] {
                if strnicmp_eq(name, z_arg, n_enum) {
                    if i_val >= 0 {
                        return Err(String::from("malformed detail=... directive"));
                    }
                    i_val = e;
                }
            }
            if i_val < 0 {
                return Err(String::from("malformed detail=... directive"));
            }
            self.e_detail = i_val;
            return Ok(());
        }
        if strnicmp_eq("tokendata", z_cmd, n_cmd) {
            self.b_tokendata = arg01("tokendata")?;
            return Ok(());
        }
        Err(format!("unrecognized option: \"{}\"", lossy(z_cmd)))
    }

    /// `fts5ConfigParseColumn`.
    fn parse_column(
        &mut self,
        z_col: Vec<u8>,
        z_arg: Option<Vec<u8>>,
        b_unindexed: &mut bool,
    ) -> core::result::Result<(), String> {
        let col = lossy(&z_col);
        let mut r = Ok(());
        let mut unindexed = 0u8;
        if col.eq_ignore_ascii_case(FTS5_RANK_NAME) || col.eq_ignore_ascii_case(FTS5_ROWID_NAME) {
            r = Err(format!("reserved fts5 column name: {col}"));
        } else if let Some(a) = z_arg {
            if lossy(&a).eq_ignore_ascii_case("unindexed") {
                unindexed = 1;
                *b_unindexed = true;
            } else {
                r = Err(format!("unrecognized column option: {}", lossy(&a)));
            }
        }
        self.az_col.push(col);
        self.ab_unindexed.push(unindexed);
        self.n_col += 1;
        r
    }

    /// `fts5ConfigMakeExprlist`.
    fn make_exprlist(&mut self) {
        let rowid = self.z_content_rowid.clone().unwrap_or_default();
        let mut buf = format!("T.{}", quote_q(&rowid));
        if self.e_content != FTS5_CONTENT_NONE {
            for i in 0..self.n_col as usize {
                if self.e_content == FTS5_CONTENT_EXTERNAL {
                    buf.push_str(&format!(", T.{}", quote_q(&self.az_col[i])));
                } else if self.e_content == FTS5_CONTENT_NORMAL || self.ab_unindexed[i] != 0 {
                    buf.push_str(&format!(", T.c{i}"));
                } else {
                    buf.push_str(", NULL");
                }
            }
        }
        if self.e_content == FTS5_CONTENT_NORMAL && self.b_locale {
            for i in 0..self.n_col as usize {
                if self.ab_unindexed[i] == 0 {
                    buf.push_str(&format!(", T.l{i}"));
                } else {
                    buf.push_str(", NULL");
                }
            }
        }
        self.z_content_exprlist = buf;
    }

    /// `sqlite3Fts5ConfigParse`: `az_arg` is `[module, db, table, args…]`.
    /// The error is the `*pzErr` message.
    pub fn parse(az_arg: &[&str]) -> core::result::Result<Fts5Config, String> {
        let mut p = Fts5Config {
            i_cookie: -1,
            z_db: String::from(az_arg[1]),
            z_name: String::from(az_arg[2]),
            b_columnsize: true,
            e_detail: FTS5_DETAIL_FULL,
            ..Default::default()
        };
        let mut b_unindexed = false;
        if p.z_name.eq_ignore_ascii_case(FTS5_RANK_NAME) {
            return Err(format!("reserved fts5 table name: {}", p.z_name));
        }
        for z_orig in &az_arg[3.min(az_arg.len())..] {
            let z = z_orig.as_bytes();
            let mut b_option = false;
            let mut cur = gobble_word(z, 0);
            let z_one = cur.as_ref().map(|c| c.0.clone());
            let b_must_be_col = cur.as_ref().is_some_and(|c| c.2);
            let mut pos = cur.as_ref().map(|c| c.1);
            pos = skip_ws(z, pos);
            if let Some(q) = pos
                && at(z, q) == b'='
            {
                b_option = true;
                pos = if b_must_be_col { None } else { Some(q + 1) };
            }
            pos = skip_ws(z, pos);
            let mut z_two = None;
            if let Some(q) = pos
                && at(z, q) != 0
            {
                cur = gobble_word(z, q);
                z_two = cur.as_ref().map(|c| c.0.clone());
                pos = cur.map(|c| c.1);
                if let Some(q) = pos
                    && at(z, q) != 0
                {
                    pos = None;
                }
            }
            if pos.is_none() {
                return Err(format!("parse error in \"{z_orig}\""));
            }
            if b_option {
                p.parse_special(
                    z_one.as_deref().unwrap_or(b""),
                    z_two.as_deref().unwrap_or(b""),
                )?;
            } else {
                p.parse_column(z_one.unwrap_or_default(), z_two, &mut b_unindexed)?;
            }
        }
        if p.b_contentless_delete && p.e_content != FTS5_CONTENT_NONE {
            return Err(String::from(
                "contentless_delete=1 requires a contentless table",
            ));
        }
        if p.b_contentless_delete && !p.b_columnsize {
            return Err(String::from(
                "contentless_delete=1 is incompatible with columnsize=0",
            ));
        }
        if p.b_contentless_unindexed && p.e_content != FTS5_CONTENT_NONE {
            return Err(String::from(
                "contentless_unindexed=1 requires a contentless table",
            ));
        }
        if p.z_content.is_none() {
            let mut z_tail = None;
            if p.e_content == FTS5_CONTENT_NORMAL {
                z_tail = Some("content");
            } else if b_unindexed && p.b_contentless_unindexed {
                p.e_content = FTS5_CONTENT_UNINDEXED;
                z_tail = Some("content");
            } else if p.b_columnsize {
                z_tail = Some("docsize");
            }
            if let Some(t) = z_tail {
                p.z_content = Some(format!(
                    "{}.'{}_{}'",
                    quote_q(&p.z_db),
                    quote_lq(&p.z_name),
                    t
                ));
            }
        }
        if p.z_content_rowid.is_none() {
            p.z_content_rowid = Some(String::from("rowid"));
        }
        p.make_exprlist();
        Ok(p)
    }

    /// `sqlite3Fts5ConfigDeclareVtab`: the `CREATE TABLE` text.
    pub fn declare_vtab(&self) -> String {
        let mut z = String::from("CREATE TABLE x(");
        for (i, c) in self.az_col.iter().enumerate() {
            if i > 0 {
                z.push_str(", ");
            }
            z.push_str(&format!("\"{}\"", quote_w(c)));
        }
        z.push_str(&format!(
            ", \"{}\" BLOB HIDDEN, {} HIDDEN)",
            quote_w(&self.z_name),
            FTS5_RANK_NAME
        ));
        z
    }

    /// `sqlite3Fts5LoadTokenizer` (lazily, as `sqlite3Fts5Tokenize` does).
    pub fn load_tokenizer(&self) -> Result<()> {
        if self.t.tok.borrow().is_some() {
            return Ok(());
        }
        match super::tokenize::create_tokenizer(&self.t.az_arg) {
            Ok((tok, e_pattern)) => {
                *self.t.tok.borrow_mut() = Some(tok);
                self.t.e_pattern.set(e_pattern);
                Ok(())
            }
            Err(e @ Error::Unsupported(_)) => Err(e),
            Err(e) => {
                let msg = match &e {
                    Error::Error(m) if m.starts_with("no such tokenizer") => m.clone(),
                    _ => String::from("error in tokenizer constructor"),
                };
                self.errmsg(msg.clone());
                Err(Error::Error(msg))
            }
        }
    }

    /// `sqlite3Fts5Tokenize`: run the table's tokenizer over `text` (a NULL
    /// text is no tokens), with the current locale.
    pub fn tokenize(&self, flags: i32, text: Option<&[u8]>, x_token: TokenCb<'_>) -> Result<()> {
        let Some(text) = text else {
            return Ok(());
        };
        self.load_tokenizer()?;
        let tok = self.t.tok.borrow();
        let tok = tok.as_ref().expect("tokenizer");
        let locale = self.t.locale.borrow().clone();
        tok.tokenize(flags, text, locale.as_deref(), x_token)
    }

    /// `sqlite3Fts5SetLocale`.
    pub fn set_locale(&self, locale: Option<&[u8]>) {
        *self.t.locale.borrow_mut() = locale.filter(|l| !l.is_empty()).map(<[u8]>::to_vec);
    }

    /// `sqlite3Fts5ClearLocale`.
    pub fn clear_locale(&self) {
        *self.t.locale.borrow_mut() = None;
    }

    /// `sqlite3Fts5ConfigSetValue`: returns `*pbBadkey` (`pb_badkey`
    /// says whether the caller passes one: the secure-delete check).
    pub fn set_value(&mut self, z_key: &str, v: &Value, has_pb_badkey: bool) -> Result<bool> {
        let mut b_badkey = false;
        let k = z_key.to_ascii_lowercase();
        match k.as_str() {
            "pgsz" => {
                let pgsz = value_int_if_integer(v).unwrap_or(0);
                if !(32..=FTS5_MAX_PAGE_SIZE).contains(&pgsz) {
                    b_badkey = true;
                } else {
                    self.pgsz = pgsz;
                }
            }
            "hashsize" => {
                let n = value_int_if_integer(v).unwrap_or(-1);
                if n <= 0 {
                    b_badkey = true;
                } else {
                    self.n_hash_size = n;
                }
            }
            "automerge" => {
                let mut n = value_int_if_integer(v).unwrap_or(-1);
                if !(0..=64).contains(&n) {
                    b_badkey = true;
                } else {
                    if n == 1 {
                        n = FTS5_DEFAULT_AUTOMERGE;
                    }
                    self.n_automerge = n;
                }
            }
            "usermerge" => {
                let n = value_int_if_integer(v).unwrap_or(-1);
                if !(2..=16).contains(&n) {
                    b_badkey = true;
                } else {
                    self.n_usermerge = n;
                }
            }
            "crisismerge" => {
                let mut n = value_int_if_integer(v).unwrap_or(-1);
                if n < 0 {
                    b_badkey = true;
                } else {
                    if n <= 1 {
                        n = FTS5_DEFAULT_CRISISMERGE;
                    }
                    if n >= FTS5_MAX_SEGMENT {
                        n = FTS5_MAX_SEGMENT - 1;
                    }
                    self.n_crisis_merge = n;
                }
            }
            "deletemerge" => {
                let mut n = match value_int_if_integer(v) {
                    Some(n) => n,
                    None => {
                        b_badkey = true;
                        -1
                    }
                };
                if n < 0 {
                    n = FTS5_DEFAULT_DELETE_AUTOMERGE;
                }
                if n > 100 {
                    n = 0;
                }
                self.n_delete_merge = n;
            }
            "rank" => {
                let z_in = value_text(v).map(|b| lossy(&b));
                match parse_rank(z_in.as_deref()) {
                    Some((r, a)) => {
                        self.z_rank = Some(r);
                        self.z_rank_args = a;
                    }
                    None => b_badkey = true,
                }
            }
            "secure-delete" => {
                let b = value_int_if_integer(v).unwrap_or(-1);
                if b < 0 {
                    b_badkey = true;
                } else if b > 0 && self.b_contentless_delete && has_pb_badkey {
                    let msg = String::from(
                        "'secure-delete' may not be used with a contentless_delete=1 table",
                    );
                    self.errmsg(msg.clone());
                    return Err(Error::Error(msg));
                } else {
                    self.b_secure_delete = b != 0;
                }
            }
            "insttoken" => {
                let b = value_int_if_integer(v).unwrap_or(-1);
                if b < 0 {
                    b_badkey = true;
                } else {
                    self.b_insttoken = b != 0;
                }
            }
            _ => b_badkey = true,
        }
        Ok(b_badkey)
    }

    /// The defaults `sqlite3Fts5ConfigLoad` sets before reading `%_config`.
    pub fn load_defaults(&mut self) {
        self.pgsz = FTS5_DEFAULT_PAGE_SIZE;
        self.n_automerge = FTS5_DEFAULT_AUTOMERGE;
        self.n_usermerge = FTS5_DEFAULT_USERMERGE;
        self.n_crisis_merge = FTS5_DEFAULT_CRISISMERGE;
        self.n_hash_size = FTS5_DEFAULT_HASHSIZE;
        self.n_delete_merge = FTS5_DEFAULT_DELETE_AUTOMERGE;
        self.z_rank = None;
        self.z_rank_args = None;
        self.b_secure_delete = false;
        self.b_insttoken = false;
    }

    /// `sqlite3Fts5ConfigLoad` given the `(k, v)` rows of `%_config`.
    pub fn load_rows(&mut self, rows: &[(Value, Value)], i_cookie: i32) -> Result<()> {
        self.load_defaults();
        let mut i_version = 0;
        for (k, v) in rows {
            let z_k = value_text(k).map(|b| lossy(&b)).unwrap_or_default();
            if z_k.eq_ignore_ascii_case("version") {
                let mut m = Mem::null();
                m.set_value(v);
                i_version = m.int_value() as i32;
            } else {
                let _ = self.set_value(&z_k, v, false);
            }
        }
        if i_version != FTS5_CURRENT_VERSION && i_version != FTS5_CURRENT_VERSION_SECUREDELETE {
            let msg = format!(
                "invalid fts5 file format (found {i_version}, expected {FTS5_CURRENT_VERSION} or {FTS5_CURRENT_VERSION_SECUREDELETE}) - run 'rebuild'"
            );
            self.errmsg(msg.clone());
            return Err(Error::Error(msg));
        }
        self.i_version = i_version;
        self.i_cookie = i_cookie;
        Ok(())
    }

    /// A configuration for unit tests: `fts5(<args>)` on table `z_name` of
    /// `main`, with the `%_config` defaults loaded.
    #[cfg(test)]
    pub fn for_test(z_name: &str, args: &[&str]) -> Fts5Config {
        let mut v = alloc::vec!["fts5", "main", z_name];
        v.extend_from_slice(args);
        let mut c = Fts5Config::parse(&v).expect("config");
        c.load_defaults();
        c.i_version = FTS5_CURRENT_VERSION;
        c.i_cookie = 0;
        c
    }
}

/// `fts5ConfigSkipArgs`.
fn skip_args(z: &[u8], p_in: usize) -> Option<usize> {
    let mut p = Some(p_in);
    loop {
        p = skip_ws(z, p);
        p = skip_literal(z, p?);
        p = skip_ws(z, p);
        let q = p?;
        if at(z, q) == b')' {
            break;
        }
        if at(z, q) != b',' {
            return None;
        }
        p = Some(q + 1);
    }
    p
}

/// `sqlite3Fts5ConfigParseRank`: `(zRank, zRankArgs)`, `None` for
/// `SQLITE_ERROR`.
pub(crate) fn parse_rank(z_in: Option<&str>) -> Option<(String, Option<String>)> {
    let z = z_in?.as_bytes();
    let mut p = skip_ws(z, Some(0))?;
    let p_rank = p;
    p = skip_bareword(z, p)?;
    let z_rank = lossy(&z[p_rank..p]);
    p = skip_ws(z, Some(p))?;
    if at(z, p) != b'(' {
        return None;
    }
    p += 1;
    p = skip_ws(z, Some(p))?;
    let p_args = p;
    let mut z_rank_args = None;
    if at(z, p) != b')' {
        let e = skip_args(z, p)?;
        z_rank_args = Some(lossy(&z[p_args..e]));
    }
    Some((z_rank, z_rank_args))
}

/// The text of a constructor argument list for errors (`ToString` helper).
pub(crate) fn args_to_vec(args: &[String]) -> Vec<&str> {
    args.iter().map(|s| s.as_str()).collect()
}

#[allow(dead_code)]
fn _unused(s: &str) -> String {
    s.to_string()
}

/// The message of a code-only `SQLITE_CORRUPT` ([`super::fts5_corrupt`]).
const GENERIC_CORRUPT: &str = "database disk image is malformed";

/// `pConfig->pzErrmsg = &pTab->p.base.zErrMsg` for the length of a
/// method (xFilter, xUpdate, xSync); the previous setting is restored when
/// it drops.
pub(crate) struct ErrmsgScope {
    flag: alloc::rc::Rc<Cell<bool>>,
    was: bool,
}

impl ErrmsgScope {
    /// Point `cfg`'s `pzErrmsg` at the table's error message.
    pub(crate) fn new(cfg: &Fts5Config) -> ErrmsgScope {
        cfg.err_msg.borrow_mut().take();
        Self::set(cfg, true)
    }

    /// Set (or clear) `cfg`'s `pzErrmsg` for the scope.
    pub(crate) fn set(cfg: &Fts5Config, on: bool) -> ErrmsgScope {
        let flag = alloc::rc::Rc::clone(&cfg.auth_errmsg);
        let was = flag.replace(on);
        ErrmsgScope { flag, was }
    }
}

impl Drop for ErrmsgScope {
    fn drop(&mut self) {
        self.flag.set(self.was);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_basic() {
        let c = Fts5Config::for_test("ft", &["a", "b UNINDEXED", "prefix='2,3'", "detail=col"]);
        assert_eq!(c.az_col, ["a", "b"]);
        assert_eq!(c.ab_unindexed, [0, 1]);
        assert_eq!(c.a_prefix, [2, 3]);
        assert_eq!(c.e_detail, FTS5_DETAIL_COLUMNS);
        assert_eq!(c.z_content.as_deref(), Some("'main'.'ft_content'"));
        assert_eq!(c.z_content_exprlist, "T.'rowid', T.c0, T.c1");
        assert_eq!(
            c.declare_vtab(),
            "CREATE TABLE x(\"a\", \"b\", \"ft\" BLOB HIDDEN, rank HIDDEN)"
        );
    }

    #[test]
    fn parse_errors() {
        let e = |a: &[&str]| {
            let mut v = alloc::vec!["fts5", "main", "t"];
            v.extend_from_slice(a);
            Fts5Config::parse(&v).err().unwrap()
        };
        assert_eq!(e(&["rank"]), "reserved fts5 column name: rank");
        assert_eq!(e(&["a", "nosuch=1"]), "unrecognized option: \"nosuch\"");
        assert_eq!(e(&["a", "detail=x"]), "malformed detail=... directive");
        assert_eq!(e(&["a b c"]), "parse error in \"a b c\"");
    }

    #[test]
    fn rank_parse() {
        assert_eq!(
            parse_rank(Some("bm25(10.0, 5.0)")),
            Some((String::from("bm25"), Some(String::from("10.0, 5.0"))))
        );
        assert_eq!(
            parse_rank(Some("bm25()")),
            Some((String::from("bm25"), None))
        );
        assert_eq!(parse_rank(Some("bm25")), None);
    }
}
