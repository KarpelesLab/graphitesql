//! fts3_write.c: the `%_docsize` / `%_stat` records, `rebuild`, the
//! integrity check, the special INSERT commands and xUpdate
//! (`sqlite3Fts3UpdateMethod`).

use super::incrmerge::{do_autoincrmerge, do_incrmerge};
use super::io::*;
use super::merge::{do_optimize, pending_terms_flush};
use super::segment::*;
use super::table::Fts3Tab;
use super::tokenizer::Fts3Token;
use super::write::*;
use super::*;
use crate::error::{Error, Result};
use crate::value::Value;
use crate::vm::codegen::vtab::VtabCtx;
use crate::vm::vdbe::mem::Mem;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

fn int(v: i64) -> Value {
    Value::Integer(v)
}

/// `fts3EncodeIntArray`.
fn encode_int_array(a: &[u32]) -> Vec<u8> {
    let mut out = Vec::new();
    for &x in a {
        put_varint(&mut out, i64::from(x));
    }
    out
}

/// `fts3DecodeIntArray`.
fn decode_int_array(n: usize, buf: &[u8]) -> Vec<u32> {
    let mut a = vec![0u32; n];
    let n_buf = buf.len();
    if n_buf > 0 && buf[n_buf - 1] & 0x80 == 0 {
        let mut i = 0;
        let mut j = 0;
        while i < n && j < n_buf {
            let (x, k) = get_varint(buf, j);
            j += k;
            a[i] = (x & 0xffff_ffff) as u32;
            i += 1;
        }
    }
    a
}

/// `fts3InsertDocsize`.
fn insert_docsize(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>, a_sz: &[u32]) -> Result<()> {
    let blob = encode_int_array(&a_sz[..p.n_column as usize]);
    let id = p.i_prev_docid;
    p.sql(db, SQL_REPLACE_DOCSIZE, &[int(id), Value::Blob(blob)])?;
    Ok(())
}

/// `fts3UpdateDocTotals`.
fn update_doc_totals(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    a_sz_ins: &[u32],
    a_sz_del: &[u32],
    n_chng: i32,
) -> Result<()> {
    let n_stat = p.n_column as usize + 2;
    let r = p.sql(db, SQL_SELECT_STAT, &[int(0)])?;
    let mut a = match r.rows.first() {
        Some(row) => decode_int_array(n_stat, &v_blob(row.first()).unwrap_or_default()),
        None => vec![0u32; n_stat],
    };
    if n_chng < 0 && a[0] < (-n_chng) as u32 {
        a[0] = 0;
    } else {
        a[0] = a[0].wrapping_add(n_chng as u32);
    }
    for i in 0..p.n_column as usize + 1 {
        let mut x = a[i + 1];
        if x.wrapping_add(a_sz_ins[i]) < a_sz_del[i] {
            x = 0;
        } else {
            x = x.wrapping_add(a_sz_ins[i]).wrapping_sub(a_sz_del[i]);
        }
        a[i + 1] = x;
    }
    let blob = encode_int_array(&a);
    p.sql(db, SQL_REPLACE_STAT, &[int(0), Value::Blob(blob)])?;
    Ok(())
}

/// The rows of `SELECT <zReadExprlist>` (the whole content table).
fn read_all_content(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>) -> Result<Vec<Vec<Value>>> {
    let sql = format!("SELECT {}", p.z_read_exprlist);
    let c_sql = format!("SELECT {}", p.auth_read_exprlist(db));
    p.auth_once(db, &c_sql)?;
    let ign = core::mem::take(&mut p.auth.once_ign);
    Ok(p.sql_raw_ignoring(db, &sql, &[], &ign)?.rows)
}

/// `fts3DoRebuild`.
fn do_rebuild(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>) -> Result<()> {
    delete_all(p, db, false)?;
    let rows = read_all_content(p, db)?;
    let n_col = p.n_column as usize;
    let mut a_sz_ins = vec![0u32; n_col + 1];
    let a_sz_del = vec![0u32; n_col + 1];
    let mut n_entry = 0i32;
    let mut rc: Result<()> = Ok(());
    for row in &rows {
        let i_langid = langid_from_select(p, row);
        let mut a_sz = vec![0u32; n_col + 1];
        let mut r = pending_terms_docid(p, db, false, i_langid, v_int(row.first()));
        for i_col in 0..n_col {
            if r.is_err() {
                break;
            }
            if !p.ab_notindexed[i_col] {
                let z = row.get(i_col + 1).and_then(value_text);
                r = pending_terms_add(p, i_langid, z.as_deref(), i_col as i32, &mut a_sz[i_col]);
                a_sz[n_col] = a_sz[n_col].wrapping_add(z.as_ref().map_or(0, |z| z.len() as u32));
            }
        }
        if p.b_has_docsize && r.is_ok() {
            r = insert_docsize(p, db, &a_sz);
        }
        if r.is_err() {
            rc = r;
            break;
        }
        n_entry += 1;
        for i in 0..=n_col {
            a_sz_ins[i] = a_sz_ins[i].wrapping_add(a_sz[i]);
        }
    }
    if p.b_fts4 && rc.is_ok() {
        update_doc_totals(p, db, &a_sz_ins, &a_sz_del, n_entry)?;
    }
    rc
}

/// `fts3ChecksumEntry`.
fn checksum_entry(
    z_term: &[u8],
    i_langid: i32,
    i_index: i32,
    i_docid: i64,
    i_col: i32,
    i_pos: i32,
) -> u64 {
    let mut ret = i_docid as u64;
    let add = |ret: u64, v: u64| ret.wrapping_add((ret << 3).wrapping_add(v));
    ret = add(ret, i64::from(i_langid) as u64);
    ret = add(ret, i64::from(i_index) as u64);
    ret = add(ret, i64::from(i_col) as u64);
    ret = add(ret, i64::from(i_pos) as u64);
    for &c in z_term {
        // zTerm is a (signed) char array.
        ret = add(ret, i64::from(c as i8) as u64);
    }
    ret
}

/// `fts3ChecksumIndex`.
fn checksum_index(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_langid: i32,
    i_index: i32,
) -> Result<u64> {
    let mut cksum = 0u64;
    let mut csr = seg_reader_cursor(
        p,
        db,
        i_langid,
        i_index,
        FTS3_SEGCURSOR_ALL,
        None,
        false,
        true,
    )?;
    let filter = SegFilter {
        z_term: None,
        i_col: 0,
        flags: FTS3_SEGMENT_REQUIRE_POS | FTS3_SEGMENT_IGNORE_EMPTY | FTS3_SEGMENT_SCAN,
    };
    seg_reader_start(p, db, &mut csr, filter)?;
    while seg_reader_step(p, db, &mut csr)? {
        let a = &csr.a_doclist;
        let end = a.len();
        let mut q = 0usize;
        let (mut i_docid, n) = get_varint(a, q);
        q += n;
        let mut i_col = 0i32;
        let mut i_pos: u64 = 0;
        while q < end {
            let (mut i_val, n) = get_varint_u(a, q);
            q += n;
            if q < end {
                if i_val == 0 || i_val == 1 {
                    i_col = 0;
                    i_pos = 0;
                    if i_val != 0 {
                        let (c, n) = get_varint32(a, q);
                        q += n;
                        i_col = c;
                    } else {
                        let (v, n) = get_varint_u(a, q);
                        q += n;
                        i_val = v;
                        i_docid = if p.b_desc_idx {
                            (i_docid as u64).wrapping_sub(i_val) as i64
                        } else {
                            (i_docid as u64).wrapping_add(i_val) as i64
                        };
                    }
                } else {
                    i_pos = i_pos.wrapping_add(i_val - 2);
                    if i_pos > 0x7FFF_FFFF {
                        return Err(corrupt());
                    }
                    cksum ^= checksum_entry(
                        &csr.z_term,
                        i_langid,
                        i_index,
                        i_docid,
                        i_col,
                        i_pos as i32,
                    );
                }
            }
        }
    }
    Ok(cksum)
}

/// `sqlite3Fts3IntegrityCheck`: `Ok(true)` when the index matches the
/// content.
pub(crate) fn integrity_check(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>) -> Result<bool> {
    match integrity_check_inner(p, db) {
        Err(Error::Corrupt(_)) => Ok(false),
        r => r,
    }
}

fn integrity_check_inner(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>) -> Result<bool> {
    let mut cksum1 = 0u64;
    let mut cksum2 = 0u64;
    let b_contentless = p.z_content_tbl.as_deref() == Some("");
    let r = p.sql(
        db,
        SQL_SELECT_ALL_LANGID,
        &[int(i64::from(p.i_prev_langid)), int(i64::from(p.n_index))],
    )?;
    for row in &r.rows {
        let i_langid = v_int(row.first()) as i32;
        for i in 0..p.n_index {
            cksum1 ^= checksum_index(p, db, i_langid, i)?;
        }
    }
    if !b_contentless {
        let rows = read_all_content(p, db)?;
        let tokenizer = alloc::rc::Rc::clone(&p.tokenizer);
        for row in &rows {
            let i_docid = v_int(row.first());
            let i_lang = langid_from_select(p, row);
            for i_col in 0..p.n_column as usize {
                if p.ab_notindexed[i_col] {
                    continue;
                }
                let z = row.get(i_col + 1).and_then(value_text).unwrap_or_default();
                let z = match z.iter().position(|&c| c == 0) {
                    Some(i) => z[..i].to_vec(),
                    None => z,
                };
                let mut t = open_tokenizer(&*tokenizer, i_lang, &z)?;
                let mut tok = Fts3Token::default();
                while t.next(&mut tok)? {
                    cksum2 ^=
                        checksum_entry(&tok.token, i_lang, 0, i_docid, i_col as i32, tok.i_pos);
                    for i in 1..p.n_index as usize {
                        let np = p.a_index[i].n_prefix as usize;
                        if np <= tok.token.len() {
                            cksum2 ^= checksum_entry(
                                &tok.token[..np],
                                i_lang,
                                i as i32,
                                i_docid,
                                i_col as i32,
                                tok.i_pos,
                            );
                        }
                    }
                }
            }
        }
    }
    Ok(b_contentless || cksum1 == cksum2)
}

/// `fts3SpecialInsert`.
fn special_insert(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>, v: &Mem) -> Result<()> {
    let Some(z) = mem_text(v) else {
        return Err(rc_err(SQLITE_NOMEM));
    };
    let n = z.len();
    if n == 8 && strnicmp_eq(&z, b"optimize", 8) {
        do_optimize(p, db, false)?;
        Ok(())
    } else if n == 7 && strnicmp_eq(&z, b"rebuild", 7) {
        do_rebuild(p, db)
    } else if n == 15 && strnicmp_eq(&z, b"integrity-check", 15) {
        if integrity_check(p, db)? {
            Ok(())
        } else {
            Err(corrupt())
        }
    } else if n > 6 && strnicmp_eq(&z, b"merge=", 6) {
        let param = cstr(&z[6..]);
        do_incrmerge(p, db, param)
    } else if n > 10 && strnicmp_eq(&z, b"automerge=", 10) {
        let param = cstr(&z[10..]);
        do_autoincrmerge(p, db, param)
    } else if n == 5 && strnicmp_eq(&z, b"flush", 5) {
        pending_terms_flush(p, db)
    } else {
        Err(rc_err(SQLITE_ERROR))
    }
}

/// A C string's bytes (up to the first NUL).
fn cstr(z: &[u8]) -> &[u8] {
    match z.iter().position(|&c| c == 0) {
        Some(i) => &z[..i],
        None => z,
    }
}

/// `fts3IsEmpty`.
fn is_empty(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>, rowid: &Value) -> Result<bool> {
    if p.z_content_tbl.is_some() {
        return Ok(false);
    }
    let r = p.sql(db, SQL_IS_EMPTY, core::slice::from_ref(rowid))?;
    Ok(v_int(first(&r)) != 0)
}

/// `fts3DeleteByRowid`.
fn delete_by_rowid(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    rowid: &Value,
    n_chng: &mut i32,
    a_sz_del: &mut [u32],
) -> Result<bool> {
    let found = delete_terms(p, db, rowid, a_sz_del)?;
    let mut emptied = false;
    if found {
        if is_empty(p, db, rowid)? {
            delete_all(p, db, true)?;
            *n_chng = 0;
            emptied = true;
        } else {
            *n_chng -= 1;
            if p.z_content_tbl.is_none() {
                p.sql(db, SQL_DELETE_CONTENT, core::slice::from_ref(rowid))?;
            }
            if p.b_has_docsize {
                p.sql(db, SQL_DELETE_DOCSIZE, core::slice::from_ref(rowid))?;
            }
        }
    }
    Ok(emptied)
}

/// `SQLITE_REPLACE` (`sqlite3_vtab_on_conflict`).
const SQLITE_REPLACE: u8 = 5;

/// `sqlite3Fts3UpdateMethod`: returns the rowid of an inserted row.
pub(crate) fn update_method(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    ap_val: &[Mem],
) -> Result<i64> {
    let n_arg = ap_val.len();
    let n_col = p.n_column as usize;
    let mut rowid: i64 = 0;
    if p.b_lock != 0 {
        return Err(rc_err(SQLITE_ERROR));
    }
    p.n_write = p.n_write.wrapping_add(1);
    if n_arg > 1 && ap_val[0].value_type() == 5 && ap_val[n_col + 2].value_type() != 5 {
        special_insert(p, db, &ap_val[n_col + 2])?;
        return Ok(rowid);
    }
    if n_arg > 1 && (ap_val[2 + n_col + 2].int_value() as i32) < 0 {
        return Err(rc_err(SQLITE_CONSTRAINT));
    }
    let mut a_sz_del = vec![0u32; (n_col + 1) * 2];
    let mut a_sz_ins = vec![0u32; n_col + 1];
    let mut n_chng: i32 = 0;
    let mut b_insert_done = false;
    // fts3Writelock: a no-op DELETE that only takes a table lock.
    if p.n_pending_data == 0 {
        p.auth_stmt(db, SQL_DELETE_SEGDIR_LEVEL, &[Value::Null])?;
    }
    if n_arg > 1 && p.z_content_tbl.is_none() {
        let mut new_rowid = &ap_val[3 + n_col];
        if new_rowid.value_type() == 5 {
            new_rowid = &ap_val[1];
        }
        if new_rowid.value_type() != 5
            && (ap_val[0].value_type() == 5 || ap_val[0].int_value() != new_rowid.int_value())
        {
            if db.on_conflict == SQLITE_REPLACE {
                let v = new_rowid.to_value();
                if delete_by_rowid(p, db, &v, &mut n_chng, &mut a_sz_del[..])? {
                    for x in a_sz_del.iter_mut() {
                        *x = 0;
                    }
                }
            } else {
                rowid = insert_data(p, db, ap_val)?;
                b_insert_done = true;
            }
        }
    }
    if ap_val[0].value_type() != 5 {
        let v = ap_val[0].to_value();
        if delete_by_rowid(p, db, &v, &mut n_chng, &mut a_sz_del[..])? {
            for x in a_sz_del.iter_mut() {
                *x = 0;
            }
        }
    }
    if n_arg > 1 {
        let i_langid = ap_val[2 + n_col + 2].int_value() as i32;
        let mut r: Result<()> = Ok(());
        if !b_insert_done {
            match insert_data(p, db, ap_val) {
                Ok(id) => rowid = id,
                Err(e) => {
                    r = Err(
                        if err_rc(&e) == SQLITE_CONSTRAINT && p.z_content_tbl.is_none() {
                            corrupt()
                        } else {
                            e
                        },
                    );
                }
            }
        }
        if r.is_ok() {
            r = pending_terms_docid(p, db, false, i_langid, rowid);
        }
        if r.is_ok() {
            r = insert_terms(p, i_langid, ap_val, &mut a_sz_ins);
        }
        if p.b_has_docsize && r.is_ok() {
            r = insert_docsize(p, db, &a_sz_ins);
        }
        r?;
        n_chng += 1;
    }
    if p.b_fts4 {
        let (del, _) = a_sz_del.split_at(n_col + 1);
        update_doc_totals(p, db, &a_sz_ins, del, n_chng)?;
    }
    Ok(rowid)
}
