//! The doclist and position-list routines of fts3.c.
//!
//! A doclist is a sequence of `docid-delta poslist` entries; a position
//! list (`poslist`) is a sequence of column lists separated by `0x01
//! <column>` and terminated by `0x00`; a column list is a sequence of
//! position deltas, each stored plus 2. Buffers are byte slices read
//! through [`super::at`], which sees zero padding past their end like the
//! C code does; positions are byte offsets (`usize`), `None` standing for
//! a NULL pointer.

use super::{
    FTS3_VARINT_MAX, POS_COLUMN, POS_END, at, corrupt, get_varint, get_varint_u, get_varint32,
    put_varint,
};
use crate::error::Result;
use alloc::vec::Vec;

/// `POSITION_LIST_END`.
pub(crate) const POSITION_LIST_END: i64 = i64::MAX;

/// `fts3GetDeltaVarint`: add the varint at `*p` to `*val`.
pub(crate) fn get_delta_varint(a: &[u8], p: &mut usize, val: &mut i64) {
    let (v, n) = get_varint(a, *p);
    *p += n;
    *val = (*val as u64).wrapping_add(v as u64) as i64;
}

/// `fts3GetReverseVarint`: `*p` is just past a varint; move it to the
/// start of that varint and return its value.
pub(crate) fn get_reverse_varint(a: &[u8], p: &mut usize, start: usize) -> i64 {
    // p = (*pp)-2; while p>=pStart && *p&0x80: p--; p++
    let mut q = *p as isize - 2;
    while q >= start as isize && at(a, q as usize) & 0x80 != 0 {
        q -= 1;
    }
    let q = (q + 1) as usize;
    *p = q;
    get_varint(a, q).0
}

/// `fts3PutDeltaVarint`.
pub(crate) fn put_delta_varint(out: &mut Vec<u8>, prev: &mut i64, val: i64) {
    if val.wrapping_sub(*prev) >= 0 {
        put_varint(out, val.wrapping_sub(*prev));
        *prev = val;
    }
}

/// `fts3PoslistCopy`: advance `*p` past the poslist at `*p` (and its
/// terminator), appending it to `out` if given.
pub(crate) fn poslist_copy(out: Option<&mut Vec<u8>>, a: &[u8], p: &mut usize) {
    let start = *p;
    let mut end = *p;
    let mut c = 0u8;
    while (at(a, end) | c) != 0 {
        c = at(a, end) & 0x80;
        end += 1;
    }
    end += 1;
    if let Some(o) = out {
        for i in start..end {
            o.push(at(a, i));
        }
    }
    *p = end;
}

/// `fts3ColumnlistCopy`: advance `*p` to the terminator (0x00 or 0x01) of
/// the column list at `*p`, appending the list to `out` if given.
pub(crate) fn columnlist_copy(out: Option<&mut Vec<u8>>, a: &[u8], p: &mut usize) {
    let start = *p;
    let mut end = *p;
    let mut c = 0u8;
    while 0xFE & (at(a, end) | c) != 0 {
        c = at(a, end) & 0x80;
        end += 1;
    }
    if let Some(o) = out {
        for i in start..end {
            o.push(at(a, i));
        }
    }
    *p = end;
}

/// `fts3ReadNextPos`.
pub(crate) fn read_next_pos(a: &[u8], p: &mut usize, pi: &mut i64) {
    if at(a, *p) & 0xFE != 0 {
        let (v, n) = get_varint32(a, *p);
        *p += n;
        *pi += i64::from(v);
        *pi -= 2;
    } else {
        *pi = POSITION_LIST_END;
    }
}

/// `fts3PutColNumber`: the bytes written (0 for column 0).
pub(crate) fn put_col_number(out: &mut Vec<u8>, i_col: i32) -> usize {
    if i_col != 0 {
        out.push(0x01);
        1 + put_varint(out, i64::from(i_col))
    } else {
        0
    }
}

/// `fts3PoslistMerge`: the union of the poslists at `*p1` and `*p2`,
/// appended to `out`.
pub(crate) fn poslist_merge(
    out: &mut Vec<u8>,
    a1: &[u8],
    p1: &mut usize,
    a2: &[u8],
    p2: &mut usize,
) -> Result<()> {
    let mut i_prev_col1 = 0;
    let mut i_prev_col2 = 0;
    while at(a1, *p1) != 0 || at(a2, *p2) != 0 {
        let i_col1;
        let i_col2;
        if at(a1, *p1) == POS_COLUMN {
            i_col1 = get_varint32(a1, *p1 + 1).0;
            if i_col1 <= i_prev_col1 || i_col1 == 0x7fff_ffff {
                return Err(corrupt());
            }
        } else if at(a1, *p1) == POS_END {
            i_col1 = 0x7fff_ffff;
        } else {
            i_col1 = 0;
        }
        if at(a2, *p2) == POS_COLUMN {
            i_col2 = get_varint32(a2, *p2 + 1).0;
            if i_col2 <= i_prev_col2 || i_col2 == 0x7fff_ffff {
                return Err(corrupt());
            }
        } else if at(a2, *p2) == POS_END {
            i_col2 = 0x7fff_ffff;
        } else {
            i_col2 = 0;
        }

        if i_col1 == i_col2 {
            let mut i1 = 0i64;
            let mut i2 = 0i64;
            let mut i_prev = 0i64;
            let n = put_col_number(out, i_col1);
            *p1 += n;
            *p2 += n;
            i_prev_col1 = i_col1;
            i_prev_col2 = i_col1;
            get_delta_varint(a1, p1, &mut i1);
            get_delta_varint(a2, p2, &mut i2);
            if i1 < 2 || i2 < 2 {
                break;
            }
            loop {
                let old1 = i1;
                let old2 = i2;
                put_delta_varint(out, &mut i_prev, if i1 < i2 { i1 } else { i2 });
                i_prev -= 2;
                if i1 == i2 {
                    read_next_pos(a1, p1, &mut i1);
                    read_next_pos(a2, p2, &mut i2);
                    if i1 <= old1 || i2 <= old2 {
                        return Err(corrupt());
                    }
                } else if i1 < i2 {
                    read_next_pos(a1, p1, &mut i1);
                    if i1 <= old1 {
                        return Err(corrupt());
                    }
                } else {
                    read_next_pos(a2, p2, &mut i2);
                    if i2 <= old2 {
                        return Err(corrupt());
                    }
                }
                if i1 == POSITION_LIST_END && i2 == POSITION_LIST_END {
                    break;
                }
            }
        } else if i_col1 < i_col2 {
            i_prev_col1 = i_col1;
            *p1 += put_col_number(out, i_col1);
            columnlist_copy(Some(out), a1, p1);
        } else {
            i_prev_col2 = i_col2;
            *p2 += put_col_number(out, i_col2);
            columnlist_copy(Some(out), a2, p2);
        }
    }
    out.push(POS_END);
    *p1 += 1;
    *p2 += 1;
    Ok(())
}

/// `FTS3_POSVAL_OK`.
fn posval_ok(x: i64) -> bool {
    (2..=0x7fff_ffff + 2).contains(&x)
}

/// `fts3PoslistPhraseMerge`: append to `out` the positions of the right
/// list (or the left, `is_save_left`) that follow a position of the left
/// list within `n_token` (exactly `n_token` with `is_exact`). Both lists
/// are consumed. Returns whether anything was written (a terminated
/// poslist).
#[allow(clippy::too_many_arguments)]
pub(crate) fn poslist_phrase_merge(
    out: &mut Vec<u8>,
    n_token: i32,
    is_save_left: bool,
    is_exact: bool,
    a1: &[u8],
    p1: &mut usize,
    a2: &[u8],
    p2: &mut usize,
) -> bool {
    let start = out.len();
    let n_token = i64::from(n_token);
    let mut i_col1 = 0;
    let mut i_col2 = 0;
    if at(a1, *p1) == POS_COLUMN {
        *p1 += 1;
        let (v, n) = get_varint32(a1, *p1);
        *p1 += n;
        i_col1 = v;
        if i_col1 == 0 {
            return false;
        }
    }
    if at(a2, *p2) == POS_COLUMN {
        *p2 += 1;
        let (v, n) = get_varint32(a2, *p2);
        *p2 += n;
        i_col2 = v;
        if i_col2 == 0 {
            return false;
        }
    }
    loop {
        if i_col1 == i_col2 {
            let save = out.len();
            let mut saved = true;
            let mut i_prev = 0i64;
            let mut i_pos1 = 0i64;
            let mut i_pos2 = 0i64;
            if i_col1 != 0 {
                out.push(POS_COLUMN);
                put_varint(out, i64::from(i_col1));
            }
            get_delta_varint(a1, p1, &mut i_pos1);
            get_delta_varint(a2, p2, &mut i_pos2);
            if !posval_ok(i_pos1) || !posval_ok(i_pos2) {
                // (The C code leaves the column header written here.)
                break;
            }
            i_pos1 -= 2;
            i_pos2 -= 2;
            loop {
                if i_pos2 == i_pos1 + n_token
                    || (!is_exact && i_pos2 > i_pos1 && i_pos2 <= i_pos1 + n_token)
                {
                    let i_save = if is_save_left { i_pos1 } else { i_pos2 };
                    put_delta_varint(out, &mut i_prev, i_save + 2);
                    i_prev -= 2;
                    saved = false;
                }
                if (!is_save_left && i_pos2 <= i_pos1 + n_token) || i_pos2 <= i_pos1 {
                    if at(a2, *p2) & 0xFE == 0 {
                        break;
                    }
                    get_delta_varint(a2, p2, &mut i_pos2);
                    if !posval_ok(i_pos2) {
                        break;
                    }
                    i_pos2 -= 2;
                } else {
                    if at(a1, *p1) & 0xFE == 0 {
                        break;
                    }
                    get_delta_varint(a1, p1, &mut i_pos1);
                    if !posval_ok(i_pos1) {
                        break;
                    }
                    i_pos1 -= 2;
                }
            }
            if saved {
                out.truncate(save);
            }
            columnlist_copy(None, a1, p1);
            columnlist_copy(None, a2, p2);
            if at(a1, *p1) == 0 || at(a2, *p2) == 0 {
                break;
            }
            *p1 += 1;
            let (v, n) = get_varint32(a1, *p1);
            *p1 += n;
            i_col1 = v;
            *p2 += 1;
            let (v, n) = get_varint32(a2, *p2);
            *p2 += n;
            i_col2 = v;
        } else if i_col1 < i_col2 {
            columnlist_copy(None, a1, p1);
            if at(a1, *p1) == 0 {
                break;
            }
            *p1 += 1;
            let (v, n) = get_varint32(a1, *p1);
            *p1 += n;
            i_col1 = v;
        } else {
            columnlist_copy(None, a2, p2);
            if at(a2, *p2) == 0 {
                break;
            }
            *p2 += 1;
            let (v, n) = get_varint32(a2, *p2);
            *p2 += n;
            i_col2 = v;
        }
    }
    poslist_copy(None, a2, p2);
    poslist_copy(None, a1, p1);
    if out.len() == start {
        return false;
    }
    out.push(0x00);
    true
}

/// `fts3PoslistNearMerge`: append to `out` the positions of the right
/// poslist (`a2[*p2..]`) close enough to the left one (`a1[*p1..]`).
/// Returns whether any position survives. The pointers are left where
/// the C code leaves them (past the left list, at the right list).
pub(crate) fn poslist_near_merge(
    out: &mut Vec<u8>,
    n_right: i32,
    n_left: i32,
    a1: &[u8],
    p1: &mut usize,
    a2: &[u8],
    p2: &mut usize,
) -> Result<bool> {
    let s1 = *p1;
    let s2 = *p2;
    let mut tmp1 = Vec::new();
    poslist_phrase_merge(&mut tmp1, n_right, false, false, a1, p1, a2, p2);
    *p1 = s1;
    *p2 = s2;
    let mut tmp2 = Vec::new();
    poslist_phrase_merge(&mut tmp2, n_left, true, false, a2, p2, a1, p1);
    if !tmp1.is_empty() && !tmp2.is_empty() {
        let mut x1 = 0;
        let mut x2 = 0;
        poslist_merge(out, &tmp1, &mut x1, &tmp2, &mut x2)?;
    } else if !tmp1.is_empty() {
        let mut x = 0;
        poslist_copy(Some(out), &tmp1, &mut x);
    } else if !tmp2.is_empty() {
        let mut x = 0;
        poslist_copy(Some(out), &tmp2, &mut x);
    } else {
        return Ok(false);
    }
    Ok(true)
}

/// `fts3GetDeltaVarint3`: read the next docid delta at `*p` (`None` once
/// `end` is reached).
pub(crate) fn get_delta_varint3(
    a: &[u8],
    p: &mut Option<usize>,
    end: usize,
    b_desc: bool,
    val: &mut i64,
) {
    if let Some(q) = *p {
        if q >= end {
            *p = None;
        } else {
            let (v, n) = get_varint_u(a, q);
            *p = Some(q + n);
            *val = if b_desc {
                (*val as u64).wrapping_sub(v) as i64
            } else {
                (*val as u64).wrapping_add(v) as i64
            };
        }
    }
}

/// `fts3PutDeltaVarint3`.
pub(crate) fn put_delta_varint3(
    out: &mut Vec<u8>,
    b_desc: bool,
    prev: &mut i64,
    first: &mut bool,
    val: i64,
) {
    let w = if !b_desc || !*first {
        (val as u64).wrapping_sub(*prev as u64)
    } else {
        (*prev as u64).wrapping_sub(val as u64)
    };
    put_varint(out, w as i64);
    *prev = val;
    *first = true;
}

/// `DOCID_CMP`.
#[inline]
pub(crate) fn docid_cmp(desc: bool, i1: i64, i2: i64) -> i64 {
    let c = match i1.cmp(&i2) {
        core::cmp::Ordering::Greater => 1,
        core::cmp::Ordering::Equal => 0,
        core::cmp::Ordering::Less => -1,
    };
    if desc { -c } else { c }
}

/// `fts3DoclistOrMerge`: the union of two doclists.
pub(crate) fn doclist_or_merge(b_desc: bool, a1: &[u8], a2: &[u8]) -> Result<Vec<u8>> {
    let mut i1 = 0i64;
    let mut i2 = 0i64;
    let mut i_prev = 0i64;
    let mut first = false;
    let mut p1 = Some(0usize);
    let mut p2 = Some(0usize);
    let mut out = Vec::with_capacity(a1.len() + a2.len() + FTS3_VARINT_MAX);
    get_delta_varint3(a1, &mut p1, a1.len(), false, &mut i1);
    get_delta_varint3(a2, &mut p2, a2.len(), false, &mut i2);
    while p1.is_some() || p2.is_some() {
        let diff = docid_cmp(b_desc, i1, i2);
        if let (Some(q1), Some(q2)) = (p1, p2)
            && diff == 0
        {
            put_delta_varint3(&mut out, b_desc, &mut i_prev, &mut first, i1);
            let mut x1 = q1;
            let mut x2 = q2;
            poslist_merge(&mut out, a1, &mut x1, a2, &mut x2)?;
            p1 = Some(x1);
            p2 = Some(x2);
            get_delta_varint3(a1, &mut p1, a1.len(), b_desc, &mut i1);
            get_delta_varint3(a2, &mut p2, a2.len(), b_desc, &mut i2);
        } else if p2.is_none() || (p1.is_some() && diff < 0) {
            put_delta_varint3(&mut out, b_desc, &mut i_prev, &mut first, i1);
            let mut x1 = p1.unwrap_or(0);
            poslist_copy(Some(&mut out), a1, &mut x1);
            p1 = Some(x1);
            get_delta_varint3(a1, &mut p1, a1.len(), b_desc, &mut i1);
        } else {
            put_delta_varint3(&mut out, b_desc, &mut i_prev, &mut first, i2);
            let mut x2 = p2.unwrap_or(0);
            poslist_copy(Some(&mut out), a2, &mut x2);
            p2 = Some(x2);
            get_delta_varint3(a2, &mut p2, a2.len(), b_desc, &mut i2);
        }
    }
    Ok(out)
}

/// `fts3DoclistPhraseMerge`: the right doclist (`right`, replaced) keeps
/// the positions with a left position exactly `n_dist` before.
pub(crate) fn doclist_phrase_merge(b_desc: bool, n_dist: i32, left: &[u8], right: &mut Vec<u8>) {
    let mut i1 = 0i64;
    let mut i2 = 0i64;
    let mut i_prev = 0i64;
    let mut first = false;
    let a2 = core::mem::take(right);
    let mut out = Vec::with_capacity(a2.len() + FTS3_VARINT_MAX);
    let mut p1 = Some(0usize);
    let mut p2 = Some(0usize);
    get_delta_varint3(left, &mut p1, left.len(), false, &mut i1);
    get_delta_varint3(&a2, &mut p2, a2.len(), false, &mut i2);
    while let (Some(q1), Some(q2)) = (p1, p2) {
        let diff = docid_cmp(b_desc, i1, i2);
        if diff == 0 {
            let save = out.len();
            let prev_save = i_prev;
            let first_save = first;
            put_delta_varint3(&mut out, b_desc, &mut i_prev, &mut first, i1);
            let mut x1 = q1;
            let mut x2 = q2;
            if !poslist_phrase_merge(&mut out, n_dist, false, true, left, &mut x1, &a2, &mut x2) {
                out.truncate(save);
                i_prev = prev_save;
                first = first_save;
            }
            p1 = Some(x1);
            p2 = Some(x2);
            get_delta_varint3(left, &mut p1, left.len(), b_desc, &mut i1);
            get_delta_varint3(&a2, &mut p2, a2.len(), b_desc, &mut i2);
        } else if diff < 0 {
            let mut x1 = q1;
            poslist_copy(None, left, &mut x1);
            p1 = Some(x1);
            get_delta_varint3(left, &mut p1, left.len(), b_desc, &mut i1);
        } else {
            let mut x2 = q2;
            poslist_copy(None, &a2, &mut x2);
            p2 = Some(x2);
            get_delta_varint3(&a2, &mut p2, a2.len(), b_desc, &mut i2);
        }
    }
    *right = out;
}

/// `sqlite3Fts3FirstFilter`: append `i_delta` and the position-0 entries
/// of `list` (a poslist without its terminator) to `out`. Returns the
/// bytes written.
pub(crate) fn first_filter(i_delta: i64, list: &[u8], out: &mut Vec<u8>) -> usize {
    let n0 = out.len();
    let mut written = false;
    let mut p = 0usize;
    let end = list.len();
    if at(list, p) != 0x01 {
        if at(list, p) == 0x02 {
            put_varint(out, i_delta);
            out.push(0x02);
            written = true;
        }
        columnlist_copy(None, list, &mut p);
    }
    while p < end {
        p += 1;
        let (i_col, n) = get_varint(list, p);
        p += n;
        if at(list, p) == 0x02 {
            if !written {
                put_varint(out, i_delta);
                written = true;
            }
            out.push(0x01);
            put_varint(out, i_col);
            out.push(0x02);
        }
        columnlist_copy(None, list, &mut p);
    }
    if written {
        out.push(0x00);
    }
    out.len() - n0
}

/// `fts3ReversePoslist`: `*p` is just past a poslist's terminator; move
/// it to the poslist's first byte.
pub(crate) fn reverse_poslist(a: &[u8], start: usize, pp: &mut usize) {
    let mut p = *pp as isize - 2;
    let st = start as isize;
    let mut c = 0u8;
    // Skip backwards past any trailing 0x00 bytes added by NearTrim().
    while p > st {
        c = at(a, p as usize);
        p -= 1;
        if c != 0 {
            break;
        }
    }
    // Search backwards for a varint with value zero.
    while p > st && ((at(a, p as usize) & 0x80) | c) != 0 {
        c = at(a, p as usize);
        p -= 1;
    }
    if p > st || (c == 0 && *pp as isize > p + 2) {
        p += 2;
    }
    let mut q = p as usize;
    loop {
        let b = at(a, q);
        q += 1;
        if b & 0x80 == 0 {
            break;
        }
    }
    *pp = q;
}

/// `sqlite3Fts3DoclistPrev`: step backwards through doclist `a`. `iter`
/// is `None` before the first call. Returns `(nList, eof)`.
pub(crate) fn doclist_prev(
    b_desc_idx: bool,
    a: &[u8],
    iter: &mut Option<usize>,
    docid: &mut i64,
    n_list: &mut usize,
    eof: &mut bool,
) {
    let n = a.len();
    match *iter {
        None => {
            let mut i_docid = 0i64;
            let mut p_next = 0usize;
            let mut p_docid = 0usize;
            let mut i_mul: i64 = 1;
            while p_docid < n {
                let (d, k) = get_varint(a, p_docid);
                p_docid += k;
                i_docid = i_docid.wrapping_add(i_mul.wrapping_mul(d));
                p_next = p_docid;
                poslist_copy(None, a, &mut p_docid);
                while p_docid < n && a[p_docid] == 0 {
                    p_docid += 1;
                }
                i_mul = if b_desc_idx { -1 } else { 1 };
            }
            *n_list = n.saturating_sub(p_next);
            *iter = Some(p_next);
            *docid = i_docid;
        }
        Some(p0) => {
            let i_mul: i64 = if b_desc_idx { -1 } else { 1 };
            let mut p = p0;
            let d = get_reverse_varint(a, &mut p, 0);
            *docid = docid.wrapping_sub(i_mul.wrapping_mul(d));
            if p == 0 {
                *eof = true;
            } else {
                let save = p;
                reverse_poslist(a, 0, &mut p);
                *n_list = save - p;
            }
            *iter = Some(p);
        }
    }
}

/// `sqlite3Fts3DoclistNext`: step forwards through doclist `a`.
pub(crate) fn doclist_next(
    b_desc_idx: bool,
    a: &[u8],
    iter: &mut Option<usize>,
    docid: &mut i64,
    eof: &mut bool,
) {
    let n = a.len();
    match *iter {
        None => {
            let (d, k) = get_varint(a, 0);
            *docid = d;
            *iter = Some(k);
        }
        Some(p0) => {
            let mut p = p0;
            poslist_copy(None, a, &mut p);
            while p < n && a[p] == 0 {
                p += 1;
            }
            if p >= n {
                *eof = true;
            } else {
                let (v, k) = get_varint(a, p);
                p += k;
                let m: i64 = if b_desc_idx { -1 } else { 1 };
                *docid = docid.wrapping_add(m.wrapping_mul(v));
            }
            *iter = Some(p);
        }
    }
}

/// `fts3DoclistCountDocids`.
pub(crate) fn doclist_count_docids(a: Option<&[u8]>) -> i32 {
    let mut n_doc = 0;
    if let Some(a) = a {
        let mut p = 0usize;
        while p < a.len() {
            n_doc += 1;
            loop {
                let b = at(a, p);
                p += 1;
                if b & 0x80 == 0 {
                    break;
                }
            }
            poslist_copy(None, a, &mut p);
        }
    }
    n_doc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dl(entries: &[(i64, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut prev = 0;
        for (d, pl) in entries {
            put_varint(&mut out, d - prev);
            prev = *d;
            out.extend_from_slice(pl);
        }
        out
    }

    #[test]
    fn or_merge_unions() {
        let a = dl(&[(1, &[2, 0]), (3, &[3, 0])]);
        let b = dl(&[(2, &[2, 0]), (3, &[2, 0])]);
        let m = doclist_or_merge(false, &a, &b).unwrap();
        // docs 1, 2, 3; doc 3 has positions 0 and 1.
        assert_eq!(m, dl(&[(1, &[2, 0]), (2, &[2, 0]), (3, &[2, 3, 0])]));
    }

    #[test]
    fn phrase_merge_adjacent() {
        // "a" at pos 0, "b" at pos 1 in doc 5.
        let a = dl(&[(5, &[2, 0])]);
        let mut b = dl(&[(5, &[3, 0])]);
        doclist_phrase_merge(false, 1, &a, &mut b);
        assert_eq!(b, dl(&[(5, &[3, 0])]));
        let mut c = dl(&[(5, &[4, 0])]);
        doclist_phrase_merge(false, 1, &a, &mut c);
        assert!(c.is_empty());
    }

    #[test]
    fn prev_and_next() {
        let a = dl(&[(1, &[2, 0]), (4, &[2, 3, 0]), (9, &[5, 0])]);
        let mut it = None;
        let mut d = 0;
        let mut eof = false;
        let mut seen = Vec::new();
        loop {
            doclist_next(false, &a, &mut it, &mut d, &mut eof);
            if eof {
                break;
            }
            seen.push(d);
        }
        assert_eq!(seen, [1, 4, 9]);
        let mut it = None;
        let mut d = 0;
        let mut eof = false;
        let mut n = 0;
        let mut seen = Vec::new();
        loop {
            doclist_prev(false, &a, &mut it, &mut d, &mut n, &mut eof);
            if eof {
                break;
            }
            seen.push(d);
        }
        assert_eq!(seen, [9, 4, 1]);
    }
}
