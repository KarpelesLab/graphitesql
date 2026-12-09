//! fts5_aux.c: the built-in auxiliary functions `highlight()`,
//! `snippet()`, `bm25()` and `fts5_get_locale()`, written against the
//! `Fts5ExtensionApi` ([`Fts5ExtApi`], implemented by the table's cursor in
//! `super::table`).
//!
//! One structural difference from C: the tokenizer callbacks of
//! `highlight()` / `snippet()` read phrase instances (`xInst`) while
//! `xTokenize` runs, which the borrow checker does not allow through one
//! `&mut dyn Fts5ExtApi`. The instances (and their phrase sizes) are read
//! up front instead; `xInst` cannot fail once `xInstCount` succeeded (it
//! serves a cached array), so the output is the same.

use super::tokenize::TokenCb;
use super::{fts5_corrupt, sqlite_range};
use crate::error::{Error, Result};
use crate::vm::vdbe::mem::{MEM_BLOB, MEM_NULL, MEM_STR, Mem};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// `Fts5PhraseIter`: the iterator of `xPhraseFirst` / `xPhraseNext` (and
/// the `*Column` variants) over a copy of the phrase's position list.
#[derive(Debug, Clone, Default)]
pub(crate) struct Fts5PhraseIter {
    /// The list (`a` .. `b`).
    pub data: Vec<u8>,
    /// The read offset (`a - data`).
    pub pos: usize,
}

/// `Fts5ExtensionApi` (version 4) bound to the cursor of the current row
/// (`Fts5Context *pFts`). Errors are the C return codes: `SQLITE_RANGE` is
/// `Error::Error("column index out of range")`.
pub(crate) trait Fts5ExtApi {
    /// `xColumnCount`.
    fn column_count(&self) -> i32;
    /// `xRowCount`.
    fn row_count(&mut self) -> Result<i64>;
    /// `xColumnTotalSize`.
    fn column_total_size(&mut self, i_col: i32) -> Result<i64>;
    /// `xTokenize_v2` (`xTokenize` is `locale == None`), with
    /// `FTS5_TOKENIZE_AUX`.
    fn tokenize(&mut self, text: &[u8], locale: Option<&[u8]>, x_token: TokenCb<'_>) -> Result<()>;
    /// `xPhraseCount`.
    fn phrase_count(&self) -> i32;
    /// `xPhraseSize`.
    fn phrase_size(&self, i_phrase: i32) -> i32;
    /// `xInstCount`.
    fn inst_count(&mut self) -> Result<i32>;
    /// `xInst`: `(iPhrase, iCol, iOff)`.
    fn inst(&mut self, i_idx: i32) -> Result<(i32, i32, i32)>;
    /// `xRowid`.
    fn rowid(&mut self) -> i64;
    /// `xColumnText`: `None` for a NULL pointer (contentless tables, NULL
    /// values).
    fn column_text(&mut self, i_col: i32) -> Result<Option<Vec<u8>>>;
    /// `xColumnSize`.
    fn column_size(&mut self, i_col: i32) -> Result<i32>;
    /// `xQueryPhrase`: `cb` is called for each row matching phrase
    /// `i_phrase`, with the API of that row; it returns `Ok(false)` to
    /// stop (`SQLITE_DONE`).
    fn query_phrase(
        &mut self,
        i_phrase: i32,
        cb: &mut dyn FnMut(&mut dyn Fts5ExtApi) -> Result<bool>,
    ) -> Result<()>;
    /// `xSetAuxdata` (the destructor is the value's `Drop`).
    fn set_auxdata(&mut self, data: Option<Rc<dyn core::any::Any>>);
    /// `xGetAuxdata`.
    fn get_auxdata(&mut self, b_clear: bool) -> Option<Rc<dyn core::any::Any>>;
    /// `xPhraseFirst`: the iterator and the first `(iCol, iOff)` (`(-1,
    /// -1)` when there is none).
    fn phrase_first(&mut self, i_phrase: i32) -> Result<(Fts5PhraseIter, i32, i32)>;
    /// `xPhraseNext`: updates `(*piCol, *piOff)`.
    fn phrase_next(&mut self, iter: &mut Fts5PhraseIter, pi_col: &mut i32, pi_off: &mut i32);
    /// `xPhraseFirstColumn`: the iterator and the first column (-1 when
    /// none).
    fn phrase_first_column(&mut self, i_phrase: i32) -> Result<(Fts5PhraseIter, i32)>;
    /// `xPhraseNextColumn`.
    fn phrase_next_column(&mut self, iter: &mut Fts5PhraseIter, pi_col: &mut i32);
    /// `xQueryToken`.
    fn query_token(&mut self, i_phrase: i32, i_token: i32) -> Result<Vec<u8>>;
    /// `xInstToken`.
    fn inst_token(&mut self, i_idx: i32, i_token: i32) -> Result<Vec<u8>>;
    /// `xColumnLocale`: `None` for no locale.
    fn column_locale(&mut self, i_col: i32) -> Result<Option<Vec<u8>>>;
}

/// An auxiliary function (`fts5_extension_function`): the API of the
/// current row, the trailing arguments (`apVal`, after the table column)
/// and the result register (`sqlite3_context`). An `Err` is the function's
/// `sqlite3_result_error*`.
pub(crate) type AuxFn = fn(&mut dyn Fts5ExtApi, &[Mem], &mut Mem) -> Result<()>;

/// `sqlite3Fts5AuxInit`: the built-in auxiliary functions, by name.
pub(crate) fn builtin_aux_functions() -> &'static [(&'static str, AuxFn)] {
    &[
        ("snippet", fts5_snippet_function),
        ("highlight", fts5_highlight_function),
        ("bm25", fts5_bm25_function),
        ("fts5_get_locale", fts5_get_locale_function),
    ]
}

// ---------------------------------------------------------------------------
// sqlite3_value_* helpers
// ---------------------------------------------------------------------------

/// The bytes of a C string: up to the first NUL.
fn cstr(z: &[u8]) -> &[u8] {
    match z.iter().position(|&c| c == 0) {
        Some(i) => &z[..i],
        None => z,
    }
}

/// `sqlite3_value_text` as a C string (`None` for a NULL pointer).
fn value_text(p_val: &Mem) -> Option<Vec<u8>> {
    let f = p_val.flags;
    let z = if f & MEM_STR != 0 {
        p_val.z.clone()
    } else if f & MEM_NULL != 0 {
        return None;
    } else if f & MEM_BLOB != 0 {
        let mut c = p_val.clone();
        c.expand_blob();
        c.z
    } else if p_val.value_type() == 5 {
        return None;
    } else {
        let mut c = p_val.clone();
        c.stringify(false);
        c.z
    };
    Some(cstr(&z).to_vec())
}

/// `fts5ValueToText`: `sqlite3_value_text`, "" for NULL.
fn fts5_value_to_text(p_val: &Mem) -> Vec<u8> {
    value_text(p_val).unwrap_or_default()
}

/// `fts5ValueClampedInt`: `sqlite3_value_int64` clamped to
/// `[-1, 0x7FFFFFFF]`.
fn fts5_value_clamped_int(p_val: &Mem) -> i32 {
    p_val.int_value().clamp(-1, 0x7FFF_FFFF) as i32
}

/// C `log()` (libm): `-inf` for 0, NaN below.
fn c_log(x: f64) -> f64 {
    if x == 0.0 {
        f64::NEG_INFINITY
    } else {
        crate::util::float::ln(x)
    }
}

// ---------------------------------------------------------------------------
// CInstIter
// ---------------------------------------------------------------------------

/// A phrase instance: `(iPhrase, iCol, iOff, xPhraseSize(iPhrase))`.
type Inst = (i32, i32, i32, i32);

/// `xInstCount` + `xInst` for every instance (see the module doc).
fn load_insts(api: &mut dyn Fts5ExtApi) -> Result<Vec<Inst>> {
    let n_inst = api.inst_count()?;
    let mut a = Vec::with_capacity(n_inst.max(0) as usize);
    for i in 0..n_inst {
        let (ip, ic, io) = api.inst(i)?;
        a.push((ip, ic, io, api.phrase_size(ip)));
    }
    Ok(a)
}

/// `CInstIter`: iterates through the "coalesced phrase instances" of one
/// column of the current row.
#[derive(Debug, Clone)]
struct CInstIter<'a> {
    /// The instances (`xInst`); `nInst` is its length.
    insts: &'a [Inst],
    /// `iCol`: column to search.
    i_col: i32,
    /// `iInst`: next phrase instance index.
    i_inst: usize,
    /// `iStart`: first token in coalesced phrase instance.
    i_start: i32,
    /// `iEnd`: last token in coalesced phrase instance.
    i_end: i32,
}

impl<'a> CInstIter<'a> {
    /// `fts5CInstIterInit`.
    fn init(insts: &'a [Inst], i_col: i32) -> Self {
        let mut it = CInstIter {
            insts,
            i_col,
            i_inst: 0,
            i_start: 0,
            i_end: 0,
        };
        it.next();
        it
    }

    /// `fts5CInstIterNext`.
    fn next(&mut self) {
        self.i_start = -1;
        self.i_end = -1;
        while self.i_inst < self.insts.len() {
            let (_ip, ic, io, n_size) = self.insts[self.i_inst];
            if ic == self.i_col {
                let i_end = io.wrapping_sub(1).wrapping_add(n_size);
                if self.i_start < 0 {
                    self.i_start = io;
                    self.i_end = i_end;
                } else if io <= self.i_end {
                    if i_end > self.i_end {
                        self.i_end = i_end;
                    }
                } else {
                    break;
                }
            }
            self.i_inst += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// highlight()
// ---------------------------------------------------------------------------

/// `HighlightContext`.
#[derive(Debug)]
struct HighlightContext<'a> {
    /// `iRangeStart`: first token to include.
    i_range_start: i32,
    /// `iRangeEnd`: if non-negative, last token to include.
    i_range_end: i32,
    /// `zOpen`: opening highlight (`None`: NULL).
    z_open: Option<&'a [u8]>,
    /// `zClose`: closing highlight (`None`: NULL).
    z_close: Option<&'a [u8]>,
    /// `zIn` / `nIn`: input text.
    z_in: &'a [u8],
    /// `iter`: coalesced instance iterator.
    iter: CInstIter<'a>,
    /// `iPos`: current token offset in `zIn[]`.
    i_pos: i32,
    /// `iOff`: have copied up to this offset in `zIn[]`.
    i_off: i32,
    /// `bOpen`: true if highlight is open.
    b_open: bool,
    /// `zOut`: output value (`None`: NULL, nothing appended yet).
    z_out: Option<Vec<u8>>,
}

impl<'a> HighlightContext<'a> {
    fn new(z_in: &'a [u8], iter: CInstIter<'a>) -> Self {
        HighlightContext {
            i_range_start: 0,
            i_range_end: -1,
            z_open: None,
            z_close: None,
            z_in,
            iter,
            i_pos: 0,
            i_off: 0,
            b_open: false,
            z_out: None,
        }
    }

    /// `fts5HighlightAppend`: append `n` bytes of `z` (`sqlite3_mprintf`'s
    /// `%.*s`: stops at a NUL; `n < 0`: up to the NUL). No-op for NULL.
    fn append(&mut self, z: Option<&[u8]>, n: i32) {
        let Some(z) = z else {
            return;
        };
        let z = cstr(z);
        let n = if n < 0 {
            z.len()
        } else {
            (n as usize).min(z.len())
        };
        self.z_out
            .get_or_insert_with(Vec::new)
            .extend_from_slice(&z[..n]);
    }

    /// `&zIn[iOff]`.
    fn z_in_at(&self, i_off: i32) -> Option<&'a [u8]> {
        let z_in: &'a [u8] = self.z_in;
        Some(z_in.get(i_off.max(0) as usize..).unwrap_or(&[]))
    }

    /// Append `zIn[iOff..iEnd]` (`fts5HighlightAppend(&zIn[iOff], iEnd -
    /// iOff)`).
    fn append_in(&mut self, i_end: i32) {
        let z = self.z_in_at(self.i_off);
        self.append(z, i_end.wrapping_sub(self.i_off));
    }

    /// `fts5HighlightCb`.
    fn cb(&mut self, tflags: i32, i_start_off: i32, i_end_off: i32) {
        if tflags & super::tokenize::FTS5_TOKEN_COLOCATED != 0 {
            return;
        }
        let i_pos = self.i_pos;
        self.i_pos = self.i_pos.wrapping_add(1);

        if self.i_range_end >= 0 {
            if i_pos < self.i_range_start || i_pos > self.i_range_end {
                return;
            }
            if self.i_range_start != 0 && i_pos == self.i_range_start {
                self.i_off = i_start_off;
            }
        }

        // If the parenthesis is open, and this token is not part of the
        // current phrase, and the starting byte offset of this token is
        // past the point that has currently been copied into the output
        // buffer, close the parenthesis.
        if self.b_open
            && (i_pos <= self.iter.i_start || self.iter.i_start < 0)
            && i_start_off > self.i_off
        {
            self.append(self.z_close, -1);
            self.b_open = false;
        }

        // If this is the start of a new phrase, and the highlight is not
        // open: copy text from the input up to the start of the phrase,
        // and open the highlight.
        if i_pos == self.iter.i_start && !self.b_open {
            self.append_in(i_start_off);
            self.append(self.z_open, -1);
            self.i_off = i_start_off;
            self.b_open = true;
        }

        if i_pos == self.iter.i_end {
            if !self.b_open {
                self.append(self.z_open, -1);
                self.b_open = true;
            }
            self.append_in(i_end_off);
            self.i_off = i_end_off;
            self.iter.next();
        }

        if i_pos == self.i_range_end {
            if self.b_open {
                if self.iter.i_start >= 0 && i_pos >= self.iter.i_start {
                    self.append_in(i_end_off);
                    self.i_off = i_end_off;
                }
                self.append(self.z_close, -1);
                self.b_open = false;
            }
            self.append_in(i_end_off);
            self.i_off = i_end_off;
        }
    }

    /// `xTokenize_v2(.., fts5HighlightCb)`.
    fn tokenize(&mut self, api: &mut dyn Fts5ExtApi, locale: Option<&[u8]>) -> Result<()> {
        let z_in = self.z_in;
        api.tokenize(z_in, locale, &mut |tflags, _tok, i_start, i_end| {
            self.cb(tflags, i_start, i_end);
            Ok(())
        })
    }
}

/// `fts5HighlightFunction`: `highlight(tbl, iCol, zOpen, zClose)`.
fn fts5_highlight_function(
    api: &mut dyn Fts5ExtApi,
    ap_val: &[Mem],
    result: &mut Mem,
) -> Result<()> {
    if ap_val.len() != 3 {
        return Err(Error::Error(String::from(
            "wrong number of arguments to function highlight()",
        )));
    }
    let i_col = fts5_value_clamped_int(&ap_val[0]);
    let z_open = value_text(&ap_val[1]);
    let z_close = value_text(&ap_val[2]);
    let z_in = match api.column_text(i_col) {
        Err(e) if e == sqlite_range() => {
            result.set_str(b"");
            return Ok(());
        }
        Err(e) => return Err(e),
        Ok(None) => return Ok(()),
        Ok(Some(z)) => z,
    };
    let insts = load_insts(api)?;
    let mut ctx = HighlightContext::new(&z_in, CInstIter::init(&insts, i_col));
    ctx.z_open = z_open.as_deref();
    ctx.z_close = z_close.as_deref();
    let locale = api.column_locale(i_col)?;
    ctx.tokenize(api, locale.as_deref())?;
    if ctx.b_open {
        ctx.append(ctx.z_close, -1);
    }
    ctx.append_in(z_in.len() as i32);
    result.set_str(ctx.z_out.as_deref().unwrap_or(b""));
    Ok(())
}

// ---------------------------------------------------------------------------
// snippet()
// ---------------------------------------------------------------------------

/// `fts5SentenceFinderCb`: record in `a_first` the tokens that start a
/// sentence (`i_pos` is `Fts5SFinder.iPos`).
fn fts5_sentence_finder_cb(
    a_first: &mut Vec<i32>,
    i_pos: &mut i32,
    z_doc: &[u8],
    tflags: i32,
    i_start_off: i32,
) {
    if tflags & super::tokenize::FTS5_TOKEN_COLOCATED != 0 {
        return;
    }
    if *i_pos > 0 {
        let mut c = 0u8;
        let mut i = i_start_off as i64 - 1;
        while i >= 0 {
            c = z_doc.get(i as usize).copied().unwrap_or(0);
            if c != b' ' && c != b'\t' && c != b'\n' && c != b'\r' {
                break;
            }
            i -= 1;
        }
        if i != i_start_off as i64 - 1 && (c == b'.' || c == b':') {
            a_first.push(*i_pos);
        }
    } else {
        a_first.push(0);
    }
    *i_pos += 1;
}

/// `fts5SnippetScore`: the score of the `n_token` tokens of column `i_col`
/// starting at `i_pos`, and (C: when `piPos` is set) the adjusted start.
fn fts5_snippet_score(
    insts: &[Inst],
    n_docsize: i32,
    a_seen: &mut [u8],
    i_col: i32,
    i_pos: i32,
    n_token: i32,
) -> (i32, i32) {
    let mut i_first: i64 = -1;
    let mut n_score = 0i32;
    let mut i_last: i64 = 0;
    let i_end = i64::from(i_pos) + i64::from(n_token);

    for &(ip, ic, i_off, n_size) in insts {
        if ic == i_col && i_off >= i_pos && i64::from(i_off) < i_end {
            let seen = a_seen.get_mut(ip.max(0) as usize);
            n_score = n_score.wrapping_add(if seen.as_deref() == Some(&1) { 1 } else { 1000 });
            if let Some(s) = seen {
                *s = 1;
            }
            if i_first < 0 {
                i_first = i64::from(i_off);
            }
            i_last = i64::from(i_off) + i64::from(n_size);
        }
    }

    let n_token = i64::from(n_token);
    let mut i_adj = i_first - (n_token - (i_last - i_first)) / 2;
    if i_adj + n_token > i64::from(n_docsize) {
        i_adj = i64::from(n_docsize) - n_token;
    }
    if i_adj < 0 {
        i_adj = 0;
    }
    (n_score, i_adj as i32)
}

/// `fts5SnippetFunction`: `snippet(tbl, iCol, zOpen, zClose, zEllips,
/// nToken)`.
fn fts5_snippet_function(api: &mut dyn Fts5ExtApi, ap_val: &[Mem], result: &mut Mem) -> Result<()> {
    if ap_val.len() != 5 {
        return Err(Error::Error(String::from(
            "wrong number of arguments to function snippet()",
        )));
    }

    let n_col = api.column_count();
    let i_col = fts5_value_clamped_int(&ap_val[0]);
    let z_open = fts5_value_to_text(&ap_val[1]);
    let z_close = fts5_value_to_text(&ap_val[2]);
    let z_ellips = fts5_value_to_text(&ap_val[3]);
    let n_token = ap_val[4].int_value().clamp(0, 64) as i32;

    let mut i_best_col = if i_col >= 0 { i_col } else { 0 };
    let mut i_best_start = 0i32;
    let mut n_best_score = 0i32;
    let mut n_col_size = 0i32;
    let n_phrase = api.phrase_count();
    let mut a_seen = vec![0u8; n_phrase.max(0) as usize];
    let insts = load_insts(api)?;
    let mut a_first: Vec<i32> = Vec::new();

    for i in 0..n_col {
        if i_col >= 0 && i_col != i {
            continue;
        }
        let mut i_pos = 0i32;
        a_first.clear();
        let z_doc = api.column_text(i)?.unwrap_or_default();
        let locale = api.column_locale(i)?;
        api.tokenize(
            &z_doc,
            locale.as_deref(),
            &mut |tflags, _tok, i_start, _i_end| {
                fts5_sentence_finder_cb(&mut a_first, &mut i_pos, &z_doc, tflags, i_start);
                Ok(())
            },
        )?;
        let n_docsize = api.column_size(i)?;

        for &(_ip, ic, io, _) in &insts {
            if ic != i {
                continue;
            }
            if io > n_docsize {
                return Err(fts5_corrupt());
            }
            a_seen.fill(0);
            let (n_score, i_adj) =
                fts5_snippet_score(&insts, n_docsize, &mut a_seen, i, io, n_token);
            if n_score > n_best_score {
                n_best_score = n_score;
                i_best_col = i;
                i_best_start = i_adj;
                n_col_size = n_docsize;
            }

            if !a_first.is_empty() && n_docsize > n_token {
                let mut jj = 0usize;
                while jj + 1 < a_first.len() {
                    if a_first[jj + 1] > io {
                        break;
                    }
                    jj += 1;
                }
                if a_first[jj] < io {
                    a_seen.fill(0);
                    let (mut n_score, _) =
                        fts5_snippet_score(&insts, n_docsize, &mut a_seen, i, a_first[jj], n_token);
                    n_score = n_score.wrapping_add(if a_first[jj] == 0 { 120 } else { 100 });
                    if n_score > n_best_score {
                        n_best_score = n_score;
                        i_best_col = i;
                        i_best_start = a_first[jj];
                        n_col_size = n_docsize;
                    }
                }
            }
        }
    }

    let z_in = api.column_text(i_best_col)?;
    if n_col_size == 0 {
        n_col_size = api.column_size(i_best_col)?;
    }
    let mut z_out: Option<Vec<u8>> = None;
    if let Some(z_in) = &z_in {
        let mut ctx = HighlightContext::new(z_in, CInstIter::init(&insts, i_best_col));
        ctx.z_open = Some(&z_open);
        ctx.z_close = Some(&z_close);
        ctx.i_range_start = i_best_start;
        ctx.i_range_end = i_best_start.wrapping_add(n_token).wrapping_sub(1);

        if i_best_start > 0 {
            ctx.append(Some(&z_ellips), -1);
        }

        // Advance iterator ctx.iter so that it points to the first
        // coalesced phrase instance at or following position iBestStart.
        while ctx.iter.i_start >= 0 && ctx.iter.i_start < i_best_start {
            ctx.iter.next();
        }

        let locale = api.column_locale(i_best_col)?;
        ctx.tokenize(api, locale.as_deref())?;
        if ctx.b_open {
            ctx.append(ctx.z_close, -1);
        }
        if ctx.i_range_end >= n_col_size.wrapping_sub(1) {
            ctx.append_in(z_in.len() as i32);
        } else {
            ctx.append(Some(&z_ellips), -1);
        }
        z_out = ctx.z_out;
    }
    match z_out {
        Some(z) => result.set_str(&z),
        None => result.set_null(),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// bm25()
// ---------------------------------------------------------------------------

/// `Fts5Bm25Data`: allocated and populated the first time `bm25()` is
/// called for a query (the per-row `aFreq[]` scratch array is local to
/// each call here).
#[derive(Debug, Clone)]
pub(crate) struct Fts5Bm25Data {
    /// `nPhrase`: number of phrases in query.
    pub n_phrase: i32,
    /// `avgdl`: average number of tokens in each row.
    pub avgdl: f64,
    /// `aIDF`: IDF for each phrase.
    pub a_idf: Vec<f64>,
}

/// `fts5Bm25GetData`: the [`Fts5Bm25Data`] of the current query, computed
/// and stored as the function's auxdata on first use.
fn fts5_bm25_get_data(api: &mut dyn Fts5ExtApi) -> Result<Rc<Fts5Bm25Data>> {
    if let Some(p) = api.get_auxdata(false)
        && let Ok(p) = p.downcast::<Fts5Bm25Data>()
    {
        return Ok(p);
    }
    let n_phrase = api.phrase_count();

    // Calculate the average document length for this FTS5 table.
    let n_row = api.row_count()?;
    let n_token = api.column_total_size(-1)?;
    let avgdl = n_token as f64 / n_row as f64;

    // Calculate an IDF for each phrase in the query.
    let mut a_idf = Vec::with_capacity(n_phrase.max(0) as usize);
    for i in 0..n_phrase {
        let mut n_hit: i64 = 0;
        api.query_phrase(i, &mut |_api| {
            n_hit += 1;
            Ok(true)
        })?;
        // IDF = log( (N - nHit + 0.5) / (nHit + 0.5) ), at least 1e-6.
        let mut idf = c_log((n_row.wrapping_sub(n_hit) as f64 + 0.5) / (n_hit as f64 + 0.5));
        if idf <= 0.0 {
            idf = 1e-6;
        }
        a_idf.push(idf);
    }

    let p = Rc::new(Fts5Bm25Data {
        n_phrase,
        avgdl,
        a_idf,
    });
    api.set_auxdata(Some(p.clone()));
    Ok(p)
}

/// `fts5Bm25Function`: `bm25(tbl, w0, w1, ...)`.
fn fts5_bm25_function(api: &mut dyn Fts5ExtApi, ap_val: &[Mem], result: &mut Mem) -> Result<()> {
    let k1: f64 = 1.2; // Constant "k1" from BM25 formula
    let b: f64 = 0.75; // Constant "b" from BM25 formula

    // Calculate the phrase frequency (symbol "f(qi,D)" in the
    // documentation) for each phrase in the query for the current row.
    let p_data = fts5_bm25_get_data(api)?;
    let mut a_freq = vec![0.0f64; p_data.n_phrase.max(0) as usize];
    let n_inst = api.inst_count()?;
    for i in 0..n_inst {
        let (ip, ic, _io) = api.inst(i)?;
        let w = if ic >= 0 && (ic as usize) < ap_val.len() {
            ap_val[ic as usize].real_value()
        } else {
            1.0
        };
        if let Some(f) = a_freq.get_mut(ip.max(0) as usize) {
            *f += w;
        }
    }

    // Figure out the total size of the current row in tokens.
    let n_tok = api.column_size(-1)?;
    let d = f64::from(n_tok);

    // Determine and return the BM25 score for the current row.
    let mut score = 0.0f64;
    for (idf, &freq) in p_data.a_idf.iter().zip(a_freq.iter()) {
        score += idf * ((freq * (k1 + 1.0)) / (freq + k1 * (1.0 - b + b * d / p_data.avgdl)));
    }
    result.set_real(-score);
    Ok(())
}

// ---------------------------------------------------------------------------
// fts5_get_locale()
// ---------------------------------------------------------------------------

/// `fts5GetLocaleFunction`: `fts5_get_locale(tbl, iCol)`.
fn fts5_get_locale_function(
    api: &mut dyn Fts5ExtApi,
    ap_val: &[Mem],
    result: &mut Mem,
) -> Result<()> {
    if ap_val.len() != 1 {
        return Err(Error::Error(String::from(
            "wrong number of arguments to function fts5_get_locale()",
        )));
    }

    // sqlite3_value_numeric_type()
    let mut v = ap_val[0].clone();
    if v.value_type() == 3 {
        v.apply_numeric_affinity(false);
    }
    if v.value_type() != 1 {
        return Err(Error::Error(String::from(
            "non-integer argument passed to function fts5_get_locale()",
        )));
    }

    let i_col = fts5_value_clamped_int(&v);
    if i_col < 0 || i_col >= api.column_count() {
        return Err(sqlite_range());
    }

    match api.column_locale(i_col)? {
        Some(z_locale) => result.set_str(&z_locale),
        None => result.set_null(),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
