//! AUTOINCREMENT (insert.c): `autoIncBegin`, `sqlite3AutoincrementBegin`,
//! `autoIncStep` and `sqlite3AutoincrementEnd`, which keep the
//! `sqlite_sequence` table in step with the largest rowid ever inserted into
//! each AUTOINCREMENT table.

use super::Parse;
use super::build::sqlite3_open_table;
use crate::error::{Error, Result};
use crate::vm::opcodes::*;
use crate::vm::schema::*;
use crate::vm::vdbe::*;
use alloc::rc::Rc;

/// `struct AutoincInfo`: one AUTOINCREMENT table written by the statement.
#[derive(Debug, Clone)]
pub struct AutoincInfo {
    /// `pTab`.
    pub p_tab: Rc<Table>,
    /// `iDb`.
    pub i_db: i32,
    /// `regCtr`: the max-rowid register. `regCtr-1` holds the table name,
    /// `regCtr+1` the rowid of its `sqlite_sequence` row and `regCtr+2` the
    /// original maximum.
    pub reg_ctr: i32,
}

/// `pParse->db->aDb[iDb].pSchema->pSeqTab`.
fn seq_tab(p: &Parse, i_db: i32) -> Option<Rc<Table>> {
    p.db_schema(i_db).find_table("sqlite_sequence").cloned()
}

/// `autoIncBegin`: allocate the four registers of an AUTOINCREMENT table
/// (once per table) and return its counter register, or 0.
pub fn auto_inc_begin(p: &mut Parse, tab: &Rc<Table>) -> Result<i32> {
    if tab.tab_flags & TF_AUTOINCREMENT == 0 {
        return Ok(0);
    }
    match seq_tab(p, tab.i_db.max(0)) {
        Some(s) if s.has_rowid() && s.n_col() == 2 => {}
        _ => {
            // pParse->rc = SQLITE_CORRUPT_SEQUENCE (SQLITE_CORRUPT | 2<<8).
            return Err(Error::CorruptCode(
                "database disk image is malformed".into(),
                523,
            ));
        }
    }
    if let Some(info) = p.ins.a_ainc.iter().find(|a| Rc::ptr_eq(&a.p_tab, tab)) {
        return Ok(info.reg_ctr);
    }
    // The registers belong to the top-level program (`pToplevel->nMem`).
    let n_mem = if p.trig.is_sub {
        &mut p.trig.top_n_mem
    } else {
        &mut p.n_mem
    };
    *n_mem += 1; // the table name
    *n_mem += 1;
    let reg_ctr = *n_mem;
    *n_mem += 2; // rowid in sqlite_sequence + original max value
    // New entries go to the head of the C list (`pInfo->pNext = pAinc`).
    p.ins.a_ainc.insert(
        0,
        AutoincInfo {
            p_tab: tab.clone(),
            i_db: tab.i_db.max(0),
            reg_ctr,
        },
    );
    Ok(reg_ctr)
}

/// `sqlite3AutoincrementBegin`: load each counter from `sqlite_sequence`
/// (coded by `sqlite3FinishCoding` after the `OP_Transaction`).
pub fn sqlite3_autoincrement_begin(p: &mut Parse) {
    if p.ins.a_ainc.is_empty() {
        return;
    }
    let list = p.ins.a_ainc.clone();
    for info in &list {
        let mem_id = info.reg_ctr;
        let Some(seq) = seq_tab(p, info.i_db) else {
            continue;
        };
        sqlite3_open_table(p, 0, info.i_db, &seq, OP_OpenRead);
        p.v.load_string(mem_id - 1, &info.p_tab.name);
        // The autoInc[] VdbeOpList.
        let base = p.v.current_addr();
        p.v.add_op3(OP_Null, 0, mem_id, mem_id + 2);
        p.v.add_op2(OP_Rewind, 0, base + 10);
        p.v.add_op3(OP_Column, 0, 0, mem_id);
        p.v.add_op3(OP_Ne, mem_id - 1, base + 9, mem_id);
        p.v.change_p5(SQLITE_JUMPIFNULL as u16);
        p.v.add_op2(OP_Rowid, 0, mem_id + 1);
        p.v.add_op3(OP_Column, 0, 1, mem_id);
        p.v.add_op2(OP_AddImm, mem_id, 0);
        p.v.add_op2(OP_Copy, mem_id, mem_id + 2);
        p.v.add_op2(OP_Goto, 0, base + 11);
        p.v.add_op2(OP_Next, 0, base + 2);
        p.v.add_op2(OP_Integer, 0, mem_id);
        p.v.add_op0(OP_Close);
        if p.n_tab == 0 {
            p.n_tab = 1;
        }
    }
}

/// `autoIncStep`: fold the new rowid into the counter.
pub fn auto_inc_step(p: &mut Parse, mem_id: i32, reg_rowid: i32) {
    if mem_id > 0 {
        p.v.add_op2(OP_MemMax, mem_id, reg_rowid);
    }
}

/// The `if( pParse->nested==0 && pParse->pTriggerTab==0 )
/// sqlite3AutoincrementEnd(pParse)` of the INSERT, UPDATE and DELETE
/// compilers: only the top-level statement writes the counters back.
pub fn autoincrement_end_toplevel(p: &mut Parse) {
    if p.nested == 0 && p.trig.p_trigger_tab.is_none() {
        sqlite3_autoincrement_end(p);
    }
}

/// `sqlite3AutoincrementEnd`: write changed counters back to
/// `sqlite_sequence`.
pub fn sqlite3_autoincrement_end(p: &mut Parse) {
    if p.ins.a_ainc.is_empty() {
        return;
    }
    let list = p.ins.a_ainc.clone();
    for info in &list {
        let mem_id = info.reg_ctr;
        let i_rec = p.get_temp_reg();
        let addr = p.v.current_addr() + 7;
        p.v.add_op3(OP_Le, mem_id + 2, addr, mem_id);
        let Some(seq) = seq_tab(p, info.i_db) else {
            continue;
        };
        sqlite3_open_table(p, 0, info.i_db, &seq, OP_OpenWrite);
        // The autoIncEnd[] VdbeOpList.
        let base = p.v.current_addr();
        p.v.add_op2(OP_NotNull, mem_id + 1, base + 2);
        p.v.add_op2(OP_NewRowid, 0, mem_id + 1);
        p.v.add_op3(OP_MakeRecord, mem_id - 1, 2, i_rec);
        p.v.add_op3(OP_Insert, 0, i_rec, mem_id + 1);
        p.v.change_p5(OPFLAG_APPEND);
        p.v.add_op0(OP_Close);
        p.release_temp_reg(i_rec);
    }
}
