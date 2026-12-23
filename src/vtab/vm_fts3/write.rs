//! fts3_write.c: the pending-terms tables, the segment readers
//! (`Fts3SegReader`, `Fts3MultiSegReader`) and writers, segment merges,
//! incremental merges, the docsize / doctotal records, the integrity
//! check, the special INSERT commands and xUpdate.
//!
//! The statements on the shadow tables are fts3_write.c's own
//! ([`super::io`]); `%_segments` blocks are read directly from the
//! b-tree, as `sqlite3_blob_read` does.

use super::io::*;
use super::table::Fts3Tab;
use super::tokenizer::Fts3Token;
use super::*;
use crate::error::Result;
use crate::value::Value;
use crate::vm::codegen::vtab::VtabCtx;
use crate::vm::vdbe::mem::Mem;
use alloc::format;
use alloc::vec::Vec;

/// `sizeof(Fts3HashElem)` on a 64-bit build (the pending-data estimate).
const SIZEOF_HASH_ELEM: i64 = 40;

fn int(v: i64) -> Value {
    Value::Integer(v)
}

impl Fts3Tab {
    /// Run statement `e` of `fts3SqlStmt` with parameters `vars`.
    pub(crate) fn sql(
        &mut self,
        db: &mut VtabCtx<'_, '_>,
        e: usize,
        vars: &[Value],
    ) -> Result<Ran> {
        self.auth_stmt(db, e, vars)?;
        let sql = sql_text(
            e,
            &self.z_name,
            &self.z_read_exprlist,
            &self.z_write_exprlist,
        );
        let ign = core::mem::take(&mut self.auth.stmt_ign[e]);
        let r = self.sql_raw_ignoring(db, &sql, vars, &ign);
        self.auth.stmt_ign[e] = ign;
        r
    }

    /// [`sql_raw`](Self::sql_raw) of a statement prepared with the
    /// `SQLITE_IGNORE` answers `ign` (an ignored column reads NULL, an
    /// ignored write does nothing).
    pub(crate) fn sql_raw_ignoring(
        &mut self,
        db: &mut VtabCtx<'_, '_>,
        sql: &str,
        vars: &[Value],
        ign: &[crate::vm::codegen::auth::AuthAnswer],
    ) -> Result<Ran> {
        if ign.is_empty() {
            return self.sql_raw(db, sql, vars);
        }
        let r = super::io::run_ignoring(db, self.i_db, sql, vars, None, ign)?;
        self.n_shadow_changes += r.n_change;
        Ok(r)
    }

    /// Run the statement `sql` (on the table's database).
    pub(crate) fn sql_raw(
        &mut self,
        db: &mut VtabCtx<'_, '_>,
        sql: &str,
        vars: &[Value],
    ) -> Result<Ran> {
        let r = run(db, self.i_db, &mut self.stmts, sql, vars, None)?;
        self.n_shadow_changes += r.n_change;
        Ok(r)
    }

    /// `getAbsoluteLevel`.
    pub(crate) fn absolute_level(&self, i_langid: i32, i_index: i32, i_level: i32) -> i64 {
        let base = (i64::from(i_langid) * i64::from(self.n_index) + i64::from(i_index))
            * FTS3_SEGDIR_MAXLEVEL;
        base + i64::from(i_level)
    }
}

// ---------------------------------------------------------------------
// Pending lists
// ---------------------------------------------------------------------

/// `struct PendingList`: a doclist being built (`aData`/`nData`; the C
/// buffer always holds a 0x00 at `aData[nData]`, implicit here).
#[derive(Debug, Default, Clone)]
pub(crate) struct PendingList {
    /// `aData[0..nData]`.
    pub data: Vec<u8>,
    /// `iLastDocid`.
    pub i_last_docid: i64,
    /// `iLastCol`.
    pub i_last_col: i64,
    /// `iLastPos`.
    pub i_last_pos: i64,
}

/// `fts3PendingListAppendVarint`.
pub(crate) fn pending_list_append_varint(p: &mut Option<PendingList>, i: i64) {
    let l = p.get_or_insert_with(PendingList::default);
    put_varint(&mut l.data, i);
}

/// `fts3PendingListAppend`.
pub(crate) fn pending_list_append(
    p: &mut Option<PendingList>,
    i_docid: i64,
    i_col: i64,
    i_pos: i64,
) {
    let new_doc = match p {
        None => true,
        Some(l) => l.i_last_docid != i_docid,
    };
    if new_doc {
        let i_delta =
            (i_docid as u64).wrapping_sub(p.as_ref().map_or(0, |l| l.i_last_docid) as u64);
        if let Some(l) = p.as_mut() {
            // The 0x00 terminating the previous position list.
            l.data.push(0);
        }
        pending_list_append_varint(p, i_delta as i64);
        let l = p.as_mut().expect("list");
        l.i_last_col = -1;
        l.i_last_pos = 0;
        l.i_last_docid = i_docid;
    }
    let l = p.as_mut().expect("list");
    if i_col > 0 && l.i_last_col != i_col {
        put_varint(&mut l.data, 1);
        put_varint(&mut l.data, i_col);
        l.i_last_col = i_col;
        l.i_last_pos = 0;
    }
    if i_col >= 0 {
        put_varint(&mut l.data, 2 + i_pos - l.i_last_pos);
        l.i_last_pos = i_pos;
    }
}

/// `fts3PendingTermsAddOne`.
fn pending_terms_add_one(p: &mut Fts3Tab, i_col: i32, i_pos: i32, i_index: usize, z: &[u8]) {
    let n_token = z.len() as i64;
    let i_prev_docid = p.i_prev_docid;
    let mut list = p.a_index[i_index].h_pending.remove(z);
    if let Some(l) = &list {
        p.n_pending_data -= l.data.len() as i64 + n_token + SIZEOF_HASH_ELEM;
    }
    pending_list_append(&mut list, i_prev_docid, i64::from(i_col), i64::from(i_pos));
    let l = list.expect("list");
    p.n_pending_data += l.data.len() as i64 + n_token + SIZEOF_HASH_ELEM;
    p.a_index[i_index].h_pending.insert(z.to_vec(), l);
}

/// `fts3PendingTermsAdd`: tokenize `z_text` into the pending terms (the
/// docid is `p.i_prev_docid`). Adds the number of tokens to `*pn_word`.
pub(crate) fn pending_terms_add(
    p: &mut Fts3Tab,
    i_langid: i32,
    z_text: Option<&[u8]>,
    i_col: i32,
    pn_word: &mut u32,
) -> Result<()> {
    let Some(z_text) = z_text else {
        *pn_word = 0;
        return Ok(());
    };
    // zText is a C string: it ends at the first NUL.
    let z_text = match z_text.iter().position(|&c| c == 0) {
        Some(i) => &z_text[..i],
        None => z_text,
    };
    let tokenizer = alloc::rc::Rc::clone(&p.tokenizer);
    let mut csr = open_tokenizer(&*tokenizer, i_langid, z_text)?;
    let mut n_word: i32 = 0;
    let mut tok = Fts3Token::default();
    let mut rc: Result<()> = Ok(());
    loop {
        match csr.next(&mut tok) {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => {
                rc = Err(e);
                break;
            }
        }
        let i_pos = tok.i_pos;
        if i_pos >= n_word {
            n_word = i_pos + 1;
        }
        if i_pos < 0 || tok.token.is_empty() {
            rc = Err(rc_err(SQLITE_ERROR));
            break;
        }
        pending_terms_add_one(p, i_col, i_pos, 0, &tok.token);
        for i in 1..p.a_index.len() {
            let n_prefix = p.a_index[i].n_prefix as usize;
            if tok.token.len() < n_prefix {
                continue;
            }
            let pre = tok.token[..n_prefix].to_vec();
            pending_terms_add_one(p, i_col, i_pos, i, &pre);
        }
    }
    *pn_word = pn_word.wrapping_add(n_word as u32);
    rc
}

/// `sqlite3Fts3OpenTokenizer`.
pub(crate) fn open_tokenizer<'a>(
    t: &'a dyn super::tokenizer::Fts3Tokenizer,
    i_langid: i32,
    z: &'a [u8],
) -> Result<alloc::boxed::Box<dyn super::tokenizer::Fts3TokenizerCursor + 'a>> {
    let mut c = t.open(z)?;
    if t.has_languageid() {
        c.languageid(i_langid)?;
    }
    Ok(c)
}

/// `fts3PendingTermsDocid`.
pub(crate) fn pending_terms_docid(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    b_delete: bool,
    i_langid: i32,
    i_docid: i64,
) -> Result<()> {
    if i_docid < p.i_prev_docid
        || (i_docid == p.i_prev_docid && !p.b_prev_delete)
        || p.i_prev_langid != i_langid
        || p.n_pending_data > p.n_max_pending_data
    {
        super::merge::pending_terms_flush(p, db)?;
    }
    p.i_prev_docid = i_docid;
    p.i_prev_langid = i_langid;
    p.b_prev_delete = b_delete;
    Ok(())
}

/// `sqlite3Fts3PendingTermsClear`.
pub(crate) fn pending_terms_clear(p: &mut Fts3Tab) {
    for ix in &mut p.a_index {
        ix.h_pending.clear();
    }
    p.n_pending_data = 0;
}

/// `sqlite3_value_text` of a register (`None` for NULL).
pub(crate) fn mem_text(m: &Mem) -> Option<Vec<u8>> {
    if m.value_type() == 5 {
        return None;
    }
    let mut c = m.clone();
    if c.value_type() != 3 && c.value_type() != 4 {
        c.stringify(false);
    }
    Some(c.z.clone())
}

/// `sqlite3_value_bytes`.
fn mem_bytes(m: &Mem) -> u32 {
    match m.value_type() {
        5 => 0,
        3 | 4 => m.z.len() as u32,
        _ => {
            let mut c = m.clone();
            c.stringify(false);
            c.z.len() as u32
        }
    }
}

/// `sqlite3_column_text` of a value (`None` for NULL).
pub(crate) fn value_text(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Text(t) => Some(t.as_bytes().to_vec()),
        Value::Blob(b) => Some(b.clone()),
        v => v_blob(Some(v)),
    }
}

/// `fts3InsertTerms`.
pub(crate) fn insert_terms(
    p: &mut Fts3Tab,
    i_langid: i32,
    ap_val: &[Mem],
    a_sz: &mut [u32],
) -> Result<()> {
    let n_col = p.n_column as usize;
    for i in 2..n_col + 2 {
        let i_col = i - 2;
        if !p.ab_notindexed[i_col] {
            let z = mem_text(&ap_val[i]);
            pending_terms_add(p, i_langid, z.as_deref(), i_col as i32, &mut a_sz[i_col])?;
            a_sz[n_col] = a_sz[n_col].wrapping_add(mem_bytes(&ap_val[i]));
        }
    }
    Ok(())
}

/// `fts3InsertData`: the docid of the new row.
pub(crate) fn insert_data(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    ap_val: &[Mem],
) -> Result<i64> {
    let n_col = p.n_column as usize;
    if p.z_content_tbl.is_some() {
        let mut row = &ap_val[n_col + 3];
        if row.value_type() == 5 {
            row = &ap_val[1];
        }
        if row.value_type() != 1 {
            return Err(rc_err(SQLITE_CONSTRAINT));
        }
        return Ok(row.int_value());
    }
    // INSERT INTO %_content VALUES(?, ?, ...): ?1 the docid, then the
    // columns (apVal[1..]), then the language id.
    let mut vars: Vec<Value> = ap_val[1..].iter().map(Mem::to_value).collect();
    let n_param = 1 + n_col + usize::from(p.z_languageid.is_some());
    vars.truncate(n_param);
    if p.z_languageid.is_some() {
        vars[n_col + 1] = int(i64::from(ap_val[n_col + 4].int_value() as i32));
    }
    if ap_val[3 + n_col].value_type() != 5 {
        if ap_val[0].value_type() == 5 && ap_val[1].value_type() != 5 {
            // A rowid/docid conflict.
            return Err(rc_err(SQLITE_ERROR));
        }
        vars[0] = ap_val[3 + n_col].to_value();
    }
    p.sql(db, SQL_CONTENT_INSERT, &vars)?;
    Ok(db.env.last_insert_rowid.get())
}

/// `fts3DeleteAll`.
pub(crate) fn delete_all(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>, b_content: bool) -> Result<()> {
    pending_terms_clear(p);
    if b_content {
        p.sql(db, SQL_DELETE_ALL_CONTENT, &[])?;
    }
    p.sql(db, SQL_DELETE_ALL_SEGMENTS, &[])?;
    p.sql(db, SQL_DELETE_ALL_SEGDIR, &[])?;
    if p.b_has_docsize {
        p.sql(db, SQL_DELETE_ALL_DOCSIZE, &[])?;
    }
    if p.b_has_stat != 0 {
        p.sql(db, SQL_DELETE_ALL_STAT, &[])?;
    }
    Ok(())
}

/// `langidFromSelect`.
pub(crate) fn langid_from_select(p: &Fts3Tab, row: &[Value]) -> i32 {
    if p.z_languageid.is_some() {
        v_int(row.get(p.n_column as usize + 1)) as i32
    } else {
        0
    }
}

/// `fts3DeleteTerms`: returns whether the row was found.
pub(crate) fn delete_terms(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    rowid: &Value,
    a_sz: &mut [u32],
) -> Result<bool> {
    let r = p.sql(
        db,
        SQL_SELECT_CONTENT_BY_ROWID,
        core::slice::from_ref(rowid),
    )?;
    let Some(row) = r.rows.into_iter().next() else {
        return Ok(false);
    };
    let i_langid = langid_from_select(p, &row);
    let i_docid = v_int(row.first());
    pending_terms_docid(p, db, true, i_langid, i_docid)?;
    let n_col = p.n_column as usize;
    for i in 1..=n_col {
        let i_col = i - 1;
        if !p.ab_notindexed[i_col] {
            let v = row.get(i).cloned().unwrap_or(Value::Null);
            let z = value_text(&v);
            pending_terms_add(p, i_langid, z.as_deref(), -1, &mut a_sz[i_col])?;
            a_sz[n_col] = a_sz[n_col].wrapping_add(z.as_ref().map_or(0, |z| z.len() as u32));
        }
    }
    Ok(true)
}

/// `fts3AllocateSegdirIdx`.
pub(crate) fn allocate_segdir_idx(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_langid: i32,
    i_index: i32,
    i_level: i32,
) -> Result<i32> {
    let lvl = p.absolute_level(i_langid, i_index, i_level);
    let r = p.sql(db, SQL_NEXT_SEGMENT_INDEX, &[int(lvl)])?;
    let i_next = v_int(first(&r)) as i32;
    if i_next >= p.merge_count() {
        super::merge::segment_merge(p, db, i_langid, i_index, i_level)?;
        Ok(0)
    } else {
        Ok(i_next)
    }
}

/// `sqlite3Fts3ReadBlock`: the `%_segments` blob `i_blockid` (a missing
/// row or a value that is not text or a blob is corruption).
pub(crate) fn read_block(p: &Fts3Tab, db: &VtabCtx<'_, '_>, i_blockid: i64) -> Result<Vec<u8>> {
    use crate::vtab::vm_shadow as sh;
    let Some(src) = db.src(p.i_db) else {
        return Err(corrupt());
    };
    let cookie = src.header().schema_cookie;
    let root = match p.seg_root.get() {
        Some((c, r)) if c == cookie => r,
        _ => {
            let rows = sh::master_rows(src)?;
            let Some(root) = sh::table_root(&rows, &format!("{}_segments", p.z_name)) else {
                return Err(rc_err(SQLITE_ERROR));
            };
            p.seg_root.set(Some((cookie, root)));
            root
        }
    };
    match sh::read_row(src, root, i_blockid)? {
        Some(rec) => match rec.get(1) {
            Some(Value::Blob(b)) => Ok(b.clone()),
            Some(Value::Text(t)) => Ok(t.as_bytes().to_vec()),
            _ => Err(corrupt()),
        },
        None => Err(corrupt()),
    }
}
