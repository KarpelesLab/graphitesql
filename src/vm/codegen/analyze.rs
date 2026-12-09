//! `ANALYZE` (analyze.c), as built without `SQLITE_ENABLE_STAT4` (the
//! reference build): only `sqlite_stat1` is written; an existing
//! `sqlite_stat4` / `sqlite_stat3` is cleared.
//!
//! The `stat_init` / `stat_push` / `stat_get` functions the program calls
//! run in `vdbe::exec_analyze`.

use super::Parse;
use super::build::{sqlite3_open_table, sqlite3_vdbe_set_p4_key_info};
use super::ddl::{sqlite3_nested_parse, z_sql};
use super::pragma::{HashTab, tbl_hash};
use crate::error::{Error, Result};
use crate::vm::opcodes::*;
use crate::vm::schema::{
    FuncDef, Index, SQLITE_NULLEQ, Table, XN_EXPR, XN_ROWID, sqlite3_locate_coll_seq,
};
use crate::vm::vdbe::{OPFLAG_APPEND, P4};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// `statInitFuncdef.zName`.
pub const STAT_INIT: &str = "stat_init";
/// `statPushFuncdef.zName`.
pub const STAT_PUSH: &str = "stat_push";
/// `statGetFuncdef.zName`.
pub const STAT_GET: &str = "stat_get";

/// `OPFLAG_P2ISREG`.
const OPFLAG_P2ISREG: u16 = 0x10;

/// The `FuncDef` of one of the three statistics functions.
fn stat_funcdef(name: &str, n_arg: i16) -> Rc<FuncDef> {
    Rc::new(FuncDef {
        name: String::from(name),
        n_arg,
        // SQLITE_UTF8
        func_flags: 1,
        i_arg: 0,
        x_finalize: false,
        x_value: false,
        vtab_func: None,
    })
}

/// `sqlite3Analyze`. `name` is the single name of `ANALYZE name` (the
/// parser keeps only the object name of `ANALYZE schema.name`, so that form
/// is declined).
pub fn sqlite3_analyze(p: &mut Parse, name: Option<&str>) -> Result<()> {
    if z_sql(p)?.contains('.') {
        return Err(Error::Unsupported("vm: ANALYZE schema.name"));
    }
    match name {
        // Form 1: every database but TEMP (graphite attaches none here).
        None => analyze_database(p, 0)?,
        Some(z) if z.eq_ignore_ascii_case("main") => analyze_database(p, 0)?,
        Some(z) if z.eq_ignore_ascii_case("temp") => {
            return Err(Error::Unsupported("vm: ANALYZE temp"));
        }
        Some(z) => {
            // Form 3: an index, else a table.
            let idx = p.schema.tables.iter().find_map(|t| {
                t.p_index
                    .iter()
                    .find(|ix| ix.name.eq_ignore_ascii_case(z))
                    .map(|ix| (Rc::clone(t), Rc::clone(ix)))
            });
            if let Some((tab, ix)) = idx {
                analyze_table(p, &tab, Some(&ix))?;
            } else if let Some(tab) = p.schema.find_table(z).map(Rc::clone) {
                analyze_table(p, &tab, None)?;
            } else {
                // A view, virtual table, unmodelled index or a missing name.
                return Err(Error::Unsupported("vm: ANALYZE of an unmodelled object"));
            }
        }
    }
    // db->nSqlExec==0
    p.v.add_op0(OP_Expire);
    Ok(())
}

/// `analyzeDatabase`.
fn analyze_database(p: &mut Parse, i_db: i32) -> Result<()> {
    let tables = tbl_hash(p, i_db)?;
    p.begin_write_operation(false, i_db);
    let i_stat_cur = p.n_tab;
    p.n_tab += 3;
    open_stat_table(p, i_db, i_stat_cur, None, "")?;
    let i_mem = p.n_mem + 1;
    let i_tab = p.n_tab;
    for t in &tables {
        if let HashTab::Table(t) = t {
            analyze_one_table(p, t, None, i_stat_cur, i_mem, i_tab)?;
        }
    }
    load_analysis(p, i_db);
    Ok(())
}

/// `analyzeTable`.
fn analyze_table(p: &mut Parse, tab: &Rc<Table>, only_idx: Option<&Rc<Index>>) -> Result<()> {
    let i_db = 0;
    p.begin_write_operation(false, i_db);
    let i_stat_cur = p.n_tab;
    p.n_tab += 3;
    match only_idx {
        Some(ix) => open_stat_table(p, i_db, i_stat_cur, Some(&ix.name), "idx")?,
        None => open_stat_table(p, i_db, i_stat_cur, Some(&tab.name), "tbl")?,
    }
    let (i_mem, i_tab) = (p.n_mem + 1, p.n_tab);
    analyze_one_table(p, tab, only_idx, i_stat_cur, i_mem, i_tab)?;
    load_analysis(p, i_db);
    Ok(())
}

/// `loadAnalysis`.
fn load_analysis(p: &mut Parse, i_db: i32) {
    p.v.add_op1(OP_LoadAnalysis, i_db);
}

/// `openStatTable`: create `sqlite_stat1` if missing, or clear (or delete
/// the `z_where` rows of) the statistics tables that exist; then open
/// `sqlite_stat1` for writing on cursor `i_stat_cur`.
fn open_stat_table(
    p: &mut Parse,
    i_db: i32,
    i_stat_cur: i32,
    z_where: Option<&str>,
    z_where_type: &str,
) -> Result<()> {
    const A_TABLE: [(&str, &str); 3] = [
        ("sqlite_stat1", "tbl,idx,stat"),
        ("sqlite_stat4", ""),
        ("sqlite_stat3", ""),
    ];
    const N_TO_OPEN: usize = 1;
    let mut a_root = [0i32; 3];
    let mut a_create_tbl = [0u16; 3];
    for (i, (z_tab, z_cols)) in A_TABLE.iter().enumerate() {
        let root = p
            .ddl
            .objects
            .iter()
            .find(|o| {
                o.obj_type == crate::schema::ObjectType::Table && o.name.eq_ignore_ascii_case(z_tab)
            })
            .map(|o| o.rootpage);
        match root {
            None => {
                if i < N_TO_OPEN {
                    sqlite3_nested_parse(p, &format!("CREATE TABLE \"main\".{z_tab}({z_cols})"))?;
                    a_root[i] = p.ddl.reg_root;
                    a_create_tbl[i] = OPFLAG_P2ISREG;
                }
            }
            Some(tnum) => {
                a_root[i] = tnum as i32;
                if let Some(z) = z_where {
                    let sql = format!(
                        "DELETE FROM \"main\".{z_tab} WHERE {z_where_type}={}",
                        super::ddl::quote_q(Some(z))
                    );
                    sqlite3_nested_parse(p, &sql)?;
                } else {
                    // No pre-update hook: delete all rows directly.
                    p.v.add_op2(OP_Clear, tnum as i32, i_db);
                }
            }
        }
    }
    for i in 0..N_TO_OPEN {
        p.v.add_op4_int(OP_OpenWrite, i_stat_cur + i as i32, a_root[i], i_db, 3);
        p.v.change_p5(a_create_tbl[i]);
        p.v.comment(String::from(A_TABLE[i].0));
    }
    Ok(())
}

/// `analyzeVdbeCommentIndexWithColumnName`.
fn comment_index_column(p: &mut Parse, tab: &Table, idx: &Index, k: usize) {
    let i = idx.ai_column[k];
    let c = if i == XN_ROWID {
        format!("{}.rowid", idx.name)
    } else if i == XN_EXPR {
        format!("{}.expr({k})", idx.name)
    } else {
        format!("{}.{}", idx.name, tab.a_col[i as usize].name)
    };
    p.v.comment(c);
}

/// `analyzeOneTable`: the statistics of the indexes of `tab` (or only
/// `only_idx`).
fn analyze_one_table(
    p: &mut Parse,
    tab: &Rc<Table>,
    only_idx: Option<&Rc<Index>>,
    i_stat_cur: i32,
    mut i_mem: i32,
    mut i_tab: i32,
) -> Result<()> {
    let mut alloc = || {
        i_mem += 1;
        i_mem - 1
    };
    let reg_new_rowid = alloc();
    let reg_stat = alloc();
    let reg_chng = alloc();
    let reg_rowid = alloc();
    let reg_temp = alloc();
    let reg_temp2 = alloc();
    let reg_tabname = alloc();
    let reg_idxname = alloc();
    let reg_stat1 = alloc();
    let reg_prev = i_mem;
    p.touch_register(i_mem);
    // Views and virtual tables are not in the VM's table list; system
    // tables are skipped.
    if tab.name.len() >= 7 && tab.name[..7].eq_ignore_ascii_case("sqlite_") {
        return Ok(());
    }
    let i_db = 0;
    if !super::auth::auth_check_db(p, super::auth::action::ANALYZE, &tab.name, None, i_db)? {
        return Ok(());
    }
    let i_tab_cur = i_tab;
    i_tab += 1;
    let i_idx_cur = i_tab;
    i_tab += 1;
    p.n_tab = p.n_tab.max(i_tab);
    sqlite3_open_table(p, i_tab_cur, i_db, tab, OP_OpenRead);
    p.v.load_string(reg_tabname, &tab.name);

    let mut need_table_cnt = true;
    for idx in &tab.p_index {
        if only_idx.is_some_and(|o| !Rc::ptr_eq(o, idx)) {
            continue;
        }
        if idx.p_part_idx_where.is_none() {
            need_table_cnt = false;
        }
        let (n_col, z_idx_name, n_col_test) = if !tab.has_rowid() && idx.is_primary_key() {
            let n = i32::from(idx.n_key_col);
            (n, tab.name.as_str(), n - 1)
        } else {
            let n = i32::from(idx.n_column);
            let t = if idx.uniq_not_null {
                i32::from(idx.n_key_col) - 1
            } else {
                n - 1
            };
            (n, idx.name.as_str(), t)
        };
        p.v.load_string(reg_idxname, z_idx_name);
        p.v.comment(format!("Analysis for {}.{}", tab.name, z_idx_name));
        p.touch_register(reg_prev + n_col_test);

        p.v.add_op3(OP_OpenRead, i_idx_cur, idx.tnum as i32, i_db);
        sqlite3_vdbe_set_p4_key_info(p, idx)?;
        p.v.comment(idx.name.clone());

        p.v.add_op2(OP_Integer, p.ddl.analysis_limit, reg_temp2);
        p.v.add_op2(OP_Integer, n_col, reg_stat + 1);
        p.v.add_op2(OP_Integer, i32::from(idx.n_key_col), reg_rowid);
        // OptimizationDisabled(db, SQLITE_Stat4)
        p.v.add_op3(OP_Count, i_idx_cur, reg_temp, 0);
        super::expr::sqlite3_vdbe_add_function_call(
            p,
            0,
            reg_stat + 1,
            reg_stat,
            4,
            stat_funcdef(STAT_INIT, 4),
            0,
        );
        let mut addr_goto_end = p.v.add_op1(OP_Rewind, i_idx_cur);
        p.v.add_op2(OP_Integer, 0, reg_chng);
        let mut addr_next_row = p.v.current_addr();

        if n_col_test > 0 {
            let end_distinct_test = p.make_label();
            p.v.add_op0(OP_Goto);
            addr_next_row = p.v.current_addr();
            if n_col_test == 1 && idx.n_key_col == 1 && idx.is_unique() {
                p.v.add_op2(OP_NotNull, reg_prev, end_distinct_test);
            }
            let mut a_goto_chng = Vec::with_capacity(n_col_test as usize);
            for i in 0..n_col_test {
                let coll = sqlite3_locate_coll_seq(idx.coll_name(i as usize))
                    .ok_or(Error::Unsupported("vm: collation"))?;
                p.v.add_op2(OP_Integer, i, reg_chng);
                p.v.add_op3(OP_Column, i_idx_cur, i, reg_temp);
                comment_index_column(p, tab, idx, i as usize);
                a_goto_chng.push(p.v.add_op4(OP_Ne, reg_temp, 0, reg_prev + i, P4::CollSeq(coll)));
                p.v.change_p5(u16::from(SQLITE_NULLEQ));
            }
            p.v.add_op2(OP_Integer, n_col_test, reg_chng);
            p.v.goto(end_distinct_test);
            p.v.jump_here(addr_next_row - 1);
            for (i, &a) in a_goto_chng.iter().enumerate() {
                p.v.jump_here(a);
                p.v.add_op3(OP_Column, i_idx_cur, i as i32, reg_prev + i as i32);
                comment_index_column(p, tab, idx, i);
            }
            p.resolve_label(end_distinct_test);
        }

        super::expr::sqlite3_vdbe_add_function_call(
            p,
            1,
            reg_stat,
            reg_temp,
            2,
            stat_funcdef(STAT_PUSH, 2),
            0,
        );
        if p.ddl.analysis_limit != 0 {
            let j1 = p.v.add_op1(OP_IsNull, reg_temp);
            let j2 = p.v.add_op1(OP_If, reg_temp);
            let j3 = p.v.add_op4_int(OP_SeekGT, i_idx_cur, 0, reg_prev, 1);
            p.v.jump_here(j1);
            p.v.add_op2(OP_Next, i_idx_cur, addr_next_row);
            p.v.jump_here(j2);
            p.v.jump_here(j3);
        } else {
            p.v.add_op2(OP_Next, i_idx_cur, addr_next_row);
        }

        if idx.p_part_idx_where.is_some() {
            // A partial index may get a zero-entry row.
            p.v.jump_here(addr_goto_end);
            addr_goto_end = 0;
        }
        // callStatGet
        super::expr::sqlite3_vdbe_add_function_call(
            p,
            0,
            reg_stat,
            reg_stat1,
            1,
            stat_funcdef(STAT_GET, 1),
            0,
        );
        p.v.add_op4(OP_MakeRecord, reg_tabname, 3, reg_temp, P4::Static("BBB"));
        p.v.add_op2(OP_NewRowid, i_stat_cur, reg_new_rowid);
        p.v.add_op3(OP_Insert, i_stat_cur, reg_temp, reg_new_rowid);
        p.v.change_p5(OPFLAG_APPEND);
        if addr_goto_end != 0 {
            p.v.jump_here(addr_goto_end);
        }
    }

    if only_idx.is_none() && need_table_cnt {
        p.v.comment(tab.name.clone());
        p.v.add_op2(OP_Count, i_tab_cur, reg_stat1);
        let j_zero_rows = p.v.add_op1(OP_IfNot, reg_stat1);
        p.v.add_op2(OP_Null, 0, reg_idxname);
        p.v.add_op4(OP_MakeRecord, reg_tabname, 3, reg_temp, P4::Static("BBB"));
        p.v.add_op2(OP_NewRowid, i_stat_cur, reg_new_rowid);
        p.v.add_op3(OP_Insert, i_stat_cur, reg_temp, reg_new_rowid);
        p.v.change_p5(OPFLAG_APPEND);
        p.v.jump_here(j_zero_rows);
    }
    Ok(())
}
