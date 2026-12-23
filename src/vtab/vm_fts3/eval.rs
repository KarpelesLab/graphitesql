//! fts3.c: the evaluation of a full-text query (`fts3EvalStart`,
//! `fts3EvalNext`, NEAR and deferred-token tests, the phrase statistics
//! and position lists the auxiliary functions read), the term lookups
//! (`fts3TermSelect`) and the deferred tokens of fts3_write.c.

use super::doclist::*;
use super::expr::*;
use super::io::*;
use super::segment::*;
use super::table::Fts3Tab;
use super::tokenizer::Fts3Token;
use super::write::{
    PendingList, open_tokenizer, pending_list_append, pending_list_append_varint, value_text,
};
use super::*;
use crate::error::Result;
use crate::value::Value;
use crate::vm::codegen::vtab::VtabCtx;
use alloc::vec;
use alloc::vec::Vec;

/// `MAX_INCR_PHRASE_TOKENS`.
const MAX_INCR_PHRASE_TOKENS: i32 = 4;

/// `Fts3DeferredToken`.
#[derive(Debug, Clone)]
pub(crate) struct DeferredToken {
    /// `iCol`.
    pub i_col: i32,
    /// The token's text (`pToken->z`).
    pub z: Vec<u8>,
    /// `pToken->isPrefix`.
    pub is_prefix: bool,
    /// `pToken->bFirst`.
    pub b_first: bool,
    /// `pList`.
    pub list: Option<PendingList>,
}

/// `struct Fts3Cursor` (the part the evaluation reads and writes).
#[derive(Debug, Default)]
pub(crate) struct Fts3Cursor {
    /// `eSearch`.
    pub e_search: i32,
    /// `isEof`.
    pub is_eof: bool,
    /// `isRequireSeek`.
    pub is_require_seek: bool,
    /// The current row of `pStmt` (`docid, columns…, langid`), if any.
    pub row: Option<Vec<Value>>,
    /// `pExpr`.
    pub expr: Option<ExprTree>,
    /// `iLangid`.
    pub i_langid: i32,
    /// `nPhrase`.
    pub n_phrase: i32,
    /// `pDeferred` (most recent first, as the C list).
    pub deferred: Vec<DeferredToken>,
    /// `iPrevId`.
    pub i_prev_id: i64,
    /// `nWrite`.
    pub n_write: u64,
    /// `bDesc`.
    pub b_desc: bool,
    /// `nRowAvg`.
    pub n_row_avg: i32,
    /// `nDoc`.
    pub n_doc: i64,
    /// `iMinDocid`.
    pub i_min_docid: i64,
    /// `iMaxDocid`.
    pub i_max_docid: i64,
    /// `isMatchinfoNeeded`.
    pub is_matchinfo_needed: bool,
    /// `pMIBuffer`.
    pub mi_buffer: Option<super::snippet::MatchinfoBuffer>,
    // -- port state --
    /// The rows of a full-table scan, and the next one.
    pub scan: Vec<Vec<Value>>,
    /// The index of the next row of `scan`.
    pub scan_next: usize,
    /// `pStmt` when it is the content-row lookup (`bSeekStmt`), for the
    /// authorizer.
    pub seek_stmt: Option<crate::vtab::vm_internal::StmtSlot>,
}

/// Run `f` on the cursor's expression tree (taken out of the cursor for
/// the call).
pub(crate) fn with_tree<R>(
    csr: &mut Fts3Cursor,
    f: impl FnOnce(&mut Fts3Cursor, &mut ExprTree) -> R,
) -> Option<R> {
    let mut t = csr.expr.take()?;
    let r = f(csr, &mut t);
    csr.expr = Some(t);
    Some(r)
}

// ---------------------------------------------------------------------
// The content row
// ---------------------------------------------------------------------

/// `fts3CursorSeek`: load the content row of `iPrevId` (when required).
pub(crate) fn cursor_seek(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
) -> Result<()> {
    if csr.is_require_seek {
        p.auth_seek_take(db, &mut csr.seek_stmt)?;
        let sql = alloc::format!("SELECT {} WHERE rowid = ?", p.z_read_exprlist);
        p.b_lock += 1;
        let ign = core::mem::take(&mut p.auth.seek_ign);
        let r = p.sql_raw_ignoring(db, &sql, &[Value::Integer(csr.i_prev_id)], &ign);
        p.auth.seek_ign = ign;
        p.b_lock -= 1;
        let r = r?;
        csr.is_require_seek = false;
        match r.rows.into_iter().next() {
            Some(row) => csr.row = Some(row),
            None => {
                csr.row = None;
                if p.z_content_tbl.is_none() && csr.n_write == p.n_write {
                    csr.is_eof = true;
                    return Err(corrupt());
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Term lookups
// ---------------------------------------------------------------------

/// `fts3TermSegReaderCursor`.
fn term_seg_reader_cursor(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_langid: i32,
    z_term: &[u8],
    is_prefix: bool,
) -> Result<MultiSegReader> {
    let n_term = z_term.len() as i32;
    if is_prefix {
        for i in 1..p.n_index as usize {
            if p.a_index[i].n_prefix == n_term {
                let mut c = seg_reader_cursor(
                    p,
                    db,
                    i_langid,
                    i as i32,
                    FTS3_SEGCURSOR_ALL,
                    Some(z_term),
                    false,
                    false,
                )?;
                c.b_lookup = true;
                return Ok(c);
            }
        }
        for i in 1..p.n_index as usize {
            if p.a_index[i].n_prefix == n_term + 1 {
                let mut c = seg_reader_cursor(
                    p,
                    db,
                    i_langid,
                    i as i32,
                    FTS3_SEGCURSOR_ALL,
                    Some(z_term),
                    true,
                    false,
                )?;
                seg_reader_cursor_add(
                    p,
                    db,
                    i_langid,
                    0,
                    FTS3_SEGCURSOR_ALL,
                    Some(z_term),
                    false,
                    false,
                    &mut c,
                )?;
                return Ok(c);
            }
        }
    }
    let mut c = seg_reader_cursor(
        p,
        db,
        i_langid,
        0,
        FTS3_SEGCURSOR_ALL,
        Some(z_term),
        is_prefix,
        false,
    )?;
    c.b_lookup = !is_prefix;
    Ok(c)
}

/// `TermSelect` + `fts3TermSelectMerge`.
#[derive(Default)]
struct TermSelect {
    aa_output: [Option<Vec<u8>>; 16],
}

impl TermSelect {
    fn merge(&mut self, b_desc: bool, doclist: &[u8]) -> Result<()> {
        if self.aa_output[0].is_none() {
            self.aa_output[0] = Some(doclist.to_vec());
            return Ok(());
        }
        let mut merge = doclist.to_vec();
        for i_out in 0..16 {
            match self.aa_output[i_out].take() {
                None => {
                    self.aa_output[i_out] = Some(merge);
                    return Ok(());
                }
                Some(o) => {
                    merge = doclist_or_merge(b_desc, &merge, &o)?;
                    if i_out + 1 == 16 {
                        self.aa_output[i_out] = Some(merge);
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    /// `fts3TermSelectFinishMerge`.
    fn finish(mut self, b_desc: bool) -> Result<Option<Vec<u8>>> {
        let mut out: Option<Vec<u8>> = None;
        for i in 0..16 {
            if let Some(o) = self.aa_output[i].take() {
                out = Some(match out {
                    None => o,
                    Some(prev) => doclist_or_merge(b_desc, &o, &prev)?,
                });
            }
        }
        Ok(out)
    }
}

/// `fts3TermSelect`: the doclist of token `i_token` of the phrase of
/// node `n` (its segment reader is consumed).
fn term_select(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    t: &mut ExprTree,
    n: usize,
    i_token: usize,
    i_column: i32,
) -> Result<Option<Vec<u8>>> {
    let tok = &mut t.phrase_mut(n).a_token[i_token];
    let Some(mut segcsr) = tok.segcsr.take() else {
        return Ok(None);
    };
    let filter = SegFilter {
        z_term: Some(tok.z.clone()),
        i_col: i_column,
        flags: FTS3_SEGMENT_IGNORE_EMPTY
            | FTS3_SEGMENT_REQUIRE_POS
            | if tok.is_prefix {
                FTS3_SEGMENT_PREFIX
            } else {
                0
            }
            | if tok.b_first { FTS3_SEGMENT_FIRST } else { 0 }
            | if i_column < p.n_column {
                FTS3_SEGMENT_COLUMN_FILTER
            } else {
                0
            },
    };
    let mut tsc = TermSelect::default();
    seg_reader_start(p, db, &mut segcsr, filter)?;
    while seg_reader_step(p, db, &mut segcsr)? {
        tsc.merge(p.b_desc_idx, &segcsr.a_doclist)?;
    }
    tsc.finish(p.b_desc_idx)
}

// ---------------------------------------------------------------------
// Phrases
// ---------------------------------------------------------------------

/// `fts3EvalAllocateReaders`.
fn allocate_readers(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_langid: i32,
    t: &mut ExprTree,
    node: Option<usize>,
    n_token: &mut i32,
    n_or: &mut i32,
) -> Result<()> {
    let Some(n) = node else { return Ok(()) };
    if t.nodes[n].e_type == FTSQUERY_PHRASE {
        let nt = t.phrase(n).a_token.len();
        *n_token += nt as i32;
        for i in 0..nt {
            let (z, is_prefix) = {
                let tok = &t.phrase(n).a_token[i];
                (tok.z.clone(), tok.is_prefix)
            };
            let c = term_seg_reader_cursor(p, db, i_langid, &z, is_prefix)?;
            t.phrase_mut(n).a_token[i].segcsr = Some(c);
        }
        t.phrase_mut(n).i_doclist_token = -1;
    } else {
        if t.nodes[n].e_type == FTSQUERY_OR {
            *n_or += 1;
        }
        let (l, r) = (t.nodes[n].left, t.nodes[n].right);
        allocate_readers(p, db, i_langid, t, l, n_token, n_or)?;
        allocate_readers(p, db, i_langid, t, r, n_token, n_or)?;
    }
    Ok(())
}

/// `fts3EvalPhraseMergeToken`.
fn phrase_merge_token(p: &Fts3Tab, ph: &mut Fts3Phrase, i_token: i32, list: Option<Vec<u8>>) {
    match list {
        None => {
            ph.doclist.a_all = None;
        }
        Some(l) => {
            if ph.i_doclist_token < 0 {
                ph.doclist.a_all = Some(l);
            } else if ph.doclist.a_all.is_none() {
                // (the list is dropped)
            } else {
                let cur = ph.doclist.a_all.take().unwrap_or_default();
                let (left, mut right, n_diff) = if ph.i_doclist_token < i_token {
                    (cur, l, i_token - ph.i_doclist_token)
                } else {
                    (l, cur, ph.i_doclist_token - i_token)
                };
                doclist_phrase_merge(p.b_desc_idx, n_diff, &left, &mut right);
                ph.doclist.a_all = Some(right);
            }
        }
    }
    if i_token > ph.i_doclist_token {
        ph.i_doclist_token = i_token;
    }
}

/// `fts3EvalPhraseLoad`.
fn phrase_load(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    t: &mut ExprTree,
    n: usize,
) -> Result<()> {
    let nt = t.phrase(n).a_token.len();
    let i_column = t.phrase(n).i_column;
    for i in 0..nt {
        if t.phrase(n).a_token[i].segcsr.is_some() {
            let l = term_select(p, db, t, n, i, i_column)?;
            phrase_merge_token(p, t.phrase_mut(n), i as i32, l);
        }
    }
    Ok(())
}

/// `fts3EvalDeferredPhrase`.
fn deferred_phrase(csr: &Fts3Cursor, t: &mut ExprTree, n: usize) {
    let i_prev_id = csr.i_prev_id;
    let ph = t.phrase_mut(n);
    let mut a_poslist: Option<Vec<u8>> = None;
    let mut i_prev: i32 = -1;
    for i_token in 0..ph.a_token.len() {
        let Some(di) = ph.a_token[i_token].deferred else {
            continue;
        };
        let list = deferred_token_list(&csr.deferred[di]);
        match list {
            None => {
                ph.doclist.p_list = None;
                ph.doclist.n_list = 0;
                return;
            }
            Some(l) => match a_poslist.take() {
                None => a_poslist = Some(l),
                Some(prev) => {
                    let mut out = Vec::new();
                    let mut p1 = 0;
                    let mut p2 = 0;
                    poslist_phrase_merge(
                        &mut out,
                        i_token as i32 - i_prev,
                        false,
                        true,
                        &prev,
                        &mut p1,
                        &l,
                        &mut p2,
                    );
                    if out.is_empty() {
                        ph.doclist.p_list = None;
                        ph.doclist.n_list = 0;
                        return;
                    }
                    a_poslist = Some(out);
                }
            },
        }
        i_prev = i_token as i32;
    }
    if i_prev >= 0 {
        let a = a_poslist.unwrap_or_default();
        let n_max_undeferred = ph.i_doclist_token;
        if n_max_undeferred < 0 {
            let n = a.len();
            let mut v = a;
            v.extend_from_slice(&[0; FTS3_BUFFER_PADDING]);
            ph.doclist.p_list = Some(PList::Own(v));
            ph.doclist.n_list = n;
            ph.doclist.i_docid = i_prev_id;
        } else {
            let cur = ph.doclist.list_copy().unwrap_or_default();
            let (p1b, p2b, n_distance) = if n_max_undeferred > i_prev {
                (a.clone(), cur, n_max_undeferred - i_prev)
            } else {
                (cur, a.clone(), i_prev - n_max_undeferred)
            };
            let mut out = Vec::new();
            let mut x1 = 0;
            let mut x2 = 0;
            if poslist_phrase_merge(
                &mut out, n_distance, false, true, &p1b, &mut x1, &p2b, &mut x2,
            ) {
                let n = out.len();
                out.extend_from_slice(&[0; FTS3_BUFFER_PADDING]);
                ph.doclist.p_list = Some(PList::Own(out));
                ph.doclist.n_list = n;
            } else {
                ph.doclist.p_list = None;
                ph.doclist.n_list = 0;
            }
        }
    }
}

/// `fts3EvalPhraseStart`.
fn phrase_start(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &Fts3Cursor,
    t: &mut ExprTree,
    b_opt_ok: bool,
    n: usize,
) -> Result<()> {
    let ph = t.phrase(n);
    let n_token = ph.n_token();
    let mut b_incr_ok =
        b_opt_ok && csr.b_desc == p.b_desc_idx && n_token <= MAX_INCR_PHRASE_TOKENS && n_token > 0;
    let mut b_have_incr = false;
    for tok in &ph.a_token {
        if !b_incr_ok {
            break;
        }
        if tok.b_first || tok.segcsr.as_ref().is_some_and(|s| !s.b_lookup) {
            b_incr_ok = false;
        }
        if tok.segcsr.is_some() {
            b_have_incr = true;
        }
    }
    if b_incr_ok && b_have_incr {
        let i_col = if ph.i_column >= p.n_column {
            -1
        } else {
            ph.i_column
        };
        for i in 0..n_token as usize {
            let z = t.phrase(n).a_token[i].z.clone();
            if let Some(mut c) = t.phrase_mut(n).a_token[i].segcsr.take() {
                let r = msr_incr_start(p, db, &mut c, i_col, &z);
                t.phrase_mut(n).a_token[i].segcsr = Some(c);
                r?;
            }
        }
        t.phrase_mut(n).b_incr = true;
    } else {
        phrase_load(p, db, t, n)?;
        t.phrase_mut(n).b_incr = false;
    }
    Ok(())
}

/// `fts3EvalDlPhraseNext`.
fn dl_phrase_next(p: &Fts3Tab, dl: &mut Fts3Doclist, eof: &mut bool) {
    let n_all = dl.n_all();
    let p_iter = match dl.p_next_docid {
        Some(x) => Some(x),
        None => dl.a_all.as_ref().map(|_| 0),
    };
    match p_iter {
        Some(mut it) if it < n_all => {
            let a = dl.a_all.as_ref().expect("aAll");
            let (d, k) = get_varint(a, it);
            it += k;
            if !p.b_desc_idx || dl.p_next_docid.is_none() {
                dl.i_docid = dl.i_docid.wrapping_add(d);
            } else {
                dl.i_docid = dl.i_docid.wrapping_sub(d);
            }
            let start = it;
            poslist_copy(None, a, &mut it);
            dl.n_list = it - start;
            dl.p_list = Some(PList::All(start));
            while it < n_all && a[it] == 0 {
                it += 1;
            }
            dl.p_next_docid = Some(it);
            *eof = false;
        }
        _ => *eof = true,
    }
}

/// `TokenDoclist`.
#[derive(Default, Clone)]
struct TokenDoclist {
    b_ignore: bool,
    i_docid: i64,
    list: Option<Vec<u8>>,
}

/// `incrPhraseTokenNext`.
fn incr_phrase_token_next(
    p: &Fts3Tab,
    ph: &mut Fts3Phrase,
    i_token: usize,
    td: &mut TokenDoclist,
    eof: &mut bool,
) {
    if ph.i_doclist_token == i_token as i32 {
        dl_phrase_next(p, &mut ph.doclist, eof);
        td.list = ph.doclist.list_copy();
        if let Some(l) = td.list.as_mut() {
            l.truncate(ph.doclist.n_list);
        }
        td.i_docid = ph.doclist.i_docid;
    } else if let Some(c) = ph.a_token[i_token].segcsr.as_mut() {
        match msr_incr_next(p, c) {
            Some((d, l, _)) => {
                td.i_docid = d;
                td.list = Some(l);
            }
            None => {
                td.list = None;
                *eof = true;
            }
        }
    } else {
        td.b_ignore = true;
    }
}

/// `fts3EvalIncrPhraseNext`.
fn incr_phrase_next(p: &Fts3Tab, csr: &Fts3Cursor, ph: &mut Fts3Phrase, pb_eof: &mut bool) {
    let mut eof = false;
    let n_token = ph.a_token.len();
    if n_token == 1 {
        match ph.a_token[0]
            .segcsr
            .as_mut()
            .and_then(|c| msr_incr_next(p, c))
        {
            Some((d, l, src)) => {
                ph.doclist.i_docid = d;
                let n = l.len();
                let mut v = l;
                v.push(0);
                v.extend_from_slice(&[0; FTS3_BUFFER_PADDING]);
                ph.doclist.p_list = Some(match src {
                    Some((i_idx, off)) => PList::Seg(v, i_idx, off),
                    None => PList::Own(v),
                });
                ph.doclist.n_list = n;
            }
            None => {
                ph.doclist.p_list = None;
                eof = true;
            }
        }
    } else {
        let desc = csr.b_desc;
        let mut a: Vec<TokenDoclist> = vec![TokenDoclist::default(); n_token];
        while !eof {
            let mut b_max_set = false;
            let mut i_max = 0i64;
            let mut i = 0;
            while i < n_token && !eof {
                incr_phrase_token_next(p, ph, i, &mut a[i], &mut eof);
                if !a[i].b_ignore && (!b_max_set || docid_cmp(desc, i_max, a[i].i_docid) < 0) {
                    i_max = a[i].i_docid;
                    b_max_set = true;
                }
                i += 1;
            }
            let mut i = 0;
            while i < n_token {
                while !eof && !a[i].b_ignore && docid_cmp(desc, a[i].i_docid, i_max) < 0 {
                    incr_phrase_token_next(p, ph, i, &mut a[i], &mut eof);
                    if docid_cmp(desc, a[i].i_docid, i_max) > 0 {
                        i_max = a[i].i_docid;
                        i = 0;
                    }
                }
                i += 1;
            }
            if !eof {
                let last = a[n_token - 1].list.clone().unwrap_or_default();
                let mut doclist = last.clone();
                doclist.push(0);
                doclist.extend_from_slice(&[0; FTS3_BUFFER_PADDING]);
                let mut n_list = 0usize;
                let mut i = 0;
                while i < n_token - 1 {
                    if !a[i].b_ignore {
                        let l = a[i].list.clone().unwrap_or_default();
                        let mut lp = l;
                        lp.extend_from_slice(&[0; FTS3_BUFFER_PADDING]);
                        let mut out = Vec::new();
                        let mut x1 = 0;
                        let mut x2 = 0;
                        let n_dist = (n_token - 1 - i) as i32;
                        let res = poslist_phrase_merge(
                            &mut out, n_dist, false, true, &lp, &mut x1, &doclist, &mut x2,
                        );
                        // The output overwrites aDoclist in place.
                        for (k, b) in out.iter().enumerate() {
                            doclist[k] = *b;
                        }
                        if !res {
                            break;
                        }
                        n_list = out.len();
                    }
                    i += 1;
                }
                if i == n_token - 1 {
                    ph.doclist.i_docid = i_max;
                    ph.doclist.p_list = Some(PList::Own(doclist));
                    ph.doclist.n_list = n_list;
                    break;
                }
            }
        }
    }
    *pb_eof = eof;
}

/// `fts3EvalPhraseNext`.
fn phrase_next(p: &Fts3Tab, csr: &Fts3Cursor, ph: &mut Fts3Phrase, eof: &mut bool) {
    if ph.b_incr {
        incr_phrase_next(p, csr, ph, eof);
    } else if csr.b_desc != p.b_desc_idx && ph.doclist.n_all() > 0 {
        let a = ph.doclist.a_all.clone().unwrap_or_default();
        let mut n_list = ph.doclist.n_list;
        doclist_prev(
            p.b_desc_idx,
            &a,
            &mut ph.doclist.p_next_docid,
            &mut ph.doclist.i_docid,
            &mut n_list,
            eof,
        );
        ph.doclist.n_list = n_list;
        ph.doclist.p_list = ph.doclist.p_next_docid.map(PList::All);
    } else {
        dl_phrase_next(p, &mut ph.doclist, eof);
    }
}

/// `fts3EvalStartReaders`.
fn start_readers(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &Fts3Cursor,
    t: &mut ExprTree,
    node: Option<usize>,
) -> Result<()> {
    let Some(n) = node else { return Ok(()) };
    if t.nodes[n].e_type == FTSQUERY_PHRASE {
        let ph = t.phrase(n);
        if !ph.a_token.is_empty() {
            let all_deferred = ph.a_token.iter().all(|tk| tk.deferred.is_some());
            t.nodes[n].b_deferred = all_deferred;
        }
        phrase_start(p, db, csr, t, true, n)?;
    } else {
        let (l, r) = (t.nodes[n].left, t.nodes[n].right);
        start_readers(p, db, csr, t, l)?;
        start_readers(p, db, csr, t, r)?;
        let bl = l.is_some_and(|x| t.nodes[x].b_deferred);
        let br = r.is_some_and(|x| t.nodes[x].b_deferred);
        t.nodes[n].b_deferred = bl && br;
    }
    Ok(())
}

/// `Fts3TokenAndCost`.
#[derive(Clone)]
struct TokenAndCost {
    node: usize,
    i_token: usize,
    /// `pToken` is set (not yet visited by fts3EvalSelectDeferred).
    live: bool,
    root: Option<usize>,
    n_ovfl: i32,
    i_col: i32,
}

/// `fts3EvalTokenCosts`.
fn token_costs(
    p: &Fts3Tab,
    db: &VtabCtx<'_, '_>,
    t: &ExprTree,
    root: Option<usize>,
    n: usize,
    tc: &mut Vec<TokenAndCost>,
    or: &mut Vec<usize>,
) -> Result<()> {
    let e = &t.nodes[n];
    if e.e_type == FTSQUERY_PHRASE {
        let ph = t.phrase(n);
        for (i, tok) in ph.a_token.iter().enumerate() {
            let n_ovfl = match &tok.segcsr {
                Some(c) => msr_ovfl(p, db, c)?,
                None => 0,
            };
            tc.push(TokenAndCost {
                node: n,
                i_token: i,
                live: true,
                root,
                n_ovfl,
                i_col: ph.i_column,
            });
        }
    } else if e.e_type != FTSQUERY_NOT {
        let (l, r) = (e.left.expect("left"), e.right.expect("right"));
        let mut root = root;
        if e.e_type == FTSQUERY_OR {
            root = Some(l);
            or.push(l);
        }
        token_costs(p, db, t, root, l, tc, or)?;
        if e.e_type == FTSQUERY_OR {
            root = Some(r);
            or.push(r);
        }
        token_costs(p, db, t, root, r, tc, or)?;
    }
    Ok(())
}

/// `fts3EvalAverageDocsize`.
fn average_docsize(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>, csr: &mut Fts3Cursor) -> Result<i32> {
    if csr.n_row_avg == 0 {
        let r = p.sql(db, SQL_SELECT_STAT, &[Value::Integer(0)])?;
        let a = match r.rows.first().map(|row| row.first().cloned()) {
            Some(Some(Value::Blob(b))) => b,
            _ => return Err(corrupt()),
        };
        let end = a.len();
        let mut q = 0usize;
        let mut n_doc = 0i64;
        let mut n_byte = 0i64;
        if !a.is_empty() {
            let (d, k) = get_varint_bounded(&a, q, end);
            n_doc = d;
            q += k;
            while q < end {
                let (b, k) = get_varint_bounded(&a, q, end);
                n_byte = b;
                q += k;
            }
        }
        if n_doc <= 0 || n_byte <= 0 {
            return Err(corrupt());
        }
        csr.n_doc = n_doc;
        let pg = p.n_pgsz as u64;
        csr.n_row_avg = (((n_byte as u64 / n_doc as u64) + pg) / pg) as i32;
        if csr.n_row_avg <= 0 {
            return Err(corrupt());
        }
    }
    Ok(csr.n_row_avg)
}

/// `fts3EvalSelectDeferred`.
fn select_deferred(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    t: &mut ExprTree,
    root: Option<usize>,
    tc: &mut [TokenAndCost],
) -> Result<()> {
    if p.z_content_tbl.is_some() {
        return Ok(());
    }
    let mut n_ovfl = 0;
    let mut n_token = 0;
    for x in tc.iter() {
        if x.root == root {
            n_ovfl += x.n_ovfl;
            n_token += 1;
        }
    }
    if n_ovfl == 0 || n_token < 2 {
        return Ok(());
    }
    let n_doc_size = average_docsize(p, db, csr)?;
    let mut n_min_est: i32 = 0;
    let mut n_load4: i32 = 1;
    for ii in 0..n_token {
        let mut best: Option<usize> = None;
        for (i, x) in tc.iter().enumerate() {
            if x.live && x.root == root && best.is_none_or(|b| x.n_ovfl < tc[b].n_ovfl) {
                best = Some(i);
            }
        }
        let Some(bi) = best else { break };
        let x = tc[bi].clone();
        if ii != 0
            && i64::from(x.n_ovfl)
                >= i64::from((n_min_est + (n_load4 / 4) - 1) / (n_load4 / 4))
                    * i64::from(n_doc_size)
        {
            defer_token(csr, t, x.node, x.i_token, x.i_col);
            t.phrase_mut(x.node).a_token[x.i_token].segcsr = None;
        } else {
            if ii < 12 {
                n_load4 *= 4;
            }
            let ph_ntok = t.phrase(x.node).n_token();
            if ii == 0 || (ph_ntok > 1 && ii != n_token - 1) {
                let l = term_select(p, db, t, x.node, x.i_token, x.i_col)?;
                phrase_merge_token(p, t.phrase_mut(x.node), x.i_token as i32, l);
                let n_count = doclist_count_docids(t.phrase(x.node).doclist.a_all.as_deref());
                if ii == 0 || n_count < n_min_est {
                    n_min_est = n_count;
                }
            }
        }
        tc[bi].live = false;
    }
    Ok(())
}

/// `fts3EvalStart`.
pub(crate) fn eval_start(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
) -> Result<()> {
    with_tree(csr, |csr, t| -> Result<()> {
        let mut n_token = 0;
        let mut n_or = 0;
        let root = t.root;
        allocate_readers(p, db, csr.i_langid, t, root, &mut n_token, &mut n_or)?;
        if n_token > 1 && p.b_fts4 {
            let mut tc = Vec::new();
            let mut or = Vec::new();
            if let Some(r) = root {
                token_costs(p, db, t, None, r, &mut tc, &mut or)?;
            }
            select_deferred(p, db, csr, t, None, &mut tc)?;
            for o in or {
                select_deferred(p, db, csr, t, Some(o), &mut tc)?;
            }
        }
        start_readers(p, db, csr, t, root)
    })
    .unwrap_or(Ok(()))
}

/// `fts3EvalInvalidatePoslist`.
fn invalidate_poslist(ph: &mut Fts3Phrase) {
    ph.doclist.p_list = None;
    ph.doclist.n_list = 0;
}

/// `fts3EvalNearTrim`: returns whether positions survive; `poslist` /
/// `n_token` become the phrase's.
fn near_trim(
    n_near: i32,
    poslist: &mut Vec<u8>,
    n_token: &mut i32,
    ph: &mut Fts3Phrase,
) -> Result<bool> {
    let n_param1 = n_near + ph.n_token();
    let n_param2 = n_near + *n_token;
    let Some(right) = ph.doclist.list_copy() else {
        return Ok(false);
    };
    let mut out = Vec::new();
    let mut p1 = 0usize;
    let mut p2 = 0usize;
    let res = poslist_near_merge(
        &mut out, n_param1, n_param2, poslist, &mut p1, &right, &mut p2,
    )?;
    if res {
        let n_new = out.len() as isize - 1;
        ph.doclist.write_list(&out);
        if n_new >= 0 && n_new as usize <= ph.doclist.n_list {
            let n_old = ph.doclist.n_list;
            ph.doclist.n_list = n_new as usize;
            // memset(&pList[nNew], 0, nList - nNew)
            let save_n = ph.doclist.n_list;
            let zeros = vec![0u8; n_old - n_new as usize];
            let mut img = out[..n_new as usize].to_vec();
            img.extend_from_slice(&zeros);
            ph.doclist.write_list(&img);
            ph.doclist.n_list = save_n;
            ph.mirror_list(n_old.max(out.len()));
        } else {
            ph.mirror_list(out.len());
        }
        *poslist = ph.doclist.list_copy().unwrap_or_default();
        *n_token = ph.n_token();
    }
    Ok(res)
}

/// `fts3EvalNextRow`.
pub(crate) fn next_row(
    p: &mut Fts3Tab,
    csr: &Fts3Cursor,
    t: &mut ExprTree,
    n: usize,
) -> Result<()> {
    if t.nodes[n].b_eof {
        return Ok(());
    }
    let desc = csr.b_desc;
    t.nodes[n].b_start = true;
    match t.nodes[n].e_type {
        FTSQUERY_NEAR | FTSQUERY_AND => {
            let l = t.nodes[n].left.expect("left");
            let r = t.nodes[n].right.expect("right");
            if t.nodes[l].b_deferred {
                next_row(p, csr, t, r)?;
                t.nodes[n].i_docid = t.nodes[r].i_docid;
                t.nodes[n].b_eof = t.nodes[r].b_eof;
            } else if t.nodes[r].b_deferred {
                next_row(p, csr, t, l)?;
                t.nodes[n].i_docid = t.nodes[l].i_docid;
                t.nodes[n].b_eof = t.nodes[l].b_eof;
            } else {
                next_row(p, csr, t, l)?;
                next_row(p, csr, t, r)?;
                while !t.nodes[l].b_eof && !t.nodes[r].b_eof {
                    let diff = docid_cmp(desc, t.nodes[l].i_docid, t.nodes[r].i_docid);
                    if diff == 0 {
                        break;
                    }
                    if diff < 0 {
                        next_row(p, csr, t, l)?;
                    } else {
                        next_row(p, csr, t, r)?;
                    }
                }
                t.nodes[n].i_docid = t.nodes[l].i_docid;
                t.nodes[n].b_eof = t.nodes[l].b_eof || t.nodes[r].b_eof;
                if t.nodes[n].e_type == FTSQUERY_NEAR && t.nodes[n].b_eof {
                    if t.phrase(r).doclist.a_all.is_some() {
                        while !t.nodes[r].b_eof {
                            let ph = t.phrase_mut(r);
                            ph.doclist.zero_list();
                            ph.mirror_list(ph.doclist.n_list);
                            next_row(p, csr, t, r)?;
                        }
                    }
                    if t.nodes[l]
                        .phrase
                        .as_ref()
                        .is_some_and(|ph| ph.doclist.a_all.is_some())
                    {
                        while !t.nodes[l].b_eof {
                            let ph = t.phrase_mut(l);
                            ph.doclist.zero_list();
                            ph.mirror_list(ph.doclist.n_list);
                            next_row(p, csr, t, l)?;
                        }
                    }
                    t.nodes[r].b_eof = true;
                    t.nodes[l].b_eof = true;
                }
            }
        }
        FTSQUERY_OR => {
            let l = t.nodes[n].left.expect("left");
            let r = t.nodes[n].right.expect("right");
            let i_cmp = docid_cmp(desc, t.nodes[l].i_docid, t.nodes[r].i_docid);
            if t.nodes[r].b_eof || (!t.nodes[l].b_eof && i_cmp < 0) {
                next_row(p, csr, t, l)?;
            } else if t.nodes[l].b_eof || i_cmp > 0 {
                next_row(p, csr, t, r)?;
            } else {
                next_row(p, csr, t, l)?;
                next_row(p, csr, t, r)?;
            }
            t.nodes[n].b_eof = t.nodes[l].b_eof && t.nodes[r].b_eof;
            let i_cmp = docid_cmp(desc, t.nodes[l].i_docid, t.nodes[r].i_docid);
            t.nodes[n].i_docid = if t.nodes[r].b_eof || (!t.nodes[l].b_eof && i_cmp < 0) {
                t.nodes[l].i_docid
            } else {
                t.nodes[r].i_docid
            };
        }
        FTSQUERY_NOT => {
            let l = t.nodes[n].left.expect("left");
            let r = t.nodes[n].right.expect("right");
            if !t.nodes[r].b_start {
                next_row(p, csr, t, r)?;
            }
            next_row(p, csr, t, l)?;
            if !t.nodes[l].b_eof {
                while !t.nodes[r].b_eof
                    && docid_cmp(desc, t.nodes[l].i_docid, t.nodes[r].i_docid) > 0
                {
                    next_row(p, csr, t, r)?;
                }
            }
            t.nodes[n].i_docid = t.nodes[l].i_docid;
            t.nodes[n].b_eof = t.nodes[l].b_eof;
        }
        _ => {
            let mut eof = false;
            {
                let ph = t.phrase_mut(n);
                invalidate_poslist(ph);
                phrase_next(p, csr, ph, &mut eof);
            }
            t.nodes[n].b_eof = eof;
            t.nodes[n].i_docid = t.phrase(n).doclist.i_docid;
        }
    }
    Ok(())
}

/// `fts3EvalNearTest`.
fn near_test(t: &mut ExprTree, n: usize) -> Result<bool> {
    let mut res = true;
    let e = &t.nodes[n];
    let is_root = e.e_type == FTSQUERY_NEAR
        && e.parent
            .is_none_or(|par| t.nodes[par].e_type != FTSQUERY_NEAR);
    if is_root {
        let mut q = n;
        while let Some(l) = t.nodes[q].left {
            q = l;
        }
        let mut poslist = t.phrase(q).doclist.list_copy().unwrap_or_default();
        let mut n_token = t.phrase(q).n_token();
        let mut it = t.nodes[q].parent;
        while res {
            let Some(pp) = it else { break };
            if t.nodes[pp].e_type != FTSQUERY_NEAR {
                break;
            }
            let n_near = t.nodes[pp].n_near;
            let r = t.nodes[pp].right.expect("right");
            res = near_trim(n_near, &mut poslist, &mut n_token, t.phrase_mut(r))?;
            it = t.nodes[pp].parent;
        }
        let r = t.nodes[n].right.expect("right");
        let mut poslist = t.phrase(r).doclist.list_copy().unwrap_or_default();
        let mut n_token = t.phrase(r).n_token();
        let mut it = t.nodes[n].left;
        while res {
            let Some(q) = it else { break };
            let par = t.nodes[q].parent.expect("parent");
            let n_near = t.nodes[par].n_near;
            let target = if t.nodes[q].e_type == FTSQUERY_NEAR {
                t.nodes[q].right.expect("right")
            } else {
                q
            };
            res = near_trim(n_near, &mut poslist, &mut n_token, t.phrase_mut(target))?;
            it = t.nodes[q].left;
        }
    }
    Ok(res)
}

/// `fts3EvalTestExpr`.
fn test_expr(csr: &Fts3Cursor, t: &mut ExprTree, n: usize) -> Result<bool> {
    let b_hit;
    match t.nodes[n].e_type {
        FTSQUERY_NEAR | FTSQUERY_AND => {
            let l = t.nodes[n].left.expect("left");
            let r = t.nodes[n].right.expect("right");
            b_hit = test_expr(csr, t, l)? && test_expr(csr, t, r)? && near_test(t, n)?;
            let e = &t.nodes[n];
            if !b_hit
                && e.e_type == FTSQUERY_NEAR
                && e.parent
                    .is_none_or(|par| t.nodes[par].e_type != FTSQUERY_NEAR)
            {
                let mut q = n;
                while t.nodes[q].phrase.is_none() {
                    let rr = t.nodes[q].right.expect("right");
                    if t.nodes[rr].i_docid == csr.i_prev_id {
                        invalidate_poslist(t.phrase_mut(rr));
                    }
                    q = t.nodes[q].left.expect("left");
                }
                if t.nodes[q].i_docid == csr.i_prev_id {
                    invalidate_poslist(t.phrase_mut(q));
                }
            }
        }
        FTSQUERY_OR => {
            let l = t.nodes[n].left.expect("left");
            let r = t.nodes[n].right.expect("right");
            let h1 = test_expr(csr, t, l)?;
            let h2 = test_expr(csr, t, r)?;
            b_hit = h1 || h2;
        }
        FTSQUERY_NOT => {
            let l = t.nodes[n].left.expect("left");
            let r = t.nodes[n].right.expect("right");
            b_hit = test_expr(csr, t, l)? && !test_expr(csr, t, r)?;
        }
        _ => {
            let e = &t.nodes[n];
            if !csr.deferred.is_empty()
                && (e.b_deferred
                    || (e.i_docid == csr.i_prev_id && t.phrase(n).doclist.p_list.is_some()))
            {
                if t.nodes[n].b_deferred {
                    invalidate_poslist(t.phrase_mut(n));
                }
                deferred_phrase(csr, t, n);
                b_hit = t.phrase(n).doclist.p_list.is_some();
                t.nodes[n].i_docid = csr.i_prev_id;
            } else {
                let e = &t.nodes[n];
                b_hit = !e.b_eof && e.i_docid == csr.i_prev_id && t.phrase(n).doclist.n_list > 0;
            }
        }
    }
    Ok(b_hit)
}

/// `sqlite3Fts3EvalTestDeferred`: `Ok(true)` when the current row turns
/// out not to match.
pub(crate) fn eval_test_deferred(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    t: &mut ExprTree,
) -> Result<bool> {
    let mut r: Result<()> = Ok(());
    if !csr.deferred.is_empty() {
        r = cursor_seek(p, db, csr);
        if r.is_ok() {
            r = cache_deferred_doclists(p, csr);
        }
    }
    let res = match r {
        Ok(()) => t.root.map_or(Ok(true), |root| test_expr(csr, t, root)),
        Err(e) => Err(e),
    };
    free_deferred_doclists(csr);
    Ok(!res?)
}

/// `fts3EvalNext`.
pub(crate) fn eval_next(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
) -> Result<()> {
    match csr.expr.take() {
        None => csr.is_eof = true,
        Some(mut t) => {
            let r = (|| -> Result<()> {
                let root = t.root.expect("root");
                loop {
                    if !csr.is_require_seek {
                        csr.row = None;
                    }
                    next_row(p, csr, &mut t, root)?;
                    csr.is_eof = t.nodes[root].b_eof;
                    csr.is_require_seek = true;
                    csr.is_matchinfo_needed = true;
                    csr.i_prev_id = t.nodes[root].i_docid;
                    if csr.is_eof || !eval_test_deferred(p, db, csr, &mut t)? {
                        break;
                    }
                }
                Ok(())
            })();
            csr.expr = Some(t);
            r?;
        }
    }
    if (!csr.b_desc && csr.i_prev_id > csr.i_max_docid)
        || (csr.b_desc && csr.i_prev_id < csr.i_min_docid)
    {
        csr.is_eof = true;
    }
    Ok(())
}

/// `fts3EvalRestart`.
pub(crate) fn eval_restart(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &Fts3Cursor,
    t: &mut ExprTree,
    node: Option<usize>,
) -> Result<()> {
    let Some(n) = node else { return Ok(()) };
    if t.nodes[n].phrase.is_some() {
        invalidate_poslist(t.phrase_mut(n));
        if t.phrase(n).b_incr {
            for tok in t.phrase_mut(n).a_token.iter_mut() {
                if let Some(c) = tok.segcsr.as_mut() {
                    msr_incr_restart(c);
                }
            }
            phrase_start(p, db, csr, t, false, n)?;
        }
        let ph = t.phrase_mut(n);
        ph.doclist.p_next_docid = None;
        ph.doclist.i_docid = 0;
        ph.p_or_poslist = None;
        ph.i_or_docid = 0;
    }
    t.nodes[n].i_docid = 0;
    t.nodes[n].b_eof = false;
    t.nodes[n].b_start = false;
    let (l, r) = (t.nodes[n].left, t.nodes[n].right);
    eval_restart(p, db, csr, t, l)?;
    eval_restart(p, db, csr, t, r)
}

/// `fts3EvalUpdateCounts`.
fn update_counts(t: &mut ExprTree, node: Option<usize>, n_col: i32) {
    let Some(n) = node else { return };
    if let Some(ph) = &t.nodes[n].phrase
        && let Some(list) = ph.doclist.list_copy()
    {
        let mut i_col = 0i32;
        let mut q = 0usize;
        let mut counts: Vec<(i32, u32)> = Vec::new();
        loop {
            let mut c = 0u8;
            let mut i_cnt = 0u32;
            while 0xFE & (at(&list, q) | c) != 0 {
                if c & 0x80 == 0 {
                    i_cnt += 1;
                }
                c = at(&list, q) & 0x80;
                q += 1;
            }
            counts.push((i_col, i_cnt));
            if at(&list, q) == 0 {
                break;
            }
            q += 1;
            let (v, k) = get_varint32(&list, q);
            q += k;
            i_col = v;
            if i_col >= n_col {
                break;
            }
        }
        if let Some(mi) = t.nodes[n].a_mi.as_mut() {
            for (ic, cnt) in counts {
                let ic = ic as usize;
                if ic * 3 + 2 < mi.len() {
                    mi[ic * 3 + 1] = mi[ic * 3 + 1].wrapping_add(cnt);
                    mi[ic * 3 + 2] = mi[ic * 3 + 2].wrapping_add(u32::from(cnt > 0));
                }
            }
        }
    }
    let (l, r) = (t.nodes[n].left, t.nodes[n].right);
    update_counts(t, l, n_col);
    update_counts(t, r, n_col);
}

/// `fts3EvalGatherStats`.
fn gather_stats(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    t: &mut ExprTree,
    n: usize,
) -> Result<()> {
    if t.nodes[n].a_mi.is_some() {
        return Ok(());
    }
    let i_prev_id = csr.i_prev_id;
    let mut root = n;
    while let Some(par) = t.nodes[root].parent {
        if t.nodes[par].e_type == FTSQUERY_NEAR || t.nodes[root].b_deferred {
            root = par;
        } else {
            break;
        }
    }
    let i_docid = t.nodes[root].i_docid;
    let b_eof = t.nodes[root].b_eof;
    // fts3AllocateMSI on each phrase of pRoot.
    let mut phrases = Vec::new();
    super::expr::expr_iterate(t, Some(root), &mut |i, _| {
        phrases.push(i);
        Ok(())
    })?;
    let n_mi = p.n_column as usize * 3;
    for i in phrases {
        t.nodes[i].a_mi = Some(vec![0u32; n_mi]);
    }
    eval_restart(p, db, csr, t, Some(root))?;
    while !csr.is_eof {
        loop {
            if !csr.is_require_seek {
                csr.row = None;
            }
            next_row(p, csr, t, root)?;
            csr.is_eof = t.nodes[root].b_eof;
            csr.is_require_seek = true;
            csr.is_matchinfo_needed = true;
            csr.i_prev_id = t.nodes[root].i_docid;
            if csr.is_eof
                || t.nodes[root].e_type != FTSQUERY_NEAR
                || !eval_test_deferred(p, db, csr, t)?
            {
                break;
            }
        }
        if !csr.is_eof {
            update_counts(t, Some(root), p.n_column);
        }
    }
    csr.is_eof = false;
    csr.i_prev_id = i_prev_id;
    if b_eof {
        t.nodes[root].b_eof = b_eof;
    } else {
        eval_restart(p, db, csr, t, Some(root))?;
        loop {
            next_row(p, csr, t, root)?;
            if t.nodes[root].b_eof {
                return Err(corrupt());
            }
            if t.nodes[root].i_docid == i_docid {
                break;
            }
        }
    }
    Ok(())
}

/// `sqlite3Fts3EvalPhraseStats`: for each column, `(occurrences, rows)`.
pub(crate) fn eval_phrase_stats(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    t: &mut ExprTree,
    n: usize,
    ai_out: &mut [u32],
) -> Result<()> {
    let n_col = p.n_column as usize;
    let parent_not_near = t.nodes[n]
        .parent
        .is_some_and(|par| t.nodes[par].e_type != FTSQUERY_NEAR);
    if t.nodes[n].b_deferred && parent_not_near {
        for i_col in 0..n_col {
            ai_out[i_col * 3 + 1] = csr.n_doc as u32;
            ai_out[i_col * 3 + 2] = csr.n_doc as u32;
        }
    } else {
        gather_stats(p, db, csr, t, n)?;
        let mi = t.nodes[n].a_mi.as_ref().expect("aMI");
        for i_col in 0..n_col {
            ai_out[i_col * 3 + 1] = mi[i_col * 3 + 1];
            ai_out[i_col * 3 + 2] = mi[i_col * 3 + 2];
        }
    }
    Ok(())
}

/// `sqlite3Fts3EvalPhrasePoslist`: the position list of the phrase of
/// node `n` in column `i_col` of the current row (positions until the
/// 0x00 / 0x01 terminator, padded), or `None`.
pub(crate) fn eval_phrase_poslist(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    t: &mut ExprTree,
    n: usize,
    i_col: i32,
) -> Result<Option<Vec<u8>>> {
    let ph_col = t.phrase(n).i_column;
    if ph_col < p.n_column && ph_col != i_col {
        return Ok(None);
    }
    let mut i_docid = t.nodes[n].i_docid;
    // (buffer, offset) of pIter.
    let mut iter: Option<(Vec<u8>, usize)> = t.phrase(n).doclist.list_copy().map(|v| (v, 0));
    if i_docid != csr.i_prev_id || t.nodes[n].b_eof {
        let b_desc_doclist = p.b_desc_idx;
        let mut b_or = false;
        let mut b_tree_eof = false;
        let mut near = n;
        let mut q = t.nodes[n].parent;
        while let Some(x) = q {
            if t.nodes[x].e_type == FTSQUERY_OR {
                b_or = true;
            }
            if t.nodes[x].e_type == FTSQUERY_NEAR {
                near = x;
            }
            if t.nodes[x].b_eof {
                b_tree_eof = true;
            }
            q = t.nodes[x].parent;
        }
        if !b_or {
            return Ok(None);
        }
        let mut run = near;
        while t.nodes[run].b_deferred {
            run = t.nodes[run].parent.expect("parent");
        }
        if t.phrase(n).b_incr {
            let b_eof_save = t.nodes[run].b_eof;
            eval_restart(p, db, csr, t, Some(run))?;
            while !t.nodes[run].b_eof {
                next_row(p, csr, t, run)?;
                if !b_eof_save && t.nodes[run].i_docid == i_docid {
                    break;
                }
            }
            if t.nodes[run].b_eof != b_eof_save {
                return Err(corrupt());
            }
        }
        if b_tree_eof {
            while !t.nodes[run].b_eof {
                next_row(p, csr, t, run)?;
            }
        }
        let mut b_match = true;
        let mut q = Some(near);
        while let Some(x) = q {
            let test = if t.nodes[x].e_type == FTSQUERY_NEAR {
                t.nodes[x].right.expect("right")
            } else {
                x
            };
            let ph = t.phrase_mut(test);
            let a_all = ph.doclist.a_all.clone().unwrap_or_default();
            let n_all = a_all.len();
            let mut it = ph.p_or_poslist;
            i_docid = ph.i_or_docid;
            let mut b_eof = if csr.b_desc == b_desc_doclist {
                n_all == 0 || it.is_some_and(|o| o >= n_all)
            } else {
                n_all == 0 || it.is_some_and(|o| o == 0)
            };
            if csr.b_desc == b_desc_doclist {
                while (it.is_none() || docid_cmp(b_desc_doclist, i_docid, csr.i_prev_id) < 0)
                    && !b_eof
                {
                    doclist_next(b_desc_doclist, &a_all, &mut it, &mut i_docid, &mut b_eof);
                }
            } else {
                while (it.is_none() || docid_cmp(b_desc_doclist, i_docid, csr.i_prev_id) > 0)
                    && !b_eof
                {
                    let mut dummy = 0usize;
                    doclist_prev(
                        b_desc_doclist,
                        &a_all,
                        &mut it,
                        &mut i_docid,
                        &mut dummy,
                        &mut b_eof,
                    );
                }
            }
            ph.p_or_poslist = it;
            ph.i_or_docid = i_docid;
            if b_eof || i_docid != csr.i_prev_id {
                b_match = false;
            }
            q = t.nodes[x].left;
        }
        iter = if b_match {
            let ph = t.phrase(n);
            ph.p_or_poslist.map(|o| {
                let mut v = ph.doclist.a_all.clone().unwrap_or_default();
                v.extend_from_slice(&[0; FTS3_BUFFER_PADDING]);
                (v, o)
            })
        } else {
            None
        };
    }
    let Some((buf, mut pi)) = iter else {
        return Ok(None);
    };
    let mut i_this;
    if at(&buf, pi) == 0x01 {
        pi += 1;
        let (v, k) = get_varint32(&buf, pi);
        pi += k;
        i_this = v;
    } else {
        i_this = 0;
    }
    while i_this < i_col {
        columnlist_copy(None, &buf, &mut pi);
        if at(&buf, pi) == 0x00 {
            return Ok(None);
        }
        pi += 1;
        let (v, k) = get_varint32(&buf, pi);
        pi += k;
        i_this = v;
    }
    if at(&buf, pi) == 0x00 {
        return Ok(None);
    }
    if i_col == i_this {
        let mut v = buf[pi.min(buf.len())..].to_vec();
        v.extend_from_slice(&[0; FTS3_BUFFER_PADDING]);
        Ok(Some(v))
    } else {
        Ok(None)
    }
}

// ---------------------------------------------------------------------
// Deferred tokens (fts3_write.c)
// ---------------------------------------------------------------------

/// `sqlite3Fts3DeferToken`.
fn defer_token(csr: &mut Fts3Cursor, t: &mut ExprTree, node: usize, i_token: usize, i_col: i32) {
    let tk = &t.phrase(node).a_token[i_token];
    csr.deferred.push(DeferredToken {
        i_col,
        z: tk.z.clone(),
        is_prefix: tk.is_prefix,
        b_first: tk.b_first,
        list: None,
    });
    t.phrase_mut(node).a_token[i_token].deferred = Some(csr.deferred.len() - 1);
}

/// `sqlite3Fts3CacheDeferredDoclists`: the position lists of the
/// deferred tokens in the current row.
fn cache_deferred_doclists(p: &Fts3Tab, csr: &mut Fts3Cursor) -> Result<()> {
    if csr.deferred.is_empty() {
        return Ok(());
    }
    let Some(row) = csr.row.clone() else {
        return Ok(());
    };
    let i_docid = v_int(row.first());
    for i in 0..p.n_column as usize {
        if p.ab_notindexed[i] {
            continue;
        }
        let z = row.get(i + 1).and_then(value_text).unwrap_or_default();
        let z = match z.iter().position(|&c| c == 0) {
            Some(k) => z[..k].to_vec(),
            None => z,
        };
        let mut tc = open_tokenizer(&*p.tokenizer, csr.i_langid, &z)?;
        let mut tok = Fts3Token::default();
        while tc.next(&mut tok)? {
            for def in csr.deferred.iter_mut() {
                let n = def.z.len();
                if (def.i_col >= p.n_column || def.i_col == i as i32)
                    && (!def.b_first || tok.i_pos == 0)
                    && (n == tok.token.len() || (def.is_prefix && n < tok.token.len()))
                    && tok.token[..n.min(tok.token.len())] == def.z[..]
                {
                    pending_list_append(&mut def.list, i_docid, i as i64, i64::from(tok.i_pos));
                }
            }
        }
    }
    for def in csr.deferred.iter_mut() {
        if def.list.is_some() {
            pending_list_append_varint(&mut def.list, 0);
        }
    }
    Ok(())
}

/// `sqlite3Fts3FreeDeferredDoclists`.
fn free_deferred_doclists(csr: &mut Fts3Cursor) {
    for d in csr.deferred.iter_mut() {
        d.list = None;
    }
}

/// `sqlite3Fts3DeferredTokenList`: the position list of a deferred token
/// for the current row (without its docid).
fn deferred_token_list(d: &DeferredToken) -> Option<Vec<u8>> {
    let l = d.list.as_ref()?;
    let (_, n_skip) = get_varint(&l.data, 0);
    let mut v = l.data[n_skip.min(l.data.len())..].to_vec();
    v.extend_from_slice(&[0; FTS3_BUFFER_PADDING]);
    Some(v)
}

// ---- added for snippet.rs ----

/// `sqlite3Fts3MsrCancel`: turn the incremental phrase of node `n` into
/// a regular one, positioned on the same docid.
pub(crate) fn msr_cancel(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &Fts3Cursor,
    t: &mut ExprTree,
    n: usize,
) -> Result<()> {
    if !t.nodes[n].b_eof {
        let i_docid = t.nodes[n].i_docid;
        eval_restart(p, db, csr, t, Some(n))?;
        loop {
            next_row(p, csr, t, n)?;
            if t.nodes[n].b_eof {
                return Err(corrupt());
            }
            if t.nodes[n].i_docid == i_docid {
                break;
            }
        }
    }
    Ok(())
}
