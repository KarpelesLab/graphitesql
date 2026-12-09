//! fts5_tokenize.c: the built-in tokenizers (`unicode61`, `ascii`,
//! `porter`, `trigram`) and `sqlite3Fts5TokenizerPattern`.
//!
//! The tokenizers work on bytes exactly as the C code does: invalid UTF-8
//! is decoded with the `FTS5_READ_UTF8` rules (a stray continuation byte
//! is a codepoint of its own value, overlong / surrogate / U+FFFE-F
//! sequences become U+FFFD), and token offsets are byte offsets.

use super::config::{FTS5_PATTERN_GLOB, FTS5_PATTERN_LIKE, FTS5_PATTERN_NONE};
use super::unicode::{
    FTS5_REMOVE_DIACRITICS_SIMPLE, unicode_ascii, unicode_cat_parse, unicode_category,
    unicode_fold, unicode_isdiacritic,
};
use crate::error::{Error, Result};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// `FTS5_TOKENIZE_QUERY`.
pub(crate) const FTS5_TOKENIZE_QUERY: i32 = 0x0001;
/// `FTS5_TOKENIZE_PREFIX`.
pub(crate) const FTS5_TOKENIZE_PREFIX: i32 = 0x0002;
/// `FTS5_TOKENIZE_DOCUMENT`.
pub(crate) const FTS5_TOKENIZE_DOCUMENT: i32 = 0x0004;
/// `FTS5_TOKENIZE_AUX`.
pub(crate) const FTS5_TOKENIZE_AUX: i32 = 0x0008;
/// `FTS5_TOKEN_COLOCATED`.
pub(crate) const FTS5_TOKEN_COLOCATED: i32 = 0x0001;

/// The `xToken` callback: `(tflags, token, iStart, iEnd)`. An `Err` stops
/// the tokenization and is returned by `xTokenize`.
pub(crate) type TokenCb<'a> = &'a mut dyn FnMut(i32, &[u8], i32, i32) -> Result<()>;

/// A tokenizer instance (`Fts5Tokenizer` + its `fts5_tokenizer_v2`).
pub(crate) trait Fts5Tokenizer: core::fmt::Debug {
    /// `xTokenize`: `flags` is an `FTS5_TOKENIZE_*` mask, `locale` the
    /// locale (`pLocale`/`nLocale`, `None` when not set).
    fn tokenize(
        &self,
        flags: i32,
        text: &[u8],
        locale: Option<&[u8]>,
        x_token: TokenCb<'_>,
    ) -> Result<()>;
}

/// The bytes of a C string argument: up to the first NUL.
fn cstr(s: &str) -> &[u8] {
    let b = s.as_bytes();
    match b.iter().position(|&c| c == 0) {
        Some(i) => &b[..i],
        None => b,
    }
}

/// `sqlite3_stricmp(a, b) == 0` on C strings.
fn stricmp_eq(a: &str, b: &str) -> bool {
    cstr(a).eq_ignore_ascii_case(cstr(b))
}

/// The constructor error (`SQLITE_ERROR` from `xCreate`).
fn ctor_error() -> Error {
    Error::Error(String::from("error in tokenizer constructor"))
}

/// Byte offset as the C `int`.
fn off(i: usize) -> i32 {
    i as i32
}

// ---------------------------------------------------------------------------
// ascii
// ---------------------------------------------------------------------------

/// `aAsciiTokenChar`: the ASCII alphanumerics.
const A_ASCII_TOKEN_CHAR: [u8; 128] = {
    let mut a = [0u8; 128];
    let mut i = 0;
    while i < 128 {
        let c = i as u8;
        if c.is_ascii_alphanumeric() {
            a[i] = 1;
        }
        i += 1;
    }
    a
};

/// `AsciiTokenizer`.
#[derive(Debug, Clone)]
struct AsciiTokenizer {
    /// `aTokenChar`.
    a_token_char: [u8; 128],
}

/// `fts5AsciiAddExceptions`.
fn fts5_ascii_add_exceptions(p: &mut AsciiTokenizer, z_arg: &[u8], b_token_chars: u8) {
    for &c in z_arg {
        if c & 0x80 == 0 {
            p.a_token_char[usize::from(c)] = b_token_chars;
        }
    }
}

/// `fts5AsciiCreate`.
fn fts5_ascii_create(az_arg: &[String]) -> Result<AsciiTokenizer> {
    if !az_arg.len().is_multiple_of(2) {
        return Err(ctor_error());
    }
    let mut p = AsciiTokenizer {
        a_token_char: A_ASCII_TOKEN_CHAR,
    };
    for pair in az_arg.chunks(2) {
        let z_arg = cstr(&pair[1]);
        if stricmp_eq(&pair[0], "tokenchars") {
            fts5_ascii_add_exceptions(&mut p, z_arg, 1);
        } else if stricmp_eq(&pair[0], "separators") {
            fts5_ascii_add_exceptions(&mut p, z_arg, 0);
        } else {
            return Err(ctor_error());
        }
    }
    Ok(p)
}

impl Fts5Tokenizer for AsciiTokenizer {
    /// `fts5AsciiTokenize`.
    fn tokenize(
        &self,
        _flags: i32,
        p_text: &[u8],
        _locale: Option<&[u8]>,
        x_token: TokenCb<'_>,
    ) -> Result<()> {
        let a = &self.a_token_char;
        let n_text = p_text.len();
        let is_sep = |c: u8| c & 0x80 == 0 && a[usize::from(c)] == 0;
        let mut fold: Vec<u8> = Vec::new();
        let mut is = 0usize;
        while is < n_text {
            // Skip any leading divider characters.
            while is < n_text && is_sep(p_text[is]) {
                is += 1;
            }
            if is == n_text {
                break;
            }
            // Count the token characters.
            let mut ie = is + 1;
            while ie < n_text && !is_sep(p_text[ie]) {
                ie += 1;
            }
            // Fold to lower case.
            fold.clear();
            fold.extend(p_text[is..ie].iter().map(|c| c.to_ascii_lowercase()));
            x_token(0, &fold, off(is), off(ie))?;
            is = ie + 1;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// unicode61
// ---------------------------------------------------------------------------

/// `fts5Utf8Trans1`.
const FTS5_UTF8_TRANS1: [u8; 64] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x00, 0x01, 0x02, 0x03, 0x00, 0x01, 0x00, 0x00,
];

/// `FTS5_READ_UTF8`: decode the character at `*pos` (`*pos < z.len()`)
/// and advance past it.
fn fts5_read_utf8(z: &[u8], pos: &mut usize) -> u32 {
    let mut c = u32::from(z[*pos]);
    *pos += 1;
    if c >= 0xc0 {
        c = u32::from(FTS5_UTF8_TRANS1[(c - 0xc0) as usize]);
        while *pos < z.len() && (z[*pos] & 0xc0) == 0x80 {
            c = (c << 6) + u32::from(0x3f & z[*pos]);
            *pos += 1;
        }
        if c < 0x80 || (c & 0xFFFF_F800) == 0xD800 || (c & 0xFFFF_FFFE) == 0xFFFE {
            c = 0xFFFD;
        }
    }
    c
}

/// `FTS5_WRITE_UTF8`.
fn fts5_write_utf8(out: &mut Vec<u8>, c: u32) {
    if c < 0x00080 {
        out.push((c & 0xFF) as u8);
    } else if c < 0x00800 {
        out.push(0xC0 + ((c >> 6) & 0x1F) as u8);
        out.push(0x80 + (c & 0x3F) as u8);
    } else if c < 0x10000 {
        out.push(0xE0 + ((c >> 12) & 0x0F) as u8);
        out.push(0x80 + ((c >> 6) & 0x3F) as u8);
        out.push(0x80 + (c & 0x3F) as u8);
    } else {
        out.push(0xF0 + ((c >> 18) & 0x07) as u8);
        out.push(0x80 + ((c >> 12) & 0x3F) as u8);
        out.push(0x80 + ((c >> 6) & 0x3F) as u8);
        out.push(0x80 + (c & 0x3F) as u8);
    }
}

/// `Unicode61Tokenizer`.
#[derive(Debug, Clone)]
struct Unicode61Tokenizer {
    /// `aTokenChar`: ASCII range token characters.
    a_token_char: [u8; 128],
    /// `eRemoveDiacritic`.
    e_remove_diacritic: i32,
    /// `aiException` (C `int`s, inserted in `u32` order).
    ai_exception: Vec<i32>,
    /// `aCategory`: true for token char categories.
    a_category: [u8; 32],
}

impl Unicode61Tokenizer {
    /// `fts5UnicodeAddExceptions`.
    fn add_exceptions(&mut self, z: &[u8], b_token_chars: u8) {
        let mut pos = 0usize;
        while pos < z.len() {
            let i_code = fts5_read_utf8(z, &mut pos);
            if i_code < 128 {
                self.a_token_char[i_code as usize] = b_token_chars;
            } else {
                let b_token = self.a_category[unicode_category(i_code)];
                if b_token != b_token_chars && !unicode_isdiacritic(i_code) {
                    let i = self
                        .ai_exception
                        .iter()
                        .position(|&e| (e as u32) > i_code)
                        .unwrap_or(self.ai_exception.len());
                    self.ai_exception.insert(i, i_code as i32);
                }
            }
        }
    }

    /// `fts5UnicodeIsException`.
    fn is_exception(&self, i_code: i32) -> bool {
        let a = &self.ai_exception;
        if a.is_empty() {
            return false;
        }
        let mut i_lo = 0i64;
        let mut i_hi = a.len() as i64 - 1;
        while i_hi >= i_lo {
            let i_test = (i_hi + i_lo) / 2;
            let v = a[i_test as usize];
            if i_code == v {
                return true;
            } else if i_code > v {
                i_lo = i_test + 1;
            } else {
                i_hi = i_test - 1;
            }
        }
        false
    }

    /// `fts5UnicodeIsAlnum`.
    fn is_alnum(&self, i_code: u32) -> bool {
        (self.a_category[unicode_category(i_code)] != 0) ^ self.is_exception(i_code as i32)
    }

    /// `unicodeSetCategories`.
    fn set_categories(&mut self, z_cat: &[u8]) -> Result<()> {
        let mut i = 0usize;
        while i < z_cat.len() {
            while i < z_cat.len() && (z_cat[i] == b' ' || z_cat[i] == b'\t') {
                i += 1;
            }
            if i < z_cat.len() && unicode_cat_parse(&z_cat[i..], &mut self.a_category) {
                return Err(ctor_error());
            }
            while i < z_cat.len() && z_cat[i] != b' ' && z_cat[i] != b'\t' {
                i += 1;
            }
        }
        unicode_ascii(&self.a_category, &mut self.a_token_char);
        Ok(())
    }
}

/// `fts5UnicodeCreate`.
fn fts5_unicode_create(az_arg: &[String]) -> Result<Unicode61Tokenizer> {
    if !az_arg.len().is_multiple_of(2) {
        return Err(ctor_error());
    }
    let mut p = Unicode61Tokenizer {
        a_token_char: [0; 128],
        e_remove_diacritic: FTS5_REMOVE_DIACRITICS_SIMPLE,
        ai_exception: Vec::new(),
        a_category: [0; 32],
    };
    // Search for a "categories" argument.
    let mut z_cat: &[u8] = b"L* N* Co";
    for pair in az_arg.chunks(2) {
        if stricmp_eq(&pair[0], "categories") {
            z_cat = cstr(&pair[1]);
        }
    }
    p.set_categories(z_cat)?;
    for pair in az_arg.chunks(2) {
        let z_arg = cstr(&pair[1]);
        if stricmp_eq(&pair[0], "remove_diacritics") {
            match z_arg {
                [c @ (b'0' | b'1' | b'2')] => p.e_remove_diacritic = i32::from(c - b'0'),
                _ => return Err(ctor_error()),
            }
        } else if stricmp_eq(&pair[0], "tokenchars") {
            p.add_exceptions(z_arg, 1);
        } else if stricmp_eq(&pair[0], "separators") {
            p.add_exceptions(z_arg, 0);
        } else if stricmp_eq(&pair[0], "categories") {
            // no-op
        } else {
            return Err(ctor_error());
        }
    }
    Ok(p)
}

impl Fts5Tokenizer for Unicode61Tokenizer {
    /// `fts5UnicodeTokenize`.
    fn tokenize(
        &self,
        _flags: i32,
        p_text: &[u8],
        _locale: Option<&[u8]>,
        x_token: TokenCb<'_>,
    ) -> Result<()> {
        let a = &self.a_token_char;
        let z_term = p_text.len();
        let mut z_csr = 0usize;
        let mut a_fold: Vec<u8> = Vec::with_capacity(64);

        // Each iteration of this loop gobbles up a contiguous run of
        // separators, then the next token.
        loop {
            a_fold.clear();
            let is;
            // Skip any separator characters; `first` is the first token
            // character (`None`: an ASCII one at `z_csr`).
            let first: Option<u32> = loop {
                if z_csr >= z_term {
                    return Ok(());
                }
                if p_text[z_csr] & 0x80 != 0 {
                    // A character outside of the ascii range. Skip past it
                    // if it is a separator character. Or break out of the
                    // loop if it is not.
                    let start = z_csr;
                    let i_code = fts5_read_utf8(p_text, &mut z_csr);
                    if self.is_alnum(i_code) {
                        is = start;
                        break Some(i_code);
                    }
                } else {
                    if a[usize::from(p_text[z_csr])] != 0 {
                        is = z_csr;
                        break None;
                    }
                    z_csr += 1;
                }
            };
            match first {
                // non_ascii_tokenchar:
                Some(i_code) => {
                    let i_code = unicode_fold(i_code, self.e_remove_diacritic);
                    if i_code != 0 {
                        fts5_write_utf8(&mut a_fold, i_code);
                    }
                }
                // ascii_tokenchar:
                None => {
                    a_fold.push(p_text[z_csr].to_ascii_lowercase());
                    z_csr += 1;
                }
            }
            let mut ie = z_csr;

            // Run through the tokenchars. Fold them into the output buffer
            // along the way.
            while z_csr < z_term {
                let c = p_text[z_csr];
                if c & 0x80 != 0 {
                    // A non-ascii-range character. Fold it into the output
                    // buffer if it is a token character, or break out of
                    // the loop if it is not.
                    let i_code = fts5_read_utf8(p_text, &mut z_csr);
                    if self.is_alnum(i_code) || unicode_isdiacritic(i_code) {
                        let i_code = unicode_fold(i_code, self.e_remove_diacritic);
                        if i_code != 0 {
                            fts5_write_utf8(&mut a_fold, i_code);
                        }
                    } else {
                        break;
                    }
                } else if a[usize::from(c)] == 0 {
                    // An ascii-range separator character. End of token.
                    break;
                } else {
                    a_fold.push(c.to_ascii_lowercase());
                    z_csr += 1;
                }
                ie = z_csr;
            }

            // Invoke the token callback.
            x_token(0, &a_fold, off(is), off(ie))?;
        }
    }
}

// ---------------------------------------------------------------------------
// porter
// ---------------------------------------------------------------------------

/// `FTS5_PORTER_MAX_TOKEN`: tokens larger than this (in bytes) are passed
/// through without stemming.
const FTS5_PORTER_MAX_TOKEN: usize = 64;

/// `PorterTokenizer`: the parent tokenizer instance.
#[derive(Debug)]
struct PorterTokenizer {
    /// `pTokenizer` (+ `tokenizer_v2`).
    parent: Box<dyn Fts5Tokenizer>,
}

/// `fts5PorterCreate`.
fn fts5_porter_create(az_arg: &[String]) -> Result<PorterTokenizer> {
    let mut args = az_arg;
    let mut z_base: &str = "unicode61";
    while let Some(a0) = args.first() {
        if stricmp_eq(a0, "porter") {
            args = &args[1..];
        } else {
            z_base = a0;
            break;
        }
    }
    let az2 = if args.is_empty() { args } else { &args[1..] };
    let parent = match locate_builtin(z_base) {
        // xFindTokenizer_v2 fails: SQLITE_ERROR from the constructor.
        None => return Err(ctor_error()),
        Some(Builtin::Porter) => Box::new(fts5_porter_create(az2)?) as Box<dyn Fts5Tokenizer>,
        Some(b) => create_builtin(b, az2)?.0,
    };
    Ok(PorterTokenizer { parent })
}

/// `fts5PorterIsVowel`.
fn fts5_porter_is_vowel(c: u8, b_y_is_vowel: bool) -> bool {
    matches!(c, b'a' | b'e' | b'i' | b'o' | b'u') || (b_y_is_vowel && c == b'y')
}

/// `fts5PorterGobbleVC`.
fn fts5_porter_gobble_vc(z_stem: &[u8], b_prev_cons: bool) -> usize {
    let n_stem = z_stem.len();
    let mut b_cons = b_prev_cons;
    // Scan for a vowel.
    let mut i = 0usize;
    while i < n_stem {
        b_cons = !fts5_porter_is_vowel(z_stem[i], b_cons);
        if !b_cons {
            break;
        }
        i += 1;
    }
    // Scan for a consonant.
    i += 1;
    while i < n_stem {
        b_cons = !fts5_porter_is_vowel(z_stem[i], b_cons);
        if b_cons {
            return i + 1;
        }
        i += 1;
    }
    0
}

/// `fts5Porter_MGt0`: (m > 0).
fn fts5_porter_mgt0(z_stem: &[u8]) -> bool {
    fts5_porter_gobble_vc(z_stem, false) != 0
}

/// `fts5Porter_MGt1`: (m > 1).
fn fts5_porter_mgt1(z_stem: &[u8]) -> bool {
    let n = fts5_porter_gobble_vc(z_stem, false);
    n != 0 && fts5_porter_gobble_vc(&z_stem[n..], true) != 0
}

/// `fts5Porter_MEq1`: (m = 1).
fn fts5_porter_meq1(z_stem: &[u8]) -> bool {
    let n = fts5_porter_gobble_vc(z_stem, false);
    n != 0 && fts5_porter_gobble_vc(&z_stem[n..], true) == 0
}

/// `fts5Porter_Ostar`: (*o).
fn fts5_porter_ostar(z_stem: &[u8]) -> bool {
    let Some(&last) = z_stem.last() else {
        return false;
    };
    if last == b'w' || last == b'x' || last == b'y' {
        return false;
    }
    let mut mask = 0u32;
    let mut b_cons = false;
    for &c in z_stem {
        b_cons = !fts5_porter_is_vowel(c, b_cons);
        mask = ((mask << 1) + u32::from(b_cons)) & 0x0007;
    }
    mask == 0x0005
}

/// `fts5Porter_MGt1_and_S_or_T`: (m > 1 and (*S or *T)).
fn fts5_porter_mgt1_and_s_or_t(z_stem: &[u8]) -> bool {
    matches!(z_stem.last(), Some(b's' | b't')) && fts5_porter_mgt1(z_stem)
}

/// `fts5Porter_Vowel`: (*v*).
fn fts5_porter_vowel(z_stem: &[u8]) -> bool {
    z_stem
        .iter()
        .enumerate()
        .any(|(i, &c)| fts5_porter_is_vowel(c, i > 0))
}

/// A rule condition of the generated porter steps.
#[derive(Clone, Copy)]
enum Cond {
    None,
    MGt0,
    MGt1,
    MGt1SorT,
    Vowel,
}

impl Cond {
    fn test(self, z_stem: &[u8]) -> bool {
        match self {
            Cond::None => true,
            Cond::MGt0 => fts5_porter_mgt0(z_stem),
            Cond::MGt1 => fts5_porter_mgt1(z_stem),
            Cond::MGt1SorT => fts5_porter_mgt1_and_s_or_t(z_stem),
            Cond::Vowel => fts5_porter_vowel(z_stem),
        }
    }
}

/// A rule of the generated steps: `(suffix, condition, output, ret)`.
type Rule = (&'static [u8], Cond, &'static [u8], bool);

/// Apply the first rule (in the order of the generated C code, where each
/// `case` of the switch on `aBuf[nBuf-2]` is an `else if` chain) whose
/// suffix ends the buffer with `nBuf > nSuffix`. Returns the C `ret`.
fn porter_apply(a_buf: &mut [u8], pn_buf: &mut usize, rules: &[Rule]) -> bool {
    let n_buf = *pn_buf;
    if n_buf < 2 {
        // Every rule needs nBuf > 2.
        return false;
    }
    for &(suffix, cond, output, ret) in rules {
        let ns = suffix.len();
        if n_buf > ns && &a_buf[n_buf - ns..n_buf] == suffix {
            if cond.test(&a_buf[..n_buf - ns]) {
                a_buf[n_buf - ns..n_buf - ns + output.len()].copy_from_slice(output);
                *pn_buf = n_buf - ns + output.len();
                return ret;
            }
            return false;
        }
    }
    false
}

/// `fts5PorterStep4`.
const STEP4: &[Rule] = &[
    (b"al", Cond::MGt1, b"", false),
    (b"ance", Cond::MGt1, b"", false),
    (b"ence", Cond::MGt1, b"", false),
    (b"er", Cond::MGt1, b"", false),
    (b"ic", Cond::MGt1, b"", false),
    (b"able", Cond::MGt1, b"", false),
    (b"ible", Cond::MGt1, b"", false),
    (b"ant", Cond::MGt1, b"", false),
    (b"ement", Cond::MGt1, b"", false),
    (b"ment", Cond::MGt1, b"", false),
    (b"ent", Cond::MGt1, b"", false),
    (b"ion", Cond::MGt1SorT, b"", false),
    (b"ou", Cond::MGt1, b"", false),
    (b"ism", Cond::MGt1, b"", false),
    (b"ate", Cond::MGt1, b"", false),
    (b"iti", Cond::MGt1, b"", false),
    (b"ous", Cond::MGt1, b"", false),
    (b"ive", Cond::MGt1, b"", false),
    (b"ize", Cond::MGt1, b"", false),
];

/// `fts5PorterStep1B2`.
const STEP1B2: &[Rule] = &[
    (b"at", Cond::None, b"ate", true),
    (b"bl", Cond::None, b"ble", true),
    (b"iz", Cond::None, b"ize", true),
];

/// `fts5PorterStep2`.
const STEP2: &[Rule] = &[
    (b"ational", Cond::MGt0, b"ate", false),
    (b"tional", Cond::MGt0, b"tion", false),
    (b"enci", Cond::MGt0, b"ence", false),
    (b"anci", Cond::MGt0, b"ance", false),
    (b"izer", Cond::MGt0, b"ize", false),
    (b"logi", Cond::MGt0, b"log", false),
    (b"bli", Cond::MGt0, b"ble", false),
    (b"alli", Cond::MGt0, b"al", false),
    (b"entli", Cond::MGt0, b"ent", false),
    (b"eli", Cond::MGt0, b"e", false),
    (b"ousli", Cond::MGt0, b"ous", false),
    (b"ization", Cond::MGt0, b"ize", false),
    (b"ation", Cond::MGt0, b"ate", false),
    (b"ator", Cond::MGt0, b"ate", false),
    (b"alism", Cond::MGt0, b"al", false),
    (b"iveness", Cond::MGt0, b"ive", false),
    (b"fulness", Cond::MGt0, b"ful", false),
    (b"ousness", Cond::MGt0, b"ous", false),
    (b"aliti", Cond::MGt0, b"al", false),
    (b"iviti", Cond::MGt0, b"ive", false),
    (b"biliti", Cond::MGt0, b"ble", false),
];

/// `fts5PorterStep3`.
const STEP3: &[Rule] = &[
    (b"ical", Cond::MGt0, b"ic", false),
    (b"ness", Cond::MGt0, b"", false),
    (b"icate", Cond::MGt0, b"ic", false),
    (b"iciti", Cond::MGt0, b"ic", false),
    (b"ful", Cond::MGt0, b"", false),
    (b"ative", Cond::MGt0, b"", false),
    (b"alize", Cond::MGt0, b"al", false),
];

/// `fts5PorterStep1B`.
const STEP1B: &[Rule] = &[
    (b"eed", Cond::MGt0, b"ee", false),
    (b"ed", Cond::Vowel, b"", true),
    (b"ing", Cond::Vowel, b"", true),
];

/// `fts5PorterStep1A`.
fn fts5_porter_step1a(a_buf: &[u8], pn_buf: &mut usize) {
    let n_buf = *pn_buf;
    if a_buf[n_buf - 1] == b's' {
        if a_buf[n_buf - 2] == b'e' {
            if (n_buf > 4 && a_buf[n_buf - 4] == b's' && a_buf[n_buf - 3] == b's')
                || (n_buf > 3 && a_buf[n_buf - 3] == b'i')
            {
                *pn_buf = n_buf - 2;
            } else {
                *pn_buf = n_buf - 1;
            }
        } else if a_buf[n_buf - 2] != b's' {
            *pn_buf = n_buf - 1;
        }
    }
}

/// `fts5PorterCb`: stem `p_token` (3..=64 bytes) and pass it on.
fn fts5_porter_stem(p_token: &[u8], a_buf: &mut [u8; FTS5_PORTER_MAX_TOKEN + 64]) -> usize {
    let mut n_buf = p_token.len();
    a_buf[..n_buf].copy_from_slice(p_token);

    // Step 1.
    fts5_porter_step1a(a_buf, &mut n_buf);
    if porter_apply(a_buf, &mut n_buf, STEP1B) && !porter_apply(a_buf, &mut n_buf, STEP1B2) {
        let c = a_buf[n_buf - 1];
        if !fts5_porter_is_vowel(c, false)
            && c != b'l'
            && c != b's'
            && c != b'z'
            && n_buf >= 2
            && c == a_buf[n_buf - 2]
        {
            n_buf -= 1;
        } else if fts5_porter_meq1(&a_buf[..n_buf]) && fts5_porter_ostar(&a_buf[..n_buf]) {
            a_buf[n_buf] = b'e';
            n_buf += 1;
        }
    }

    // Step 1C.
    if a_buf[n_buf - 1] == b'y' && fts5_porter_vowel(&a_buf[..n_buf - 1]) {
        a_buf[n_buf - 1] = b'i';
    }

    // Steps 2 through 4.
    porter_apply(a_buf, &mut n_buf, STEP2);
    porter_apply(a_buf, &mut n_buf, STEP3);
    porter_apply(a_buf, &mut n_buf, STEP4);

    // Step 5a.
    if a_buf[n_buf - 1] == b'e'
        && (fts5_porter_mgt1(&a_buf[..n_buf - 1])
            || (fts5_porter_meq1(&a_buf[..n_buf - 1]) && !fts5_porter_ostar(&a_buf[..n_buf - 1])))
    {
        n_buf -= 1;
    }

    // Step 5b.
    if n_buf > 1
        && a_buf[n_buf - 1] == b'l'
        && a_buf[n_buf - 2] == b'l'
        && fts5_porter_mgt1(&a_buf[..n_buf - 1])
    {
        n_buf -= 1;
    }
    n_buf
}

impl Fts5Tokenizer for PorterTokenizer {
    /// `fts5PorterTokenize`.
    fn tokenize(
        &self,
        flags: i32,
        p_text: &[u8],
        locale: Option<&[u8]>,
        x_token: TokenCb<'_>,
    ) -> Result<()> {
        let mut a_buf = [0u8; FTS5_PORTER_MAX_TOKEN + 64];
        self.parent.tokenize(
            flags,
            p_text,
            locale,
            &mut |tflags, p_token, i_start, i_end| {
                let n_token = p_token.len();
                if !(3..=FTS5_PORTER_MAX_TOKEN).contains(&n_token) {
                    // pass_through:
                    return x_token(tflags, p_token, i_start, i_end);
                }
                let n_buf = fts5_porter_stem(p_token, &mut a_buf);
                x_token(tflags, &a_buf[..n_buf], i_start, i_end)
            },
        )
    }
}

// ---------------------------------------------------------------------------
// trigram
// ---------------------------------------------------------------------------

/// `TrigramTokenizer`.
#[derive(Debug, Clone)]
struct TrigramTokenizer {
    /// `bFold`: true to fold to lower-case.
    b_fold: bool,
    /// `iFoldParam`: parameter to pass to `sqlite3Fts5UnicodeFold()`.
    i_fold_param: i32,
}

/// `fts5TriCreate`.
fn fts5_tri_create(az_arg: &[String]) -> Result<TrigramTokenizer> {
    if !az_arg.len().is_multiple_of(2) {
        return Err(ctor_error());
    }
    let mut p = TrigramTokenizer {
        b_fold: true,
        i_fold_param: 0,
    };
    for pair in az_arg.chunks(2) {
        let z_arg = cstr(&pair[1]);
        if stricmp_eq(&pair[0], "case_sensitive") {
            match z_arg {
                [c @ (b'0' | b'1')] => p.b_fold = *c == b'0',
                _ => return Err(ctor_error()),
            }
        } else if stricmp_eq(&pair[0], "remove_diacritics") {
            match z_arg {
                [c @ (b'0' | b'1' | b'2')] => p.i_fold_param = if *c != b'0' { 2 } else { 0 },
                _ => return Err(ctor_error()),
            }
        } else {
            return Err(ctor_error());
        }
    }
    if p.i_fold_param != 0 && !p.b_fold {
        return Err(ctor_error());
    }
    Ok(p)
}

impl Fts5Tokenizer for TrigramTokenizer {
    /// `fts5TriTokenize`.
    fn tokenize(
        &self,
        _flags: i32,
        p_text: &[u8],
        _locale: Option<&[u8]>,
        x_token: TokenCb<'_>,
    ) -> Result<()> {
        let z_eof = p_text.len();
        let mut z_in = 0usize;
        let mut a_buf: Vec<u8> = Vec::with_capacity(32);
        let mut a_start = [0usize; 3];
        let mut i_code: u32;

        // Populate aBuf[] with the characters for the first trigram.
        for start in a_start.iter_mut() {
            loop {
                *start = z_in;
                if z_in >= z_eof {
                    return Ok(());
                }
                i_code = fts5_read_utf8(p_text, &mut z_in);
                if self.b_fold {
                    i_code = unicode_fold(i_code, self.i_fold_param);
                }
                if i_code != 0 {
                    break;
                }
            }
            fts5_write_utf8(&mut a_buf, i_code);
        }

        loop {
            // Read characters from the input up until the first
            // non-diacritic.
            let mut i_next;
            loop {
                i_next = z_in;
                if z_in >= z_eof {
                    i_code = 0;
                    break;
                }
                i_code = fts5_read_utf8(p_text, &mut z_in);
                if self.b_fold {
                    i_code = unicode_fold(i_code, self.i_fold_param);
                }
                if i_code != 0 {
                    break;
                }
            }

            // Pass the current trigram back to fts5.
            x_token(0, &a_buf, off(a_start[0]), off(i_next))?;
            if i_code == 0 {
                break;
            }

            // Remove the first character from buffer aBuf[]. Append the
            // character with codepoint iCode.
            let mut z1 = 1usize;
            if a_buf[0] >= 0xc0 {
                while z1 < a_buf.len() && (a_buf[z1] & 0xc0) == 0x80 {
                    z1 += 1;
                }
            }
            a_buf.drain(..z1);
            fts5_write_utf8(&mut a_buf, i_code);

            // Update the aStart[] array.
            a_start[0] = a_start[1];
            a_start[1] = a_start[2];
            a_start[2] = i_next;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// The built-in tokenizer modules (`sqlite3Fts5TokenizerInit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Builtin {
    Unicode61,
    Ascii,
    Trigram,
    Porter,
}

/// `fts5LocateTokenizer` over the built-ins (case-insensitive).
fn locate_builtin(z_name: &str) -> Option<Builtin> {
    [
        ("unicode61", Builtin::Unicode61),
        ("ascii", Builtin::Ascii),
        ("trigram", Builtin::Trigram),
        ("porter", Builtin::Porter),
    ]
    .into_iter()
    .find(|(n, _)| stricmp_eq(z_name, n))
    .map(|(_, b)| b)
}

/// `xCreate` of a built-in + `sqlite3Fts5TokenizerPattern`.
fn create_builtin(b: Builtin, az_arg: &[String]) -> Result<(Box<dyn Fts5Tokenizer>, i32)> {
    Ok(match b {
        Builtin::Unicode61 => (Box::new(fts5_unicode_create(az_arg)?), FTS5_PATTERN_NONE),
        Builtin::Ascii => (Box::new(fts5_ascii_create(az_arg)?), FTS5_PATTERN_NONE),
        Builtin::Porter => (Box::new(fts5_porter_create(az_arg)?), FTS5_PATTERN_NONE),
        Builtin::Trigram => {
            let p = fts5_tri_create(az_arg)?;
            let pattern = if p.i_fold_param != 0 {
                FTS5_PATTERN_NONE
            } else if p.b_fold {
                FTS5_PATTERN_LIKE
            } else {
                FTS5_PATTERN_GLOB
            };
            (Box::new(p), pattern)
        }
    })
}

/// `sqlite3Fts5TokenizerPreload`: whether the tokenizer is `trigram`.
pub(crate) fn tokenizer_preload(az_arg: &[String]) -> bool {
    az_arg.first().is_some_and(|a| stricmp_eq(a, "trigram"))
}

/// `fts5LocateTokenizer` + `xCreate` + `sqlite3Fts5TokenizerPattern`:
/// create the tokenizer named by `az_arg[0]` (the default, `unicode61`,
/// when `az_arg` is empty) with arguments `az_arg[1..]`. Returns the
/// instance and its `FTS5_PATTERN_*` (non-zero only for `trigram`).
///
/// Errors: `Error::Error("no such tokenizer: <name>")` for an unknown
/// name; any other error for a failing constructor (the caller reports
/// "error in tokenizer constructor").
pub(crate) fn create_tokenizer(az_arg: &[String]) -> Result<(Box<dyn Fts5Tokenizer>, i32)> {
    let Some(name) = az_arg.first() else {
        return create_builtin(Builtin::Unicode61, &[]);
    };
    match locate_builtin(name) {
        Some(b) => create_builtin(b, &az_arg[1..]),
        None => Err(Error::Error(format!(
            "no such tokenizer: {}",
            String::from_utf8_lossy(cstr(name))
        ))),
    }
}

#[cfg(test)]
pub(crate) mod tests;
