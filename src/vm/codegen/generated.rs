//! Generated columns (insert.c / expr.c / build.c): the column expression
//! (`sqlite3ColumnExpr` of a generated column, as `sqlite3AddGenerated`
//! stores it and `sqlite3EndTable` resolves it), `sqlite3ExprCodeGeneratedColumn`,
//! `sqlite3ComputeGeneratedColumns`, the generated-column branch of
//! `sqlite3ExprCodeGetColumnOfTable`, and the `iSelfTab` part of the
//! `TK_COLUMN` case of `sqlite3ExprCodeTarget`.
//!
//! SQLite marks columns being computed by setting `COLFLAG_NOTAVAIL` /
//! `COLFLAG_BUSY` on the schema's `Column` objects for the duration of the
//! code generation; the VM's schema is shared and immutable, so the
//! [`GenParse`] state of the [`Parse`] holds those transient flags instead.

use super::Parse;
use super::expr::{sqlite3_expr_code_copy, sqlite3_expr_code_get_column};
use super::resolve::{NC_GenCol, NameContext, sqlite3_resolve_expr_names};
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::schema::*;
use crate::vm::vdbe::P4;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// The transient `COLFLAG_NOTAVAIL` / `COLFLAG_BUSY` bits of the columns of
/// the tables whose generated columns are being coded.
#[derive(Debug, Default)]
pub struct GenParse {
    /// `(table name, per-column flags)`.
    flags: Vec<(String, Vec<u16>)>,
}

impl GenParse {
    fn slot(&mut self, tab: &Table) -> &mut Vec<u16> {
        let pos = match self
            .flags
            .iter()
            .position(|(n, _)| n.eq_ignore_ascii_case(&tab.name))
        {
            Some(p) => p,
            None => {
                self.flags
                    .push((tab.name.clone(), vec![0; tab.a_col.len()]));
                self.flags.len() - 1
            }
        };
        &mut self.flags[pos].1
    }
    /// `pTab->aCol[i].colFlags` restricted to the transient bits.
    pub fn get(&mut self, tab: &Table, i: usize) -> u16 {
        self.slot(tab)[i]
    }
    /// `colFlags |= f`.
    pub fn set(&mut self, tab: &Table, i: usize, f: u16) {
        self.slot(tab)[i] |= f;
    }
    /// `colFlags &= !f`.
    pub fn clear(&mut self, tab: &Table, i: usize, f: u16) {
        self.slot(tab)[i] &= !f;
    }
}

/// `sqlite3ColumnExpr` of generated column `i_col`: the expression as
/// `sqlite3AddGenerated` stores it (a bare column reference gets a unary
/// `+`, and the expression takes the column's affinity), resolved by
/// `sqlite3ResolveSelfReference` (`iCursor == -1`: column references are
/// coded through `Parse.iSelfTab`).
pub fn sqlite3_column_gen_expr(p: &mut Parse, tab: &Table, i_col: usize) -> Result<Expr> {
    let col = &tab.a_col[i_col];
    let Some(g) = &col.generated else {
        // Only called for COLFLAG_GENERATED columns, which have one.
        return Err(super::internal_error("generated column without expression"));
    };
    let mut x = expr_from_ddl_ast(g, &mut p.vars)?;
    // A parameter is "parameters prohibited in …" (resolve.c).
    if x.op == TK_ID {
        x = Expr::pexpr(TK_UPLUS, Some(x), None);
    }
    if x.op != TK_RAISE {
        x.aff_expr = col.affinity;
    }
    let mut src = SrcList {
        a: vec![SrcItem {
            z_name: tab.name.clone(),
            p_tab: Some(Rc::new(tab.clone())),
            i_cursor: -1,
            ..SrcItem::default()
        }],
    };
    let mut nc = NameContext {
        p_src_list: Some(&mut src),
        nc_flags: NC_GenCol,
    };
    // Resolved when the table was created; no authorizer calls now.
    super::auth::without_auth(p, |p| sqlite3_resolve_expr_names(p, &mut nc, &mut x))?;
    if x.has(EP_Subquery) {
        // CREATE TABLE / ADD COLUMN reject them ("subqueries prohibited in
        // generated columns"), and so does the schema load.
        return Err(super::internal_error("subqueries in a generated column"));
    }
    Ok(x)
}

/// A generated column's expression if it is a literal `sqlite3ValueFromExpr`
/// can evaluate (the `P4_MEM` default `sqlite3ColumnDefault` attaches to
/// `OP_Column`), else `None`.
pub fn gen_value_expr(g: &ast::Expr) -> Option<&ast::Expr> {
    use ast::{Expr as A, Literal as L, UnaryOp as U};
    match g {
        A::Literal(_, _) => Some(g),
        A::Paren(inner) => gen_value_expr(inner).map(|_| g),
        A::Unary {
            op: U::Negate,
            expr,
        } if matches!(&**expr, A::Literal(L::Integer(_) | L::Real(_), _)) => Some(g),
        _ => None,
    }
}

/// `sqlite3ExprCodeGeneratedColumn`: code generated column `i_col` of `tab`
/// into `reg_out`.
pub fn sqlite3_expr_code_generated_column(
    p: &mut Parse,
    tab: &Table,
    i_col: usize,
    reg_out: i32,
) -> Result<()> {
    let i_addr = if p.i_self_tab > 0 {
        p.v.add_op3(OP_IfNullRow, p.i_self_tab - 1, 0, reg_out)
    } else {
        0
    };
    let e = sqlite3_column_gen_expr(p, tab, i_col)?;
    sqlite3_expr_code_copy(p, &e, reg_out)?;
    let aff = tab.a_col[i_col].affinity;
    if tab.a_col[i_col].col_flags & COLFLAG_VIRTUAL != 0 && tab.tab_flags & TF_STRICT != 0 {
        // A VIRTUAL column of a STRICT table is type-checked as computed.
        p.may_abort();
        let p3 = 2 + i_col as i32;
        p.v.add_op4(
            OP_TypeCheck,
            reg_out,
            1,
            p3,
            P4::Table(Rc::new(tab.clone())),
        );
    } else if aff >= SQLITE_AFF_TEXT {
        p.v.add_op4(OP_Affinity, reg_out, 1, 0, P4::Dynamic(vec![aff]));
    }
    if i_addr != 0 {
        p.v.jump_here(i_addr);
    }
    Ok(())
}

/// The VIRTUAL-column branch of `sqlite3ExprCodeGetColumnOfTable`: compute
/// column `i_col` of the row under cursor `i_tab_cur` into `reg_out`.
pub fn code_virtual_column_of_table(
    p: &mut Parse,
    tab: &Table,
    i_tab_cur: i32,
    i_col: usize,
    reg_out: i32,
) -> Result<()> {
    if p.gen_cols.get(tab, i_col) & COLFLAG_BUSY != 0 {
        // sqlite3ErrorMsg: coding goes on, and a later loop's message
        // replaces this one (the statement fails at the end).
        let msg = format!("generated column loop on \"{}\"", tab.a_col[i_col].name);
        p.z_err_msg = Some(msg);
        return Ok(());
    }
    let saved_self_tab = p.i_self_tab;
    p.gen_cols.set(tab, i_col, COLFLAG_BUSY);
    p.i_self_tab = i_tab_cur + 1;
    let r = sqlite3_expr_code_generated_column(p, tab, i_col, reg_out);
    p.i_self_tab = saved_self_tab;
    p.gen_cols.clear(tab, i_col, COLFLAG_BUSY);
    r
}

/// The `iTable < 0` branch of the `TK_COLUMN` case of
/// `sqlite3ExprCodeTarget`: a column of the row being built in registers
/// (`iSelfTab < 0`: CHECK constraints, generated columns, index
/// expressions of a new row) or of the row under cursor `iSelfTab - 1`
/// (index expressions and partial-index WHERE clauses of a stored row).
pub fn code_self_tab_column(p: &mut Parse, x: &Expr, target: i32) -> Result<i32> {
    let tab = x.y_tab.clone().expect("column has table");
    let i_col = x.i_column as i32;
    if p.i_self_tab < 0 {
        if i_col < 0 {
            return Ok(-1 - p.i_self_tab);
        }
        let col = &tab.a_col[i_col as usize];
        let i_src = tab.column_to_storage(i_col as i16) as i32 - p.i_self_tab;
        if col.col_flags & COLFLAG_GENERATED != 0 {
            let i = i_col as usize;
            if p.gen_cols.get(&tab, i) & COLFLAG_BUSY != 0 {
                let msg = format!("generated column loop on \"{}\"", col.name);
                p.error_msg(msg.clone());
                return Err(Error::Error(msg));
            }
            p.gen_cols.set(&tab, i, COLFLAG_BUSY);
            if p.gen_cols.get(&tab, i) & COLFLAG_NOTAVAIL != 0 {
                sqlite3_expr_code_generated_column(p, &tab, i, i_src)?;
            }
            p.gen_cols.clear(&tab, i, COLFLAG_BUSY | COLFLAG_NOTAVAIL);
            return Ok(i_src);
        }
        if col.affinity == SQLITE_AFF_REAL {
            p.v.add_op2(OP_SCopy, i_src, target);
            p.v.add_op1(OP_RealAffinity, target);
            return Ok(target);
        }
        return Ok(i_src);
    }
    if p.i_self_tab == 0 {
        // A TK_COLUMN with iTable < 0 only appears in schema expressions,
        // coded with `iSelfTab` set.
        return Err(super::internal_error("column of no table"));
    }
    // Coding an expression that is part of an index where column names in
    // the index refer to the table to which the index belongs.
    let i_tab = p.i_self_tab - 1;
    sqlite3_expr_code_get_column(p, &tab, i_col, i_tab, target, x.op2)
}

/// `exprColumnFlagUnion` over the column references of `e`, with the
/// transient flags of [`GenParse`] included.
fn expr_column_flag_union(p: &mut Parse, tab: &Table, e: &Expr) -> u16 {
    let mut f = 0;
    if e.op == TK_COLUMN && e.i_column >= 0 {
        let i = e.i_column as usize;
        f |= tab.a_col[i].col_flags | p.gen_cols.get(tab, i);
    }
    if let Some(l) = &e.p_left {
        f |= expr_column_flag_union(p, tab, l);
    }
    if let Some(r) = &e.p_right {
        f |= expr_column_flag_union(p, tab, r);
    }
    if let Some(list) = &e.x_list {
        for it in &list.a {
            f |= expr_column_flag_union(p, tab, &it.p_expr);
        }
    }
    f
}

/// `sqlite3ComputeGeneratedColumns`: the ordinary columns of `tab` are in
/// registers from `i_reg_store`; compute the STORED and VIRTUAL ones.
pub fn sqlite3_compute_generated_columns(
    p: &mut Parse,
    i_reg_store: i32,
    tab: &Rc<Table>,
) -> Result<()> {
    // Apply the affinities of the regular columns first.
    super::insert::sqlite3_table_affinity(p, tab, i_reg_store);
    if tab.tab_flags & TF_HAS_STORED != 0 {
        let op = p.v.get_last_op();
        if op.opcode == OP_Affinity {
            // '@' (no affinity) for the stored columns not yet computed.
            if let P4::Dynamic(z) = &mut op.p4 {
                let mut jj = 0;
                for col in &tab.a_col {
                    if jj >= z.len() {
                        break;
                    }
                    if col.col_flags & COLFLAG_VIRTUAL != 0 {
                        continue;
                    }
                    if col.col_flags & COLFLAG_STORED != 0 {
                        z[jj] = SQLITE_AFF_NONE;
                    }
                    jj += 1;
                }
            }
        } else if op.opcode == OP_TypeCheck {
            // Generated columns are not checked by this OP_TypeCheck.
            op.p3 = 1;
        }
    }
    // First pass: mark every generated column "not available".
    for (i, col) in tab.a_col.iter().enumerate() {
        if col.col_flags & COLFLAG_GENERATED != 0 {
            p.gen_cols.set(tab, i, COLFLAG_NOTAVAIL);
        }
    }
    // Second pass: compute every column whose inputs are available.
    p.i_self_tab = -i_reg_store;
    let mut redo: Option<usize>;
    loop {
        let mut progress = false;
        redo = None;
        for i in 0..tab.a_col.len() {
            if p.gen_cols.get(tab, i) & COLFLAG_NOTAVAIL == 0 {
                continue;
            }
            p.gen_cols.set(tab, i, COLFLAG_BUSY);
            let e = sqlite3_column_gen_expr(p, tab, i)?;
            let code = expr_column_flag_union(p, tab, &e);
            p.gen_cols.clear(tab, i, COLFLAG_BUSY);
            if code & COLFLAG_NOTAVAIL != 0 {
                redo = Some(i);
                continue;
            }
            progress = true;
            let x = tab.column_to_storage(i as i16) as i32 + i_reg_store;
            sqlite3_expr_code_generated_column(p, tab, i, x)?;
            p.gen_cols.clear(tab, i, COLFLAG_NOTAVAIL);
        }
        if redo.is_none() || !progress {
            break;
        }
    }
    p.i_self_tab = 0;
    if let Some(i) = redo {
        // Clear the marks so a later statement-level error is not confused.
        for j in 0..tab.a_col.len() {
            p.gen_cols.clear(tab, j, COLFLAG_NOTAVAIL);
        }
        let msg = format!("generated column loop on \"{}\"", tab.a_col[i].name);
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    Ok(())
}
