//! fts3_tokenizer.c, fts3_tokenizer1.c and fts3_porter.c: the FTS3/FTS4
//! tokenizer interface (`sqlite3_tokenizer_module`), the registry of the
//! built-in tokenizers (`simple`, `porter`, `unicode61`; the oracle is not
//! built with ICU), `sqlite3Fts3InitTokenizer` (the `tokenize=` spec), the
//! `fts3_tokenizer()` SQL function and the `simple` and `porter`
//! tokenizers.
//!
//! The tokenizers work on bytes exactly as the C code does: offsets are
//! byte offsets into the input, and the input may hold any bytes (a NUL
//! included).

use super::unicode::unicode_create;
use crate::error::{Error, Result};
use crate::value::Value;
use crate::vm::vdbe::mem::Mem;
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// One token produced by a tokenizer cursor (`xNext`'s outputs).
#[derive(Debug, Default, Clone)]
pub(crate) struct Fts3Token {
    /// `*ppToken` / `*pnBytes`: the (folded, stemmed) token text.
    pub token: Vec<u8>,
    /// `*piStartOffset`: byte offset of the token's first byte.
    pub i_start: i32,
    /// `*piEndOffset`: byte offset just past the token.
    pub i_end: i32,
    /// `*piPosition`: the token's position.
    pub i_pos: i32,
}

/// A tokenizer instance (`sqlite3_tokenizer` + its module).
pub(crate) trait Fts3Tokenizer: core::fmt::Debug {
    /// `xOpen` on `input`.
    fn open<'a>(&'a self, input: &'a [u8]) -> Result<Box<dyn Fts3TokenizerCursor + 'a>>;
    /// `pModule->iVersion>=1 && pModule->xLanguageid` (false for every
    /// built-in tokenizer).
    fn has_languageid(&self) -> bool {
        false
    }
}

/// An open tokenizer cursor (`sqlite3_tokenizer_cursor`).
pub(crate) trait Fts3TokenizerCursor {
    /// `xLanguageid`.
    fn languageid(&mut self, _i_langid: i32) -> Result<()> {
        Ok(())
    }
    /// `xNext`: `Ok(false)` is `SQLITE_DONE`; on `Ok(true)` `tok` holds the
    /// token, its offsets and its position.
    fn next(&mut self, tok: &mut Fts3Token) -> Result<bool>;
}

/// The built-in tokenizer modules, as registered by `sqlite3Fts3Init`
/// (`sqlite3Fts3HashInsert(pHash, "simple", …)`, …). The lookup is the
/// FTS3 string hash: case-sensitive.
const BUILTIN: [&str; 3] = ["simple", "porter", "unicode61"];

/// Whether `name` is a registered tokenizer (`sqlite3Fts3HashFind`).
pub(crate) fn tokenizer_exists(name: &[u8]) -> bool {
    // The key is the whole value (its length counts): a name with an
    // embedded NUL matches nothing.
    BUILTIN.iter().any(|b| b.as_bytes() == name)
}

/// The bytes of a C string: up to the first NUL.
fn cstr(b: &[u8]) -> &[u8] {
    match b.iter().position(|&c| c == 0) {
        Some(i) => &b[..i],
        None => b,
    }
}

/// `xCreate` of tokenizer `name` with arguments `args`. `Ok(None)` when no
/// such tokenizer is registered; `Err(())` when `xCreate` fails (no
/// message: the callers supply their own).
fn x_create(
    name: &[u8],
    args: &[&[u8]],
) -> Option<core::result::Result<Rc<dyn Fts3Tokenizer>, ()>> {
    let name = cstr(name);
    Some(match name {
        b"simple" => simple_create(args).map(|t| Rc::new(t) as Rc<dyn Fts3Tokenizer>),
        b"porter" => Ok(Rc::new(PorterTokenizer) as Rc<dyn Fts3Tokenizer>),
        b"unicode61" => unicode_create(args).map(|t| Rc::new(t) as Rc<dyn Fts3Tokenizer>),
        _ => return None,
    })
}

/// Create tokenizer `name` (looked up case-sensitively, like the FTS3 hash)
/// with arguments `args`: "unknown tokenizer: NAME" when there is no such
/// tokenizer, "unknown tokenizer" when its `xCreate` fails.
#[allow(dead_code)]
pub(crate) fn create_tokenizer(name: &str, args: &[&str]) -> Result<Rc<dyn Fts3Tokenizer>> {
    let a: Vec<&[u8]> = args.iter().map(|s| s.as_bytes()).collect();
    match x_create(name.as_bytes(), &a) {
        None => Err(Error::Error(format!(
            "unknown tokenizer: {}",
            String::from_utf8_lossy(cstr(name.as_bytes()))
        ))),
        Some(Err(())) => Err(Error::Error(String::from("unknown tokenizer"))),
        Some(Ok(t)) => Ok(t),
    }
}

/// `xCreate` of tokenizer `name` with byte-string arguments, `Err(())` on
/// failure (fts3tokenize's constructor). `None` if there is no such
/// tokenizer.
pub(crate) fn create_tokenizer_raw(
    name: &[u8],
    args: &[&[u8]],
) -> Option<core::result::Result<Rc<dyn Fts3Tokenizer>, ()>> {
    x_create(name, args)
}

/// `sqlite3Fts3IsIdChar`.
pub(crate) fn is_id_char(c: u8) -> bool {
    const IS_FTS_ID_CHAR: [u8; 128] = [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 1x
        0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 2x
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, // 3x
        0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // 4x
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 1, // 5x
        0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // 6x
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, // 7x
    ];
    c & 0x80 != 0 || IS_FTS_ID_CHAR[c as usize] != 0
}

/// `sqlite3Fts3NextToken`: the next token of `z` (a C string: a NUL ends
/// it), as `(start, len)`; `None` when there is none.
pub(crate) fn next_token(z: &[u8]) -> Option<(usize, usize)> {
    let at = |i: usize| z.get(i).copied().unwrap_or(0);
    let mut z1 = 0usize;
    loop {
        let c = at(z1);
        match c {
            0 => return None,
            b'\'' | b'"' | b'`' => {
                // while( *++z2 && (*z2!=c || *++z2==c) );
                let mut z2 = z1;
                loop {
                    z2 += 1;
                    if at(z2) == 0 {
                        break;
                    }
                    if at(z2) != c {
                        continue;
                    }
                    z2 += 1;
                    if at(z2) != c {
                        break;
                    }
                }
                return Some((z1, z2 - z1));
            }
            b'[' => {
                let mut z2 = z1 + 1;
                while at(z2) != 0 && at(z2) != b']' {
                    z2 += 1;
                }
                if at(z2) != 0 {
                    z2 += 1;
                }
                return Some((z1, z2 - z1));
            }
            _ => {
                if is_id_char(c) {
                    let mut z2 = z1 + 1;
                    while is_id_char(at(z2)) && at(z2) != 0 {
                        z2 += 1;
                    }
                    return Some((z1, z2 - z1));
                }
                z1 += 1;
            }
        }
    }
}

/// `sqlite3Fts3Dequote` on a C string held in `z` (the result ends at
/// the first NUL of the input, like the C code's view of the buffer).
pub(crate) fn dequote(z: &[u8]) -> Vec<u8> {
    let z = cstr(z);
    let Some(&q0) = z.first() else {
        return Vec::new();
    };
    if !matches!(q0, b'[' | b'\'' | b'"' | b'`') {
        return z.to_vec();
    }
    let quote = if q0 == b'[' { b']' } else { q0 };
    let mut out = Vec::with_capacity(z.len());
    let mut i = 1;
    while i < z.len() {
        if z[i] == quote {
            if z.get(i + 1) != Some(&quote) {
                break;
            }
            out.push(quote);
            i += 2;
        } else {
            out.push(z[i]);
            i += 1;
        }
    }
    out
}

/// `sqlite3Fts3InitTokenizer`: parse the `tokenize=` spec `z_arg` (the
/// tokenizer name then its arguments, each a [`next_token`] token,
/// dequoted) and create the tokenizer.
pub(crate) fn init_tokenizer(z_arg: &str) -> Result<Rc<dyn Fts3Tokenizer>> {
    // zCopy: the spec as a C string, which the parse cuts up with NULs.
    let mut z_copy: Vec<u8> = cstr(z_arg.as_bytes()).to_vec();
    let z_end = z_copy.len();
    z_copy.push(0);
    let (start, n) = next_token(&z_copy).unwrap_or((0, 0));
    // z[n] = '\0'.
    z_copy[start + n] = 0;
    let name = dequote(&z_copy[start..]);
    if !tokenizer_exists(&name) {
        return Err(Error::Error(format!(
            "unknown tokenizer: {}",
            String::from_utf8_lossy(&name)
        )));
    }
    let mut args: Vec<Vec<u8>> = Vec::new();
    let mut z = start + n + 1;
    while z < z_end {
        let Some((s, n)) = next_token(&z_copy[z..]) else {
            break;
        };
        let s = z + s;
        z_copy[s + n] = 0;
        args.push(dequote(&z_copy[s..]));
        z = s + n + 1;
    }
    let a: Vec<&[u8]> = args.iter().map(|v| v.as_slice()).collect();
    match x_create(&name, &a) {
        Some(Ok(t)) => Ok(t),
        _ => Err(Error::Error(String::from("unknown tokenizer"))),
    }
}

/// `sqlite3_value_text` of a register (`None` for NULL).
pub(crate) fn mem_text(m: &Mem) -> Option<Vec<u8>> {
    match m.to_value() {
        Value::Null => None,
        Value::Text(t) => Some(t.as_bytes().to_vec()),
        Value::Blob(b) => Some(b),
        Value::Integer(i) => Some(format!("{i}").into_bytes()),
        v @ Value::Real(_) => {
            let mut c = Mem::null();
            c.set_value(&v);
            c.stringify(false);
            Some(c.z.clone())
        }
    }
}

/// `fts3TokenizerFunc`: `fts3_tokenizer(NAME)` / `fts3_tokenizer(NAME,
/// PTR)`. The connection does not enable
/// `SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER`, so the module "pointer" is
/// only handed out when NAME is a bound parameter
/// (`sqlite3_value_frombind`): an opaque 8-byte blob naming the built-in
/// module. Registering a module (the two-argument form) is disabled.
pub(crate) fn fts3_tokenizer_func(args: &[Mem], out: &mut Mem) -> Result<()> {
    use crate::vm::vdbe::mem::MEM_FROMBIND;
    out.set_null();
    if args.len() == 2 {
        return Err(Error::Error(String::from("fts3tokenize disabled")));
    }
    let z_name = args.first().and_then(mem_text);
    let found = z_name
        .as_deref()
        .and_then(|z| BUILTIN.iter().position(|b| b.as_bytes() == z));
    let Some(i) = found else {
        let z = match &z_name {
            Some(z) => String::from_utf8_lossy(cstr(z)).into_owned(),
            None => String::new(),
        };
        return Err(Error::Error(format!("unknown tokenizer: {z}")));
    };
    if args[0].flags & MEM_FROMBIND != 0 {
        // sqlite3_result_blob(&pPtr, sizeof(pPtr)).
        out.set_blob(&(i as u64 + 1).to_le_bytes());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// simple (fts3_tokenizer1.c)
// ---------------------------------------------------------------------------

/// `simple_tokenizer`.
#[derive(Debug)]
pub(crate) struct SimpleTokenizer {
    /// `delim[128]`: the ASCII delimiters.
    delim: [bool; 128],
}

/// `fts3_isalnum`.
fn fts3_isalnum(x: u8) -> bool {
    x.is_ascii_digit() || x.is_ascii_uppercase() || x.is_ascii_lowercase()
}

/// `simpleCreate`.
fn simple_create(args: &[&[u8]]) -> core::result::Result<SimpleTokenizer, ()> {
    let mut t = SimpleTokenizer {
        delim: [false; 128],
    };
    if args.len() > 1 {
        for &ch in cstr(args[1]) {
            // UTF-8 delimiters are not supported.
            if ch >= 0x80 {
                return Err(());
            }
            t.delim[ch as usize] = true;
        }
    } else {
        // Non-alphanumeric ASCII characters are delimiters.
        for i in 1..0x80u8 {
            t.delim[i as usize] = !fts3_isalnum(i);
        }
    }
    Ok(t)
}

impl SimpleTokenizer {
    /// `simpleDelim`.
    fn is_delim(&self, c: u8) -> bool {
        c < 0x80 && self.delim[c as usize]
    }
}

/// `simple_tokenizer_cursor`.
struct SimpleCursor<'a> {
    t: &'a SimpleTokenizer,
    p_input: &'a [u8],
    i_offset: usize,
    i_token: i32,
}

impl Fts3Tokenizer for SimpleTokenizer {
    fn open<'a>(&'a self, input: &'a [u8]) -> Result<Box<dyn Fts3TokenizerCursor + 'a>> {
        Ok(Box::new(SimpleCursor {
            t: self,
            p_input: input,
            i_offset: 0,
            i_token: 0,
        }))
    }
}

impl Fts3TokenizerCursor for SimpleCursor<'_> {
    /// `simpleNext`.
    fn next(&mut self, tok: &mut Fts3Token) -> Result<bool> {
        let p = self.p_input;
        let n_bytes = p.len();
        while self.i_offset < n_bytes {
            while self.i_offset < n_bytes && self.t.is_delim(p[self.i_offset]) {
                self.i_offset += 1;
            }
            let i_start = self.i_offset;
            while self.i_offset < n_bytes && !self.t.is_delim(p[self.i_offset]) {
                self.i_offset += 1;
            }
            if self.i_offset > i_start {
                tok.token.clear();
                tok.token.extend(
                    p[i_start..self.i_offset]
                        .iter()
                        .map(|c| c.to_ascii_lowercase()),
                );
                tok.i_start = i_start as i32;
                tok.i_end = self.i_offset as i32;
                tok.i_pos = self.i_token;
                self.i_token += 1;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

// ---------------------------------------------------------------------------
// porter (fts3_porter.c)
// ---------------------------------------------------------------------------

/// `porter_tokenizer`.
#[derive(Debug)]
pub(crate) struct PorterTokenizer;

/// `porter_tokenizer_cursor`.
struct PorterCursor<'a> {
    z_input: &'a [u8],
    i_offset: usize,
    i_token: i32,
}

impl Fts3Tokenizer for PorterTokenizer {
    fn open<'a>(&'a self, input: &'a [u8]) -> Result<Box<dyn Fts3TokenizerCursor + 'a>> {
        Ok(Box::new(PorterCursor {
            z_input: input,
            i_offset: 0,
            i_token: 0,
        }))
    }
}

/// `porterIdChar` (from 0x30).
const PORTER_ID_CHAR: [u8; 80] = [
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, // 3x
    0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // 4x
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 1, // 5x
    0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // 6x
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, // 7x
];

/// `isDelim`.
fn porter_is_delim(ch: u8) -> bool {
    ch & 0x80 == 0 && (ch < 0x30 || PORTER_ID_CHAR[(ch - 0x30) as usize] == 0)
}

impl Fts3TokenizerCursor for PorterCursor<'_> {
    /// `porterNext`.
    fn next(&mut self, tok: &mut Fts3Token) -> Result<bool> {
        let z = self.z_input;
        let n_input = z.len();
        while self.i_offset < n_input {
            while self.i_offset < n_input && porter_is_delim(z[self.i_offset]) {
                self.i_offset += 1;
            }
            let i_start = self.i_offset;
            while self.i_offset < n_input && !porter_is_delim(z[self.i_offset]) {
                self.i_offset += 1;
            }
            if self.i_offset > i_start {
                porter_stemmer(&z[i_start..self.i_offset], &mut tok.token);
                tok.i_start = i_start as i32;
                tok.i_end = self.i_offset as i32;
                tok.i_pos = self.i_token;
                self.i_token += 1;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// `cType`: 0 for vowels, 1 for consonants, 2 for `y`.
const C_TYPE: [u8; 26] = [
    0, 1, 1, 1, 0, 1, 1, 1, 0, 1, 1, 1, 1, 1, 0, 1, 1, 1, 1, 1, 0, 1, 1, 1, 2, 1,
];

/// The reversed word being stemmed: a NUL-terminated buffer and the index
/// of the word's (reversed) first byte.
struct Rev {
    b: [u8; 28],
}

impl Rev {
    #[inline]
    fn at(&self, i: usize) -> u8 {
        self.b.get(i).copied().unwrap_or(0)
    }
    /// `isConsonant`.
    fn is_consonant(&self, z: usize) -> bool {
        let x = self.at(z);
        if x == 0 {
            return false;
        }
        let j = C_TYPE[(x - b'a') as usize];
        if j < 2 {
            return j == 1;
        }
        self.at(z + 1) == 0 || self.is_vowel(z + 1)
    }
    /// `isVowel`.
    fn is_vowel(&self, z: usize) -> bool {
        let x = self.at(z);
        if x == 0 {
            return false;
        }
        let j = C_TYPE[(x - b'a') as usize];
        if j < 2 {
            return j == 0;
        }
        self.is_consonant(z + 1)
    }
    /// `m_gt_0`.
    fn m_gt_0(&self, mut z: usize) -> bool {
        while self.is_vowel(z) {
            z += 1;
        }
        if self.at(z) == 0 {
            return false;
        }
        while self.is_consonant(z) {
            z += 1;
        }
        self.at(z) != 0
    }
    /// `m_eq_1`.
    fn m_eq_1(&self, mut z: usize) -> bool {
        while self.is_vowel(z) {
            z += 1;
        }
        if self.at(z) == 0 {
            return false;
        }
        while self.is_consonant(z) {
            z += 1;
        }
        if self.at(z) == 0 {
            return false;
        }
        while self.is_vowel(z) {
            z += 1;
        }
        if self.at(z) == 0 {
            return true;
        }
        while self.is_consonant(z) {
            z += 1;
        }
        self.at(z) == 0
    }
    /// `m_gt_1`.
    fn m_gt_1(&self, mut z: usize) -> bool {
        while self.is_vowel(z) {
            z += 1;
        }
        if self.at(z) == 0 {
            return false;
        }
        while self.is_consonant(z) {
            z += 1;
        }
        if self.at(z) == 0 {
            return false;
        }
        while self.is_vowel(z) {
            z += 1;
        }
        if self.at(z) == 0 {
            return false;
        }
        while self.is_consonant(z) {
            z += 1;
        }
        self.at(z) != 0
    }
    /// `hasVowel`.
    fn has_vowel(&self, mut z: usize) -> bool {
        while self.is_consonant(z) {
            z += 1;
        }
        self.at(z) != 0
    }
    /// `doubleConsonant`.
    fn double_consonant(&self, z: usize) -> bool {
        self.is_consonant(z) && self.at(z) == self.at(z + 1)
    }
    /// `star_oh`.
    fn star_oh(&self, z: usize) -> bool {
        self.is_consonant(z)
            && self.at(z) != b'w'
            && self.at(z) != b'x'
            && self.at(z) != b'y'
            && self.is_vowel(z + 1)
            && self.is_consonant(z + 2)
    }
    /// `stem`: if the (reversed) word at `*pz` starts with `z_from`, and
    /// `x_cond` holds on what follows, replace it with `z_to` (not
    /// reversed). Returns whether `z_from` matched.
    fn stem(
        &mut self,
        pz: &mut usize,
        z_from: &[u8],
        z_to: &[u8],
        x_cond: Option<fn(&Rev, usize) -> bool>,
    ) -> bool {
        let mut z = *pz;
        let mut f = 0;
        while f < z_from.len() && z_from[f] == self.at(z) {
            z += 1;
            f += 1;
        }
        if f < z_from.len() {
            return false;
        }
        if let Some(c) = x_cond
            && !c(self, z)
        {
            return true;
        }
        for &t in z_to {
            z -= 1;
            self.b[z] = t;
        }
        *pz = z;
        true
    }
}

/// `copy_stemmer`: the word lower-cased; a long word keeps only its first
/// and last 10 bytes (3 if it has a digit).
fn copy_stemmer(z_in: &[u8], out: &mut Vec<u8>) {
    out.clear();
    let mut has_digit = false;
    for &c in z_in {
        if c.is_ascii_uppercase() {
            out.push(c - b'A' + b'a');
        } else {
            if c.is_ascii_digit() {
                has_digit = true;
            }
            out.push(c);
        }
    }
    let mx = if has_digit { 3 } else { 10 };
    let n_in = z_in.len();
    if n_in > mx * 2 {
        let tail: Vec<u8> = out[n_in - mx..].to_vec();
        out.truncate(mx);
        out.extend_from_slice(&tail);
    }
}

type Cond = Option<fn(&Rev, usize) -> bool>;
const M_GT_0: Cond = Some(Rev::m_gt_0);
const M_GT_1: Cond = Some(Rev::m_gt_1);
const HAS_VOWEL: Cond = Some(Rev::has_vowel);

/// `porter_stemmer`: stem `z_in` into `out`.
// The step structure follows the C code (one `case` per suffix letter).
#[allow(clippy::collapsible_match, clippy::collapsible_if)]
pub(crate) fn porter_stemmer(z_in: &[u8], out: &mut Vec<u8>) {
    let n_in = z_in.len();
    // sizeof(zReverse) == 28
    if !(3..28 - 7).contains(&n_in) {
        copy_stemmer(z_in, out);
        return;
    }
    let mut r = Rev { b: [0u8; 28] };
    let mut j = 28 - 6;
    for &c in z_in {
        if c.is_ascii_uppercase() {
            r.b[j] = c + b'a' - b'A';
        } else if c.is_ascii_lowercase() {
            r.b[j] = c;
        } else {
            // A character outside [a-zA-Z]: fall back to the copy stemmer.
            copy_stemmer(z_in, out);
            return;
        }
        j -= 1;
    }
    let mut z = j + 1;

    // Step 1a
    if r.at(z) == b's'
        && !r.stem(&mut z, b"sess", b"ss", None)
        && !r.stem(&mut z, b"sei", b"i", None)
        && !r.stem(&mut z, b"ss", b"ss", None)
    {
        z += 1;
    }

    // Step 1b
    let z2 = z;
    if r.stem(&mut z, b"dee", b"ee", M_GT_0) {
        // Nothing: the work was all in the test.
    } else if (r.stem(&mut z, b"gni", b"", HAS_VOWEL) || r.stem(&mut z, b"de", b"", HAS_VOWEL))
        && z != z2
    {
        if r.stem(&mut z, b"ta", b"ate", None)
            || r.stem(&mut z, b"lb", b"ble", None)
            || r.stem(&mut z, b"zi", b"ize", None)
        {
            // Nothing: the work was all in the test.
        } else if r.double_consonant(z) && r.at(z) != b'l' && r.at(z) != b's' && r.at(z) != b'z' {
            z += 1;
        } else if r.m_eq_1(z) && r.star_oh(z) {
            z -= 1;
            r.b[z] = b'e';
        }
    }

    // Step 1c
    if r.at(z) == b'y' && r.has_vowel(z + 1) {
        r.b[z] = b'i';
    }

    // Step 2
    match r.at(z + 1) {
        b'a' => {
            if !r.stem(&mut z, b"lanoita", b"ate", M_GT_0) {
                r.stem(&mut z, b"lanoit", b"tion", M_GT_0);
            }
        }
        b'c' => {
            if !r.stem(&mut z, b"icne", b"ence", M_GT_0) {
                r.stem(&mut z, b"icna", b"ance", M_GT_0);
            }
        }
        b'e' => {
            r.stem(&mut z, b"rezi", b"ize", M_GT_0);
        }
        b'g' => {
            r.stem(&mut z, b"igol", b"log", M_GT_0);
        }
        b'l' => {
            if !r.stem(&mut z, b"ilb", b"ble", M_GT_0)
                && !r.stem(&mut z, b"illa", b"al", M_GT_0)
                && !r.stem(&mut z, b"iltne", b"ent", M_GT_0)
                && !r.stem(&mut z, b"ile", b"e", M_GT_0)
            {
                r.stem(&mut z, b"ilsuo", b"ous", M_GT_0);
            }
        }
        b'o' => {
            if !r.stem(&mut z, b"noitazi", b"ize", M_GT_0)
                && !r.stem(&mut z, b"noita", b"ate", M_GT_0)
            {
                r.stem(&mut z, b"rota", b"ate", M_GT_0);
            }
        }
        b's' => {
            if !r.stem(&mut z, b"msila", b"al", M_GT_0)
                && !r.stem(&mut z, b"ssenevi", b"ive", M_GT_0)
                && !r.stem(&mut z, b"ssenluf", b"ful", M_GT_0)
            {
                r.stem(&mut z, b"ssensuo", b"ous", M_GT_0);
            }
        }
        b't' => {
            if !r.stem(&mut z, b"itila", b"al", M_GT_0) && !r.stem(&mut z, b"itivi", b"ive", M_GT_0)
            {
                r.stem(&mut z, b"itilib", b"ble", M_GT_0);
            }
        }
        _ => {}
    }

    // Step 3
    match r.at(z) {
        b'e' => {
            if !r.stem(&mut z, b"etaci", b"ic", M_GT_0) && !r.stem(&mut z, b"evita", b"", M_GT_0) {
                r.stem(&mut z, b"ezila", b"al", M_GT_0);
            }
        }
        b'i' => {
            r.stem(&mut z, b"itici", b"ic", M_GT_0);
        }
        b'l' => {
            if !r.stem(&mut z, b"laci", b"ic", M_GT_0) {
                r.stem(&mut z, b"luf", b"", M_GT_0);
            }
        }
        b's' => {
            r.stem(&mut z, b"ssen", b"", M_GT_0);
        }
        _ => {}
    }

    // Step 4
    match r.at(z + 1) {
        b'a' => {
            if r.at(z) == b'l' && r.m_gt_1(z + 2) {
                z += 2;
            }
        }
        b'c' => {
            if r.at(z) == b'e'
                && r.at(z + 2) == b'n'
                && (r.at(z + 3) == b'a' || r.at(z + 3) == b'e')
                && r.m_gt_1(z + 4)
            {
                z += 4;
            }
        }
        b'e' => {
            if r.at(z) == b'r' && r.m_gt_1(z + 2) {
                z += 2;
            }
        }
        b'i' => {
            if r.at(z) == b'c' && r.m_gt_1(z + 2) {
                z += 2;
            }
        }
        b'l' => {
            if r.at(z) == b'e'
                && r.at(z + 2) == b'b'
                && (r.at(z + 3) == b'a' || r.at(z + 3) == b'i')
                && r.m_gt_1(z + 4)
            {
                z += 4;
            }
        }
        b'n' => {
            if r.at(z) == b't' {
                if r.at(z + 2) == b'a' {
                    if r.m_gt_1(z + 3) {
                        z += 3;
                    }
                } else if r.at(z + 2) == b'e'
                    && !r.stem(&mut z, b"tneme", b"", M_GT_1)
                    && !r.stem(&mut z, b"tnem", b"", M_GT_1)
                {
                    r.stem(&mut z, b"tne", b"", M_GT_1);
                }
            }
        }
        b'o' => {
            if r.at(z) == b'u' {
                if r.m_gt_1(z + 2) {
                    z += 2;
                }
            } else if r.at(z + 3) == b's' || r.at(z + 3) == b't' {
                r.stem(&mut z, b"noi", b"", M_GT_1);
            }
        }
        b's' => {
            if r.at(z) == b'm' && r.at(z + 2) == b'i' && r.m_gt_1(z + 3) {
                z += 3;
            }
        }
        b't' => {
            if !r.stem(&mut z, b"eta", b"", M_GT_1) {
                r.stem(&mut z, b"iti", b"", M_GT_1);
            }
        }
        b'u' => {
            if r.at(z) == b's' && r.at(z + 2) == b'o' && r.m_gt_1(z + 3) {
                z += 3;
            }
        }
        b'v' | b'z' => {
            if r.at(z) == b'e' && r.at(z + 2) == b'i' && r.m_gt_1(z + 3) {
                z += 3;
            }
        }
        _ => {}
    }

    // Step 5a
    if r.at(z) == b'e' {
        if r.m_gt_1(z + 1) || (r.m_eq_1(z + 1) && !r.star_oh(z + 1)) {
            z += 1;
        }
    }

    // Step 5b
    if r.m_gt_1(z) && r.at(z) == b'l' && r.at(z + 1) == b'l' {
        z += 1;
    }

    // Flip the reversed word back into forward order.
    out.clear();
    let mut e = z;
    while r.at(e) != 0 {
        e += 1;
    }
    out.extend(r.b[z..e].iter().rev());
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn toks(t: &dyn Fts3Tokenizer, s: &[u8]) -> Vec<(Vec<u8>, i32, i32, i32)> {
        let mut c = t.open(s).unwrap();
        let mut tok = Fts3Token::default();
        let mut out = Vec::new();
        while c.next(&mut tok).unwrap() {
            out.push((tok.token.clone(), tok.i_start, tok.i_end, tok.i_pos));
        }
        out
    }

    fn stem(w: &str) -> String {
        let mut o = Vec::new();
        porter_stemmer(w.as_bytes(), &mut o);
        String::from_utf8(o).unwrap()
    }

    #[test]
    fn porter_words() {
        for (w, s) in [
            ("caresses", "caress"),
            ("ponies", "poni"),
            ("ties", "ti"),
            ("agreed", "agre"),
            ("plastered", "plaster"),
            ("motoring", "motor"),
            ("hopping", "hop"),
            ("filing", "file"),
            ("happy", "happi"),
            ("relational", "relat"),
            ("generalizations", "gener"),
            ("controll", "control"),
            ("x1234567", "x12567"),
            ("ABCdef12345678", "abc678"),
            ("aaaaaaaaaaaaaaaaaaaaaaaaaaaa", "aaaaaaaaaaaaaaaaaaaa"),
            ("abcdefghijklmnopqrstuvwxyz0123", "abc123"),
        ] {
            assert_eq!(stem(w), s, "{w}");
        }
    }

    #[test]
    fn simple_and_spec() {
        let t = init_tokenizer("simple").unwrap();
        assert_eq!(
            toks(&*t, b"Hello, World"),
            vec![(b"hello".to_vec(), 0, 5, 0), (b"world".to_vec(), 7, 12, 1)]
        );
        let t = create_tokenizer("simple", &["x", "y"]).unwrap();
        assert_eq!(toks(&*t, b"axbyc d").len(), 2);
        assert!(init_tokenizer("Porter").is_err());
        let e = init_tokenizer("nosuch arg").unwrap_err();
        assert_eq!(e, Error::Error(String::from("unknown tokenizer: nosuch")));
        let e = init_tokenizer("unicode61 \"bad=arg\"").unwrap_err();
        assert_eq!(e, Error::Error(String::from("unknown tokenizer")));
        assert!(init_tokenizer("'unicode61' \"remove_diacritics=2\" 'tokenchars=-'").is_ok());
        assert!(init_tokenizer("").is_err());
    }

    #[test]
    fn next_token_quotes() {
        assert_eq!(next_token(b"  'a''b' c"), Some((2, 6)));
        assert_eq!(next_token(b"[x y] z"), Some((0, 5)));
        assert_eq!(next_token(b"  ,"), None);
        assert_eq!(dequote(b"'a''b'"), b"a'b".to_vec());
        assert_eq!(dequote(b"[a]]"), b"a]".to_vec());
        assert_eq!(dequote(b"[a] b"), b"a".to_vec());
    }
}
