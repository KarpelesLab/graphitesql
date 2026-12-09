//! fts3_snippet.c: the `snippet()`, `offsets()` and `matchinfo()`
//! auxiliary functions of FTS3/FTS4.
//!
//! The phrase position lists come from [`super::eval::eval_phrase_poslist`]
//! as copies (each starting at the column's first position varint and
//! followed by zero padding), so the iterators here are offsets into
//! those copies.

use super::eval::{
    Fts3Cursor, eval_phrase_poslist, eval_phrase_stats, eval_test_deferred, msr_cancel,
};
use super::expr::{ExprTree, expr_iterate};
use super::io::{SQL_SELECT_DOCSIZE, SQL_SELECT_STAT};
use super::table::Fts3Tab;
use super::tokenizer::Fts3Token;
use super::write::{open_tokenizer, value_text};
use super::*;
use crate::error::Result;
use crate::value::Value;
use crate::vm::codegen::vtab::VtabCtx;
use crate::vm::vdbe::mem::Mem;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

const FTS3_MATCHINFO_NPHRASE: u8 = b'p';
const FTS3_MATCHINFO_NCOL: u8 = b'c';
const FTS3_MATCHINFO_NDOC: u8 = b'n';
const FTS3_MATCHINFO_AVGLENGTH: u8 = b'a';
const FTS3_MATCHINFO_LENGTH: u8 = b'l';
const FTS3_MATCHINFO_LCS: u8 = b's';
const FTS3_MATCHINFO_HITS: u8 = b'x';
const FTS3_MATCHINFO_LHITS: u8 = b'y';
const FTS3_MATCHINFO_LHITS_BM: u8 = b'b';
/// `FTS3_MATCHINFO_DEFAULT`.
const FTS3_MATCHINFO_DEFAULT: &[u8] = b"pcx";

/// `MatchinfoBuffer`: the matchinfo format of the query and the values
/// computed by the first call (the "global" values are computed once per
/// query; later calls only recompute the per-row ones).
#[derive(Debug, Default, Clone)]
pub(crate) struct MatchinfoBuffer {
    /// `zMatchinfo`.
    z_matchinfo: Vec<u8>,
    /// `aMI[1..]` after `fts3MIBufferSetGlobal`.
    a_mi: Vec<u32>,
}

/// The phrase nodes of the tree, in `sqlite3Fts3ExprIterate` order.
fn phrase_nodes(t: &ExprTree) -> Vec<usize> {
    let mut v = Vec::new();
    let _ = expr_iterate(t, t.root, &mut |i, _| {
        v.push(i);
        Ok(())
    });
    v
}

/// `fts3GetDeltaPosition`.
fn get_delta_position(a: &[u8], p: &mut usize, pos: &mut i64) {
    let (v, n) = get_varint32(a, *p);
    *p += n;
    *pos += i64::from(v) - 2;
}

/// `fts3StringAppend` of a C string (up to its first NUL); the buffer is
/// allocated by the first call, even for an empty string.
fn append_cstr(out: &mut Option<Vec<u8>>, z: &[u8]) {
    let n = z.iter().position(|&c| c == 0).unwrap_or(z.len());
    out.get_or_insert_with(Vec::new).extend_from_slice(&z[..n]);
}

// ---------------------------------------------------------------------
// snippet()
// ---------------------------------------------------------------------

/// `SnippetPhrase` (iterators are offsets in `list`).
#[derive(Default, Clone)]
struct SnippetPhrase {
    n_token: i32,
    list: Vec<u8>,
    i_head: i64,
    p_head: Option<usize>,
    i_tail: i64,
    p_tail: Option<usize>,
}

/// `SnippetIter`.
struct SnippetIter {
    n_snippet: i32,
    a_phrase: Vec<SnippetPhrase>,
    i_current: i32,
}

/// `SnippetFragment`.
#[derive(Default, Clone, Copy)]
struct SnippetFragment {
    i_col: i32,
    i_pos: i32,
    covered: u64,
    hlmask: u64,
}

/// `fts3SnippetAdvance`.
fn snippet_advance(list: &[u8], pp: &mut Option<usize>, pi: &mut i64, i_next: i32) {
    if let Some(mut p) = *pp {
        let mut i = *pi;
        let mut it = Some(p);
        while i < i64::from(i_next) {
            if at(list, p) & 0xFE == 0 {
                i = -1;
                it = None;
                break;
            }
            get_delta_position(list, &mut p, &mut i);
            it = Some(p);
        }
        *pi = i;
        *pp = it;
    }
}

/// `fts3SnippetNextCandidate`: true at the end.
fn snippet_next_candidate(it: &mut SnippetIter) -> bool {
    if it.i_current < 0 {
        it.i_current = 0;
        let n = it.n_snippet;
        for ph in it.a_phrase.iter_mut() {
            snippet_advance(&ph.list, &mut ph.p_head, &mut ph.i_head, n);
        }
    } else {
        let mut i_end: i64 = 0x7FFF_FFFF;
        for ph in &it.a_phrase {
            if ph.p_head.is_some() && ph.i_head < i_end {
                i_end = ph.i_head;
            }
        }
        if i_end == 0x7FFF_FFFF {
            return true;
        }
        let i_end = i_end as i32;
        let i_start = i_end - it.n_snippet + 1;
        it.i_current = i_start;
        for ph in it.a_phrase.iter_mut() {
            snippet_advance(&ph.list, &mut ph.p_head, &mut ph.i_head, i_end + 1);
            snippet_advance(&ph.list, &mut ph.p_tail, &mut ph.i_tail, i_start);
        }
    }
    false
}

/// `fts3SnippetDetails`: `(iToken, iScore, mCover, mHighlight)`.
fn snippet_details(it: &SnippetIter, m_covered: u64) -> (i32, i32, u64, u64) {
    let i_start = i64::from(it.i_current);
    let n_snippet = i64::from(it.n_snippet);
    let mut i_score = 0i32;
    let mut m_cover = 0u64;
    let mut m_highlight = 0u64;
    for (i, ph) in it.a_phrase.iter().enumerate() {
        if let Some(mut p) = ph.p_tail {
            let mut i_csr = ph.i_tail;
            while i_csr < i_start + n_snippet && i_csr >= i_start {
                let m_phrase = 1u64.wrapping_shl((i % 64) as u32);
                let m_pos = 1u64.wrapping_shl((i_csr - i_start) as u32);
                if (m_cover | m_covered) & m_phrase != 0 {
                    i_score += 1;
                } else {
                    i_score += 1000;
                }
                m_cover |= m_phrase;
                let mut j = 0;
                while j < ph.n_token && j < it.n_snippet {
                    m_highlight |= m_pos.wrapping_shr(j as u32);
                    j += 1;
                }
                if at(&ph.list, p) & 0xFE == 0 {
                    break;
                }
                get_delta_position(&ph.list, &mut p, &mut i_csr);
            }
        }
    }
    (it.i_current, i_score, m_cover, m_highlight)
}

/// `fts3SnippetFindPositions` over every phrase.
fn snippet_find_positions(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    t: &mut ExprTree,
    nodes: &[usize],
    i_col: i32,
    a_phrase: &mut [SnippetPhrase],
) -> Result<()> {
    for (k, &n) in nodes.iter().enumerate() {
        let ph = &mut a_phrase[k];
        ph.n_token = t.phrase(n).n_token();
        if let Some(list) = eval_phrase_poslist(p, db, csr, t, n, i_col)? {
            let mut q = 0usize;
            let mut i_first = 0i64;
            get_delta_position(&list, &mut q, &mut i_first);
            ph.list = list;
            if i_first < 0 {
                return Err(corrupt());
            }
            ph.p_head = Some(q);
            ph.p_tail = Some(q);
            ph.i_head = i_first;
            ph.i_tail = i_first;
        }
    }
    Ok(())
}

/// `fts3BestSnippet`: `(fragment, score)`.
#[allow(clippy::too_many_arguments)]
fn best_snippet(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    t: &mut ExprTree,
    n_snippet: i32,
    i_col: i32,
    m_covered: u64,
    m_seen: &mut u64,
) -> Result<(SnippetFragment, i32)> {
    let nodes = phrase_nodes(t);
    let n_list = nodes.len();
    let mut it = SnippetIter {
        n_snippet,
        a_phrase: vec![SnippetPhrase::default(); n_list],
        i_current: -1,
    };
    // Twice: the first pass may restart incremental phrases.
    snippet_find_positions(p, db, csr, t, &nodes, i_col, &mut it.a_phrase)?;
    snippet_find_positions(p, db, csr, t, &nodes, i_col, &mut it.a_phrase)?;
    for (i, ph) in it.a_phrase.iter().enumerate() {
        if ph.p_head.is_some() {
            *m_seen |= 1u64.wrapping_shl((i % 64) as u32);
        }
    }
    let mut frag = SnippetFragment {
        i_col,
        ..SnippetFragment::default()
    };
    let mut i_best_score = -1;
    while !snippet_next_candidate(&mut it) {
        let (i_pos, i_score, m_cover, m_highlite) = snippet_details(&it, m_covered);
        if i_score > i_best_score {
            frag.i_pos = i_pos;
            frag.hlmask = m_highlite;
            frag.covered = m_cover;
            i_best_score = i_score;
        }
    }
    Ok((frag, i_best_score))
}

/// `fts3SnippetShift`.
fn snippet_shift(
    p: &Fts3Tab,
    i_langid: i32,
    n_snippet: i32,
    z_doc: &[u8],
    pi_pos: &mut i32,
    p_hlmask: &mut u64,
) -> Result<()> {
    let hlmask = *p_hlmask;
    if hlmask != 0 {
        let mut n_left = 0;
        while hlmask & 1u64.wrapping_shl(n_left as u32) == 0 {
            n_left += 1;
        }
        let mut n_right = 0;
        while hlmask & 1u64.wrapping_shl((n_snippet - 1 - n_right) as u32) == 0 {
            n_right += 1;
        }
        let n_desired = (n_left - n_right) / 2;
        if n_desired > 0 {
            let mut i_current = 0;
            let mut c = open_tokenizer(&*p.tokenizer, i_langid, z_doc)?;
            let mut tok = Fts3Token::default();
            let mut done = false;
            while i_current < n_snippet + n_desired {
                if c.next(&mut tok)? {
                    i_current = tok.i_pos;
                } else {
                    done = true;
                    break;
                }
            }
            let n_shift = i32::from(done) + i_current - n_snippet;
            if n_shift > 0 {
                *pi_pos += n_shift;
                *p_hlmask = hlmask.wrapping_shr(n_shift as u32);
            }
        }
    }
    Ok(())
}

/// `fts3SnippetText`.
#[allow(clippy::too_many_arguments)]
fn snippet_text(
    p: &Fts3Tab,
    csr: &Fts3Cursor,
    frag: &SnippetFragment,
    i_fragment: usize,
    is_last: bool,
    n_snippet: i32,
    z_open: &[u8],
    z_close: &[u8],
    z_ellipsis: &[u8],
    out: &mut Option<Vec<u8>>,
) -> Result<()> {
    let i_col = (frag.i_col + 1) as usize;
    let Some(z_doc) = csr
        .row
        .as_ref()
        .and_then(|r| r.get(i_col))
        .and_then(value_text)
    else {
        return Ok(());
    };
    let n_doc = z_doc.len();
    let mut i_pos = frag.i_pos;
    let mut hlmask = frag.hlmask;
    let mut i_current = 0;
    let mut i_end = 0usize;
    let mut is_shift_done = false;
    let mut c = open_tokenizer(&*p.tokenizer, csr.i_langid, &z_doc)?;
    let mut tok = Fts3Token::default();
    loop {
        if !c.next(&mut tok)? {
            // The last token of the snippet is the last of the column.
            append_cstr(out, &z_doc[i_end.min(n_doc)..]);
            break;
        }
        i_current = tok.i_pos;
        let i_begin = tok.i_start as usize;
        let i_fin = tok.i_end as usize;
        if i_current < i_pos {
            continue;
        }
        if !is_shift_done {
            snippet_shift(
                p,
                csr.i_langid,
                n_snippet,
                &z_doc[i_begin.min(n_doc)..],
                &mut i_pos,
                &mut hlmask,
            )?;
            is_shift_done = true;
            if i_pos > 0 || i_fragment > 0 {
                append_cstr(out, z_ellipsis);
            } else if i_begin > 0 {
                append_cstr(out, &z_doc[..i_begin.min(n_doc)]);
            }
            if i_current < i_pos {
                continue;
            }
        }
        if i_current >= i_pos + n_snippet {
            if is_last {
                append_cstr(out, z_ellipsis);
            }
            break;
        }
        let is_highlight = hlmask & 1u64.wrapping_shl((i_current - i_pos) as u32) != 0;
        if i_current > i_pos {
            append_cstr(
                out,
                &z_doc[i_end.min(n_doc)..i_begin.min(n_doc).max(i_end.min(n_doc))],
            );
        }
        if is_highlight {
            append_cstr(out, z_open);
        }
        append_cstr(
            out,
            &z_doc[i_begin.min(n_doc)..i_fin.min(n_doc).max(i_begin.min(n_doc))],
        );
        if is_highlight {
            append_cstr(out, z_close);
        }
        i_end = i_fin;
    }
    let _ = i_current;
    Ok(())
}

/// `sqlite3Fts3Snippet`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn snippet(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    z_start: &[u8],
    z_end: &[u8],
    z_ellipsis: &[u8],
    i_col: i32,
    n_token: i32,
    out: &mut Mem,
) -> Result<()> {
    let Some(mut t) = csr.expr.take() else {
        out.set_str(b"");
        return Ok(());
    };
    let r = snippet_inner(
        p, db, csr, &mut t, z_start, z_end, z_ellipsis, i_col, n_token,
    );
    csr.expr = Some(t);
    match r? {
        Some(s) => out.set_str(&s),
        None => out.set_null(),
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn snippet_inner(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    t: &mut ExprTree,
    z_start: &[u8],
    z_end: &[u8],
    z_ellipsis: &[u8],
    i_col: i32,
    n_token: i32,
) -> Result<Option<Vec<u8>>> {
    let mut a_snippet = [SnippetFragment::default(); 4];
    let mut n_snippet = 1usize;
    let mut n_ftoken;
    loop {
        let mut m_covered = 0u64;
        let mut m_seen = 0u64;
        n_ftoken = if n_token >= 0 {
            (n_token + n_snippet as i32 - 1) / n_snippet as i32
        } else {
            -n_token
        };
        for frag in a_snippet.iter_mut().take(n_snippet) {
            let mut i_best_score = -1;
            *frag = SnippetFragment::default();
            for i_read in 0..p.n_column {
                if i_col >= 0 && i_read != i_col {
                    continue;
                }
                let (sf, i_s) =
                    best_snippet(p, db, csr, t, n_ftoken, i_read, m_covered, &mut m_seen)?;
                if i_s > i_best_score {
                    *frag = sf;
                    i_best_score = i_s;
                }
            }
            m_covered |= frag.covered;
        }
        if m_seen == m_covered || n_snippet == a_snippet.len() {
            break;
        }
        n_snippet += 1;
    }
    let mut res: Option<Vec<u8>> = None;
    for (i, frag) in a_snippet.iter().take(n_snippet).enumerate() {
        snippet_text(
            p,
            csr,
            frag,
            i,
            i == n_snippet - 1,
            n_ftoken,
            z_start,
            z_end,
            z_ellipsis,
            &mut res,
        )?;
    }
    Ok(res)
}

// ---------------------------------------------------------------------
// offsets()
// ---------------------------------------------------------------------

/// `TermOffset`.
#[derive(Clone, Default)]
struct TermOffset {
    list: Option<(alloc::rc::Rc<Vec<u8>>, usize)>,
    i_pos: i64,
    i_off: i64,
}

/// `sqlite3Fts3Offsets`.
pub(crate) fn offsets(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    out: &mut Mem,
) -> Result<()> {
    let Some(mut t) = csr.expr.take() else {
        out.set_str(b"");
        return Ok(());
    };
    let r = offsets_inner(p, db, csr, &mut t);
    csr.expr = Some(t);
    match r? {
        Some(mut s) => {
            // sqlite3_result_text(res.z, res.n-1): without the last space.
            s.pop();
            out.set_str(&s);
        }
        None => out.set_null(),
    }
    Ok(())
}

fn offsets_inner(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    t: &mut ExprTree,
) -> Result<Option<Vec<u8>>> {
    let nodes = phrase_nodes(t);
    let n_token: usize = nodes.iter().map(|&n| t.phrase(n).a_token.len()).sum();
    let mut a_term = vec![TermOffset::default(); n_token];
    let mut res: Option<Vec<u8>> = None;
    // fts3ExprRestartIfCb.
    for &n in &nodes {
        if t.phrase(n).b_incr {
            msr_cancel(p, db, csr, t, n)?;
            t.phrase_mut(n).b_incr = false;
        }
    }
    for i_col in 0..p.n_column {
        let mut i_term = 0usize;
        for &n in &nodes {
            let list = eval_phrase_poslist(p, db, csr, t, n, i_col)?;
            let n_term = t.phrase(n).a_token.len();
            let mut i_pos = 0i64;
            let lst = list.map(|l| {
                let mut q = 0usize;
                get_delta_position(&l, &mut q, &mut i_pos);
                (alloc::rc::Rc::new(l), q)
            });
            for k in 0..n_term {
                let pt = &mut a_term[i_term];
                i_term += 1;
                pt.i_off = (n_term - k - 1) as i64;
                pt.list = lst.clone();
                pt.i_pos = i_pos;
            }
        }
        let Some(z_doc) = csr
            .row
            .as_ref()
            .and_then(|r| r.get(i_col as usize + 1))
            .and_then(value_text)
        else {
            continue;
        };
        let mut c = open_tokenizer(&*p.tokenizer, csr.i_langid, &z_doc)?;
        let mut tok = Fts3Token::default();
        let mut have = c.next(&mut tok)?;
        let mut i_current = if have { tok.i_pos } else { 0 };
        while have {
            let mut i_min_pos: i64 = 0x7FFF_FFFF;
            let mut best: Option<usize> = None;
            for (i, pt) in a_term.iter().enumerate() {
                if pt.list.is_some() && pt.i_pos - pt.i_off < i_min_pos {
                    i_min_pos = pt.i_pos - pt.i_off;
                    best = Some(i);
                }
            }
            let Some(bi) = best else {
                break;
            };
            {
                let pt = &mut a_term[bi];
                let (buf, mut q) = pt.list.clone().expect("list");
                if at(&buf, q) & 0xFE == 0 {
                    pt.list = None;
                } else {
                    get_delta_position(&buf, &mut q, &mut pt.i_pos);
                    pt.list = Some((buf, q));
                }
            }
            while have && i64::from(i_current) < i_min_pos {
                have = c.next(&mut tok)?;
                if have {
                    i_current = tok.i_pos;
                }
            }
            if have {
                let s = format!(
                    "{} {} {} {} ",
                    i_col,
                    bi,
                    tok.i_start,
                    tok.i_end - tok.i_start
                );
                res.get_or_insert_with(Vec::new)
                    .extend_from_slice(s.as_bytes());
            } else if p.z_content_tbl.is_none() && csr.n_write == p.n_write {
                return Err(corrupt());
            }
        }
    }
    Ok(res)
}

// ---------------------------------------------------------------------
// matchinfo()
// ---------------------------------------------------------------------

/// `MatchInfo`.
struct MatchInfo {
    n_col: i32,
    n_phrase: i32,
    flag: u8,
}

/// `fts3MatchinfoCheck`.
fn matchinfo_check(p: &Fts3Tab, c: u8) -> Result<()> {
    if c == FTS3_MATCHINFO_NPHRASE
        || c == FTS3_MATCHINFO_NCOL
        || (c == FTS3_MATCHINFO_NDOC && p.b_fts4)
        || (c == FTS3_MATCHINFO_AVGLENGTH && p.b_fts4)
        || (c == FTS3_MATCHINFO_LENGTH && p.b_has_docsize)
        || c == FTS3_MATCHINFO_LCS
        || c == FTS3_MATCHINFO_HITS
        || c == FTS3_MATCHINFO_LHITS
        || c == FTS3_MATCHINFO_LHITS_BM
    {
        return Ok(());
    }
    Err(crate::error::Error::Error(format!(
        "unrecognized matchinfo request: {}",
        c as char
    )))
}

/// `fts3MatchinfoSize`.
fn matchinfo_size(mi: &MatchInfo, c: u8) -> usize {
    let n_col = mi.n_col as i64;
    let n_phrase = mi.n_phrase as i64;
    (match c {
        FTS3_MATCHINFO_NDOC | FTS3_MATCHINFO_NPHRASE | FTS3_MATCHINFO_NCOL => 1,
        FTS3_MATCHINFO_AVGLENGTH | FTS3_MATCHINFO_LENGTH | FTS3_MATCHINFO_LCS => n_col,
        FTS3_MATCHINFO_LHITS => n_col * n_phrase,
        FTS3_MATCHINFO_LHITS_BM => n_phrase * ((n_col + 31) / 32),
        _ => n_col * n_phrase * 3,
    }) as usize
}

/// `fts3MatchinfoSelectDoctotal`: `(nDoc, the column-length varints)`.
fn select_doctotal(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>) -> Result<(i64, Vec<u8>)> {
    let r = p.sql(db, SQL_SELECT_STAT, &[Value::Integer(0)])?;
    let a = match r.rows.first().and_then(|row| row.first()) {
        Some(Value::Blob(b)) => b.clone(),
        _ => return Err(corrupt()),
    };
    if a.is_empty() {
        return Err(corrupt());
    }
    let (n_doc, k) = get_varint_bounded(&a, 0, a.len());
    if n_doc <= 0 || k > a.len() {
        return Err(corrupt());
    }
    Ok((n_doc, a[k..].to_vec()))
}

/// `fts3ColumnlistCount`.
fn columnlist_count(a: &[u8], p: &mut usize) -> u32 {
    let mut c = 0u8;
    let mut n = 0u32;
    while 0xFE & (at(a, *p) | c) != 0 {
        c = at(a, *p) & 0x80;
        *p += 1;
        if c == 0 {
            n += 1;
        }
    }
    n
}

/// `fts3ExprLHits`.
fn expr_lhits(p: &Fts3Tab, t: &ExprTree, n: usize, mi: &MatchInfo, a: &mut [u32]) -> Result<()> {
    let ph = t.phrase(n);
    let i_phrase = t.nodes[n].i_phrase as usize;
    let i_start = if mi.flag == FTS3_MATCHINFO_LHITS {
        i_phrase * mi.n_col as usize
    } else {
        i_phrase * (mi.n_col as usize).div_ceil(32)
    };
    let Some((buf, mut q)) = ph.doclist.list().map(|(b, o)| {
        let mut v = b.to_vec();
        v.extend_from_slice(&[0; FTS3_BUFFER_PADDING]);
        (v, o)
    }) else {
        return Ok(());
    };
    let mut i_col = 0i32;
    loop {
        let n_hit = columnlist_count(&buf, &mut q);
        if ph.i_column >= p.n_column || ph.i_column == i_col {
            if mi.flag == FTS3_MATCHINFO_LHITS {
                if let Some(x) = a.get_mut(i_start + i_col as usize) {
                    *x = n_hit;
                }
            } else if n_hit != 0
                && let Some(x) = a.get_mut(i_start + i_col as usize / 32)
            {
                *x |= 1u32 << (i_col & 0x1F);
            }
        }
        if at(&buf, q) != 0x01 {
            break;
        }
        q += 1;
        let (v, k) = get_varint32(&buf, q);
        q += k;
        i_col = v;
        if i_col >= mi.n_col {
            return Err(corrupt());
        }
    }
    Ok(())
}

/// `fts3ExprLHitGather`.
fn expr_lhit_gather(
    p: &Fts3Tab,
    csr: &Fts3Cursor,
    t: &ExprTree,
    n: usize,
    mi: &MatchInfo,
    a: &mut [u32],
) -> Result<()> {
    let e = &t.nodes[n];
    if !e.b_eof && e.i_docid == csr.i_prev_id {
        if let (Some(l), Some(r)) = (e.left, e.right) {
            expr_lhit_gather(p, csr, t, l, mi, a)?;
            expr_lhit_gather(p, csr, t, r, mi, a)?;
        } else {
            expr_lhits(p, t, n, mi, a)?;
        }
    }
    Ok(())
}

/// `fts3MatchinfoLcs`.
fn matchinfo_lcs(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    t: &mut ExprTree,
    mi: &MatchInfo,
    a: &mut [u32],
) -> Result<()> {
    struct Lcs {
        node: usize,
        i_pos_offset: i32,
        read: Option<(Vec<u8>, usize)>,
        i_pos: i32,
    }
    /// `fts3LcsIteratorAdvance`: true at EOF.
    fn advance(it: &mut Lcs) -> bool {
        let Some((buf, q)) = it.read.as_mut() else {
            return true;
        };
        let (v, k) = get_varint(buf, *q);
        *q += k;
        if v == 0 || v == 1 {
            it.read = None;
            true
        } else {
            it.i_pos = it.i_pos.wrapping_add((v - 2) as i32);
            false
        }
    }
    let nodes = phrase_nodes(t);
    let mut it: Vec<Lcs> = nodes
        .iter()
        .map(|&n| Lcs {
            node: n,
            i_pos_offset: 0,
            read: None,
            i_pos: 0,
        })
        .collect();
    let n_phrase = (mi.n_phrase as usize).min(it.len());
    let mut n_token = 0i32;
    for x in it.iter_mut().take(n_phrase) {
        n_token -= t.phrase(x.node).n_token();
        x.i_pos_offset = n_token;
    }
    for i_col in 0..mi.n_col {
        let mut n_lcs = 0;
        let mut n_live = 0;
        for x in it.iter_mut().take(n_phrase) {
            x.read = eval_phrase_poslist(p, db, csr, t, x.node, i_col)?.map(|l| (l, 0));
            if x.read.is_some() {
                x.i_pos = x.i_pos_offset;
                advance(x);
                if x.read.is_none() {
                    return Err(corrupt());
                }
                n_live += 1;
            }
        }
        while n_live > 0 {
            let mut adv: Option<usize> = None;
            let mut n_this_lcs = 0;
            for i in 0..n_phrase {
                if it[i].read.is_none() {
                    n_this_lcs = 0;
                } else {
                    if adv.is_none_or(|a| it[i].i_pos < it[a].i_pos) {
                        adv = Some(i);
                    }
                    if n_this_lcs == 0 || it[i].i_pos == it[i - 1].i_pos {
                        n_this_lcs += 1;
                    } else {
                        n_this_lcs = 1;
                    }
                    if n_this_lcs > n_lcs {
                        n_lcs = n_this_lcs;
                    }
                }
            }
            match adv {
                Some(a) => {
                    if advance(&mut it[a]) {
                        n_live -= 1;
                    }
                }
                None => n_live -= 1,
            }
        }
        if let Some(x) = a.get_mut(i_col as usize) {
            *x = n_lcs as u32;
        }
    }
    Ok(())
}

/// `fts3MatchinfoValues`.
#[allow(clippy::too_many_arguments)]
fn matchinfo_values(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    t: &mut ExprTree,
    b_global: bool,
    mi: &mut MatchInfo,
    z_arg: &[u8],
    a_out: &mut [u32],
) -> Result<()> {
    let mut off = 0usize;
    for &c in z_arg {
        mi.flag = c;
        let size = matchinfo_size(mi, c);
        let a = &mut a_out[off..];
        match c {
            FTS3_MATCHINFO_NPHRASE => {
                if b_global {
                    a[0] = mi.n_phrase as u32;
                }
            }
            FTS3_MATCHINFO_NCOL => {
                if b_global {
                    a[0] = mi.n_col as u32;
                }
            }
            FTS3_MATCHINFO_NDOC => {
                if b_global {
                    let (n_doc, _) = select_doctotal(p, db)?;
                    a[0] = n_doc as u32;
                }
            }
            FTS3_MATCHINFO_AVGLENGTH => {
                if b_global {
                    let (n_doc, lens) = select_doctotal(p, db)?;
                    let mut q = 0usize;
                    for x in a.iter_mut().take(mi.n_col as usize) {
                        let (n_tok, k) = get_varint(&lens, q);
                        q += k;
                        if q > lens.len() {
                            return Err(corrupt());
                        }
                        let v = (i64::from((n_tok & 0xffff_ffff) as u32) + n_doc / 2) / n_doc;
                        *x = v as u32;
                    }
                }
            }
            FTS3_MATCHINFO_LENGTH => {
                let r = p.sql(db, SQL_SELECT_DOCSIZE, &[Value::Integer(csr.i_prev_id)])?;
                let blob = match r.rows.first().and_then(|row| row.first()) {
                    Some(Value::Blob(b)) => b.clone(),
                    _ => return Err(corrupt()),
                };
                let mut q = 0usize;
                for x in a.iter_mut().take(mi.n_col as usize) {
                    let (n_tok, k) = get_varint_bounded(&blob, q, blob.len());
                    q += k;
                    if q > blob.len() {
                        return Err(corrupt());
                    }
                    *x = n_tok as u32;
                }
            }
            FTS3_MATCHINFO_LCS => {
                matchinfo_lcs(p, db, csr, t, mi, a)?;
            }
            FTS3_MATCHINFO_LHITS_BM | FTS3_MATCHINFO_LHITS => {
                for x in a.iter_mut().take(size) {
                    *x = 0;
                }
                if let Some(root) = t.root {
                    expr_lhit_gather(p, csr, t, root, mi, a)?;
                }
            }
            _ => {
                let nodes = phrase_nodes(t);
                let n_col = mi.n_col as usize;
                if b_global {
                    if !csr.deferred.is_empty() {
                        select_doctotal(p, db)?;
                    }
                    for (k, &n) in nodes.iter().enumerate() {
                        let s = 3 * k * n_col;
                        eval_phrase_stats(p, db, csr, t, n, &mut a[s..])?;
                    }
                    eval_test_deferred(p, db, csr, t)?;
                }
                // fts3ExprLocalHitsCb (errors are ignored, and stop the
                // iteration).
                'phrases: for (k, &n) in nodes.iter().enumerate() {
                    let s = k * n_col * 3;
                    for i in 0..n_col {
                        let v = match eval_phrase_poslist(p, db, csr, t, n, i as i32) {
                            Ok(Some(l)) => {
                                let mut q = 0;
                                columnlist_count(&l, &mut q)
                            }
                            Ok(None) => 0,
                            Err(_) => {
                                a[s + i * 3] = 0;
                                break 'phrases;
                            }
                        };
                        a[s + i * 3] = v;
                    }
                }
            }
        }
        off += size;
    }
    Ok(())
}

/// `sqlite3Fts3Matchinfo` / `fts3GetMatchinfo`.
pub(crate) fn matchinfo(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    z_arg: Option<&[u8]>,
    _has_arg: bool,
    out: &mut Mem,
) -> Result<()> {
    let z = match z_arg {
        Some(z) => {
            let n = z.iter().position(|&c| c == 0).unwrap_or(z.len());
            z[..n].to_vec()
        }
        None => FTS3_MATCHINFO_DEFAULT.to_vec(),
    };
    let Some(mut t) = csr.expr.take() else {
        out.set_blob(b"");
        return Ok(());
    };
    let r = get_matchinfo(p, db, csr, &mut t, &z);
    csr.expr = Some(t);
    let v = r?;
    let mut b = Vec::with_capacity(v.len() * 4);
    for x in v {
        b.extend_from_slice(&x.to_ne_bytes());
    }
    out.set_blob(&b);
    Ok(())
}

fn get_matchinfo(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    csr: &mut Fts3Cursor,
    t: &mut ExprTree,
    z_arg: &[u8],
) -> Result<Vec<u32>> {
    let mut mi = MatchInfo {
        n_col: p.n_column,
        n_phrase: 0,
        flag: 0,
    };
    if csr
        .mi_buffer
        .as_ref()
        .is_some_and(|b| b.z_matchinfo != z_arg)
    {
        csr.mi_buffer = None;
    }
    let mut b_global = false;
    if csr.mi_buffer.is_none() {
        // fts3ExprPhraseCount (also numbers the phrases).
        let nodes = phrase_nodes(t);
        for (k, &n) in nodes.iter().enumerate() {
            t.nodes[n].i_phrase = k as i32;
        }
        csr.n_phrase = nodes.len() as i32;
        mi.n_phrase = csr.n_phrase;
        let mut n_matchinfo = 0usize;
        for &c in z_arg {
            matchinfo_check(p, c)?;
            n_matchinfo += matchinfo_size(&mi, c);
        }
        csr.mi_buffer = Some(MatchinfoBuffer {
            z_matchinfo: z_arg.to_vec(),
            a_mi: vec![0; n_matchinfo],
        });
        csr.is_matchinfo_needed = true;
        b_global = true;
    }
    let mut a_out = csr.mi_buffer.as_ref().expect("buffer").a_mi.clone();
    mi.n_phrase = csr.n_phrase;
    matchinfo_values(p, db, csr, t, b_global, &mut mi, z_arg, &mut a_out)?;
    if b_global && let Some(b) = csr.mi_buffer.as_mut() {
        b.a_mi = a_out.clone();
    }
    Ok(a_out)
}
