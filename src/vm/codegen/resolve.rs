//! Name resolution (resolve.c): bind identifiers to table columns.
//!
//! Ports `lookupName` (including result-alias references, of this or an
//! outer context) and the parts of `resolveExprStep` this VM uses. The
//! `NameContext.pNext` chain of subqueries is `Parse.sq.nc_stack`
//! (subqueries area).

use super::Parse;
use super::expr::sqlite3_expr_vector_size;
use super::func::*;
use super::is_rowid_name;
use super::tree::*;
use crate::error::{Error, Result};
use crate::vm::schema::SQLITE_AFF_INTEGER;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// `struct NameContext` (single level).
pub struct NameContext<'a> {
    /// `pSrcList`.
    pub p_src_list: Option<&'a mut SrcList>,
    /// `ncFlags` (`NC_*`).
    pub nc_flags: u32,
}

/// `NC_Where`: resolving the WHERE clause of a SELECT.
pub const NC_Where: u32 = 0x100000;

/// `sqlite3ErrorMsg` during name resolution: the latest message wins, and
/// the error is counted (`pParse->nErr`), so the next node that reaches the
/// end of `resolveExprStep` aborts the walk. Its offset is not known until
/// [`record_error_offset_of_expr`] sets it.
fn set_error(p: &mut Parse, msg: String) {
    p.z_err_msg = Some(msg);
    p.err_offset = ErrOffset::Unknown;
    p.agg.n_nc_err += 1;
}

/// The source offset of the current error (`db->errByteOffset`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ErrOffset {
    /// Not known to this port (graphite's AST carried no span for the
    /// token): the connection locates the error in the statement text
    /// (`connection::caret`).
    #[default]
    Unknown,
    /// SQLite reports the error with no position (-1).
    None,
    /// The byte offset of the offending token in the statement text.
    At(usize),
}

/// `sqlite3RecordErrorOffsetOfExpr` (printf.c): the offset of the first
/// node down the `pLeft` chain of `e` that has one; join-constraint nodes
/// (whose `w` holds `iJoin`) and offset-less operator nodes are skipped.
/// A column `tbl.col` (TK_ID with its qualifier in `p_left`) yields the
/// column-name token's offset: the connection steps back over `tbl .` to the
/// qualifier, where SQLite's TK_DOT error lands.
pub fn error_offset_of_expr(e: &Expr) -> ErrOffset {
    let mut e = e;
    loop {
        let on = e.has(EP_OuterON | EP_InnerON);
        if !on && e.w_i_ofst < 0 {
            return ErrOffset::Unknown;
        }
        if e.has(EP_Reduced | EP_TokenOnly) {
            return ErrOffset::None;
        }
        if !on && e.w_i_ofst > 0 {
            break;
        }
        if !on && e.w_i_ofst == 0 && !e.has(EP_FromDDL) && (e.op == TK_ID || e.op == TK_FUNCTION) {
            // Every identifier and call SQLite parses has an offset; one
            // built here without a span (a `*` expansion, …) is unknown.
            return ErrOffset::Unknown;
        }
        if e.op == TK_ID {
            // The qualifier of `tbl.col` is not a TK_DOT operand here.
            return ErrOffset::None;
        }
        match e.p_left.as_deref() {
            Some(l) => e = l,
            None => return ErrOffset::None,
        }
    }
    if e.has(EP_FromDDL) {
        return ErrOffset::None;
    }
    ErrOffset::At(e.w_i_ofst as usize)
}

/// `sqlite3RecordErrorOffsetOfExpr(db, e)` for the current error.
fn record_error_offset_of_expr(p: &mut Parse, e: &Expr) {
    p.err_offset = error_offset_of_expr(e);
}

/// The error a failed compilation reports: a resolution error whose source
/// offset is known (`sqlite3_error_offset`) becomes
/// [`Error::ErrorAt`] (`usize::MAX` = SQLite reports no position).
pub fn error_with_offset(p: &Parse, e: Error) -> Error {
    match e {
        Error::Error(m) if p.z_err_msg.as_deref() == Some(m.as_str()) => match p.err_offset {
            ErrOffset::Unknown => Error::Error(m),
            ErrOffset::None => Error::ErrorAt(m, usize::MAX),
            ErrOffset::At(o) => Error::ErrorAt(m, o),
        },
        e => e,
    }
}

/// `sqlite3ErrorMsg` + `pNC->nNcErr++`: record an error and let the walk
/// go on.
fn nc_error(p: &mut Parse, msg: String) {
    set_error(p, msg);
}

/// `notValidImpl`: "`what` prohibited in CHECK constraints" (index
/// expressions, generated columns, partial index WHERE clauses, after the
/// `NC_*` context), made a NULL when `null` is given; the error is `at`'s.
pub(super) fn not_valid_impl(
    p: &mut Parse,
    nc: &NameContext,
    what: &str,
    null: Option<&mut Expr>,
    at: &Expr,
) {
    let z_in = if nc.nc_flags & NC_IdxExpr != 0 {
        "index expressions"
    } else if nc.nc_flags & NC_IsCheck != 0 {
        "CHECK constraints"
    } else if nc.nc_flags & NC_GenCol != 0 {
        "generated columns"
    } else {
        "partial index WHERE clauses"
    };
    // sqlite3ErrorMsg: the latest message wins (the walk goes on after a
    // non-deterministic function).
    p.z_err_msg = Some(format!("{what} prohibited in {z_in}"));
    p.err_offset = error_offset_of_expr(at);
    if let Some(e) = null {
        e.op = TK_NULL;
    }
}

/// The error of an aborted resolution: the current message.
fn pending_error(p: &Parse) -> Error {
    Error::Error(p.z_err_msg.clone().unwrap_or_default())
}

/// `lookupName`: resolve the `TK_ID` node `e` (with an optional table
/// qualifier in `p_left`). The name contexts are searched from the
/// innermost (`nc`) outward through the enclosing contexts of subqueries
/// (`Parse.sq.nc_stack`, top = nearest), as the C `pNC->pNext` chain.
fn lookup_name(p: &mut Parse, nc: &mut NameContext, e: &mut Expr) -> Result<()> {
    let z_col = e.u_token.clone().unwrap_or_default();
    let z_tab: Option<String> = e.p_left.as_ref().and_then(|l| l.u_token.clone());
    // `DB.TBL.COL`: the database name hangs off the table qualifier.
    let mut z_db: Option<String> = e
        .p_left
        .as_ref()
        .and_then(|l| l.p_left.as_ref())
        .and_then(|d| d.u_token.clone());
    // The schema `z_db` names (`pSchema`; `None` when there is no such
    // database, so nothing matches).
    let mut p_schema: Option<i32> = None;
    if let Some(z) = &z_db {
        if nc.nc_flags & (NC_PartIdx | NC_IsCheck) != 0 {
            // Database qualifiers are silently ignored inside CHECK
            // constraints and partial indexes.
            z_db = None;
        } else {
            p_schema = p.find_db_name(z);
        }
    }
    let mut cnt = 0;
    let mut cnt_tab = 0;
    let mut p_match: Option<usize> = None;
    // `pFJMatch`: the matches of a FULL JOIN … USING column.
    let mut fj_match: Option<ExprList> = None;
    // The level of the matching context: 0 = `nc`, k = the k-th enclosing
    // context (`nc_stack[len - k]`).
    let n_outer = p.sq.nc_stack.len();
    let mut level = 0;
    loop {
        let src: Option<&mut SrcList> = if level == 0 {
            nc.p_src_list.as_deref_mut()
        } else {
            Some(&mut p.sq.nc_stack[n_outer - level].src)
        };
        if let Some(src) = src {
            for idx in 0..src.a.len() {
                // The earlier match, for a FULL JOIN's coalesce().
                let prev = p_match
                    .and_then(|m| src.a.get(m))
                    .map(|m| (m.i_cursor, m.p_tab.clone()));
                let item = &mut src.a[idx];
                let Some(tab) = item.p_tab.clone() else {
                    continue;
                };
                if super::from::is_nested_from(item) {
                    // A parenthesized join: match the `DB.TABLE.NAME` of
                    // its result columns.
                    let mut hit = false;
                    let jointype = item.jointype;
                    // `sqlite3IdListIndex(pItem->u3.pUsing, zCol)>=0`.
                    let using_col = item
                        .using
                        .as_ref()
                        .is_some_and(|u| u.iter().any(|n| n.eq_ignore_ascii_case(&z_col)));
                    let sub = item.p_select.as_deref_mut().expect("nested FROM");
                    for j in 0..sub.p_e_list.a.len() {
                        let Some(b_rowid) = super::from::sqlite3_match_e_name(
                            &sub.p_e_list.a[j],
                            Some(&z_col),
                            z_tab.as_deref(),
                            z_db.as_deref(),
                        ) else {
                            continue;
                        };
                        if !b_rowid {
                            if cnt > 0 {
                                if !using_col || p_match == Some(idx) {
                                    // Ambiguous: cnt goes above 1 (two
                                    // tables, or this one item matching a
                                    // USING term twice).
                                    fj_match = None;
                                } else if jointype & JT_RIGHT == 0 {
                                    continue;
                                } else if jointype & JT_LEFT == 0 {
                                    cnt = 0;
                                    fj_match = None;
                                } else if let Some((i_cursor, p_tab)) = &prev {
                                    // A FULL JOIN: a coalesce() of the matches.
                                    let m = SrcItem {
                                        i_cursor: *i_cursor,
                                        p_tab: p_tab.clone(),
                                        ..SrcItem::default()
                                    };
                                    extend_fj_match(&mut fj_match, &m, e.i_column);
                                }
                            }
                            cnt += 1;
                            hit = true;
                        } else if cnt > 0 {
                            continue;
                        }
                        cnt_tab += 1;
                        p_match = Some(idx);
                        e.i_column = j as i16;
                        sub.p_e_list.a[j].b_used = true;
                        if sub.p_e_list.a[j].b_using_term {
                            break;
                        }
                    }
                    if hit || z_tab.is_none() {
                        continue;
                    }
                }
                let item = &src.a[idx];
                if let Some(zt) = &z_tab {
                    if let Some(zd) = &z_db {
                        // `pTab->pSchema`: none for an ephemeral table.
                        let tab_schema = (tab.i_db >= 0).then_some(tab.i_db);
                        if tab_schema != p_schema {
                            continue;
                        }
                        if p_schema.is_none() && zd != "*" {
                            continue;
                        }
                    }
                    match item.z_alias.as_deref() {
                        Some(a) => {
                            if !zt.eq_ignore_ascii_case(a) {
                                continue;
                            }
                        }
                        None => {
                            if !zt.eq_ignore_ascii_case(&tab.name)
                                && (tab.tnum != 1
                                    || !is_valid_schema_table_name(zt, &tab, z_db.is_some()))
                            {
                                continue;
                            }
                        }
                    }
                }
                if let Some(j) = tab.column_index(&z_col) {
                    if cnt > 0 {
                        // USING columns of a join (planner/joins area).
                        let in_using = item
                            .using
                            .as_ref()
                            .is_some_and(|u| u.iter().any(|n| n.eq_ignore_ascii_case(&z_col)));
                        if !in_using {
                            // Two tables with the same column: ambiguous.
                            fj_match = None;
                        } else if item.jointype & JT_RIGHT == 0 {
                            // An INNER or LEFT JOIN: use the left-most table.
                            continue;
                        } else if item.jointype & JT_LEFT == 0 {
                            // A RIGHT JOIN: use the right-most table.
                            cnt = 0;
                            fj_match = None;
                        } else {
                            // A FULL JOIN: a coalesce() of the matches.
                            let m = &src.a[p_match.expect("previous match")];
                            extend_fj_match(&mut fj_match, m, e.i_column);
                        }
                    }
                    cnt += 1;
                    p_match = Some(idx);
                    e.i_column = if j as i16 == tab.i_pkey { -1 } else { j as i16 };
                    if let Some(sub) = src.a[idx].p_select.as_deref_mut()
                        && sub.sel_flags & SF_NestedFrom != 0
                    {
                        sub.p_e_list.a[j].b_used = true;
                    }
                }
                if cnt == 0 && tab.tab_flags & super::subquery::TF_NoVisibleRowid == 0 {
                    cnt_tab += 1;
                    p_match = Some(idx);
                }
            }
            if let Some(m) = p_match {
                let item = &src.a[m];
                e.i_table = item.i_cursor;
                e.y_tab = item.p_tab.clone();
                if item.jointype & (JT_LEFT | JT_LTORJ) != 0 {
                    e.flags |= EP_CanBeNull;
                }
            }
        }
        // Perhaps the name is a reference to the ROWID.
        if cnt == 0
            && cnt_tab >= 1
            && p_match.is_some()
            && nc.nc_flags & (NC_IdxExpr | NC_GenCol) == 0
            && is_rowid_name(&z_col)
        {
            cnt = cnt_tab;
            let nested = match (level, p_match) {
                (0, Some(m)) => nc
                    .p_src_list
                    .as_deref()
                    .is_some_and(|s| super::from::is_nested_from(&s.a[m])),
                (_, Some(m)) => {
                    super::from::is_nested_from(&p.sq.nc_stack[n_outer - level].src.a[m])
                }
                _ => false,
            };
            if !nested {
                e.i_column = -1;
            }
            e.aff_expr = SQLITE_AFF_INTEGER;
        }
        // A result-set alias (`SELECT a+b AS x … WHERE x<10`), of this
        // context or of an outer one (`SELECT a AS k … ORDER BY (SELECT k)`).
        if cnt == 0 && z_tab.is_none() {
            let (flags, list) = if level == 0 {
                (nc.nc_flags, p.agg.p_e_list.as_ref())
            } else {
                let f = &p.sq.nc_stack[n_outer - level];
                (f.nc_flags, f.ue_list.as_ref())
            };
            let found = if flags & NC_UEList != 0 {
                list.and_then(|el| {
                    el.a.iter()
                        .position(|it| {
                            it.e_e_name == ENAME_NAME
                                && it
                                    .z_e_name
                                    .as_deref()
                                    .is_some_and(|z| z.eq_ignore_ascii_case(&z_col))
                        })
                        .map(|j| (el.a[j].p_expr.clone(), el.a[j].z_e_name.clone()))
                })
            } else {
                None
            };
            if let Some((p_orig, z_as)) = found {
                let z_as = z_as.unwrap_or_default();
                if flags & NC_AllowAgg == 0 && p_orig.has(EP_Agg) {
                    let msg = format!("misuse of aliased aggregate {z_as}");
                    set_error(p, msg.clone());
                    return Err(Error::Error(msg));
                }
                if p_orig.has(EP_Win) && (flags & NC_AllowWin == 0 || level != 0) {
                    let msg = format!("misuse of aliased window function {z_as}");
                    set_error(p, msg.clone());
                    return Err(Error::Error(msg));
                }
                if sqlite3_expr_vector_size(&p_orig) != 1 {
                    let msg = String::from("row value misused");
                    set_error(p, msg.clone());
                    return Err(Error::Error(msg));
                }
                // resolveAlias: sqlite3ExprDup makes new (unlinked) windows;
                // incrAggFunctionDepth moves the aggregates `level`
                // subqueries down.
                let mut p_orig = p_orig;
                super::window::window_clear_ids(&mut p_orig);
                incr_agg_function_depth(&mut p_orig, level as u8);
                let b_subt_arg = e.has(EP_SubtArg);
                *e = p_orig;
                if b_subt_arg {
                    // The alias was an argument of a function that may use
                    // subtypes: mark the resolved copy the same way.
                    resolve_set_one_expr_subtype_arg(e, true);
                }
                // lookupname_end: a column copied from the result set is
                // authorized again.
                if e.op == TK_COLUMN {
                    sqlite3_auth_read(p, e)?;
                }
                // lookupname_end: nRef of every context up to the match.
                for k in 1..=level {
                    p.sq.nc_stack[n_outer - k].n_ref += 1;
                }
                return Ok(());
            }
        }
        // Advance to the next name context.
        if cnt > 0 || level == n_outer {
            break;
        }
        level += 1;
        // `pMatch` names an item of the level just searched.
        p_match = None;
    }
    // Triggers area: a new.* / old.* reference (TK_TRIGGER).
    if cnt == 0
        && z_db.is_none()
        && super::trigger::lookup_trigger_name(p, e, z_tab.as_deref(), &z_col)
    {
        e.p_left = None;
        e.flags |= EP_Leaf;
        e.op = super::trigger::TK_TRIGGER;
        return sqlite3_auth_read(p, e);
    }
    if cnt == 0 && z_tab.is_none() {
        if e.has(EP_DblQuoted) && are_double_quoted_strings_enabled(p, nc) {
            e.op = TK_STRING;
            e.y_tab = None;
            e.flags &= !EP_DblQuoted;
            return Ok(());
        }
        // sqlite3ExprIdToTrueFalse
        if z_col.eq_ignore_ascii_case("true") || z_col.eq_ignore_ascii_case("false") {
            e.op = TK_TRUEFALSE;
            e.flags |= if z_col.eq_ignore_ascii_case("true") {
                EP_IsTrue
            } else {
                EP_IsFalse
            };
            return Ok(());
        }
    }
    if cnt != 1
        && let Some(list) = fj_match.take()
        && list.a.len() as i32 == cnt - 1
    {
        let mut list = Some(list);
        // The FULL JOIN … USING column: coalesce() of every match.
        let src = if level == 0 {
            nc.p_src_list.as_deref()
        } else {
            Some(&p.sq.nc_stack[n_outer - level].src)
        };
        if let (Some(m), Some(src)) = (p_match, src) {
            extend_fj_match(&mut list, &src.a[m], e.i_column);
        }
        if e.has(EP_Leaf) {
            e.flags &= !EP_Leaf;
        } else {
            e.p_left = None;
            e.p_right = None;
        }
        e.op = TK_FUNCTION;
        e.u_token = Some(String::from("coalesce"));
        e.x_list = list;
        e.aff_expr = SQLITE_AFF_DEFER;
        if p.auth.x_auth.is_some()
            && let Some(mut list) = e.x_list.take()
        {
            let r = list
                .a
                .iter_mut()
                .try_for_each(|it| sqlite3_auth_read(p, &mut it.p_expr));
            e.x_list = Some(list);
            r?;
        }
        for k in 1..=level {
            p.sq.nc_stack[n_outer - k].n_ref += 1;
        }
        return Ok(());
    }
    if cnt != 1 {
        let z_err = if cnt == 0 {
            "no such column"
        } else {
            "ambiguous column name"
        };
        let msg = match (&z_db, &z_tab) {
            (Some(d), Some(t)) => format!("{z_err}: {d}.{t}.{z_col}"),
            (None, Some(t)) => format!("{z_err}: {t}.{z_col}"),
            (_, None) if cnt == 0 && e.has(EP_DblQuoted) => {
                format!("{z_err}: \"{z_col}\" - should this be a string literal in single-quotes?")
            }
            (_, None) => format!("{z_err}: {z_col}"),
        };
        // sqlite3ErrorMsg + sqlite3RecordErrorOffsetOfExpr +
        // pTopNC->nNcErr++, then WRC_Abort.
        nc_error(p, msg);
        record_error_offset_of_expr(p, e);
        return Err(pending_error(p));
    }
    e.p_left = None;
    e.p_right = None;
    e.flags |= EP_Leaf;
    let src = if level == 0 {
        nc.p_src_list.as_deref_mut()
    } else {
        Some(&mut p.sq.nc_stack[n_outer - level].src)
    };
    if let (Some(idx), Some(src)) = (p_match, src) {
        let item = &mut src.a[idx];
        if e.i_column >= 0 {
            let n = (e.i_column as u32).min(63);
            item.col_used |= 1u64 << n;
        }
    }
    e.op = TK_COLUMN;
    sqlite3_auth_read(p, e)?;
    // Increment the nRef value on all name contexts from the innermost up
    // to the one where the name matched (subqueries area).
    for k in 1..=level {
        p.sq.nc_stack[n_outer - k].n_ref += 1;
    }
    Ok(())
}

/// `sqlite3AuthRead` (auth.c), at `lookupname_end`: authorize the read of
/// the column `e` (`TK_COLUMN` of its table, `TK_TRIGGER` of the trigger's
/// table). Columns of subqueries and other transient tables are not
/// authorized. An `SQLITE_IGNORE` answer makes the column a NULL.
fn sqlite3_auth_read(p: &mut Parse, e: &mut Expr) -> Result<()> {
    use super::auth::{SQLITE_IGNORE, SQLITE_OK};
    if p.auth.x_auth.is_none() {
        return Ok(());
    }
    let tab = if e.op == super::trigger::TK_TRIGGER {
        p.trig.p_trigger_tab.clone()
    } else {
        e.y_tab.clone()
    };
    let Some(tab) = tab else { return Ok(()) };
    if tab.i_db < 0 {
        return Ok(());
    }
    let z_col = if e.i_column >= 0 {
        match tab.a_col.get(e.i_column as usize) {
            Some(c) => c.name.clone(),
            None => return Ok(()),
        }
    } else if tab.i_pkey >= 0 {
        tab.a_col[tab.i_pkey as usize].name.clone()
    } else {
        String::from("ROWID")
    };
    match super::auth::sqlite3_auth_read_col(p, &tab.name, &z_col, tab.i_db) {
        SQLITE_OK => Ok(()),
        SQLITE_IGNORE => {
            e.op = TK_NULL;
            Ok(())
        }
        _ => {
            p.agg.n_nc_err += 1;
            Err(pending_error(p))
        }
    }
}

/// `SQLITE_DqsDDL` (`db->flags`): double-quoted strings allowed in DDL.
pub const SQLITE_DqsDDL: u32 = 0x2000_0000;
/// `SQLITE_DqsDML` (`db->flags`): double-quoted strings allowed in DML.
pub const SQLITE_DqsDML: u32 = 0x4000_0000;

/// `SQLITE_AFF_DEFER`: the affinity of a FULL JOIN … USING coalesce() is
/// that of its first argument.
pub const SQLITE_AFF_DEFER: u8 = 0x58;

/// `isValidSchemaTableName`: whether `z_tab` names the schema table `tab`
/// (`tnum == 1`) by one of its other names.
fn is_valid_schema_table_name(z_tab: &str, tab: &crate::vm::schema::Table, has_db: bool) -> bool {
    if z_tab.len() < 7 || !z_tab.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_") {
        return false;
    }
    let rest = &z_tab[7..];
    if tab.name.get(7..) == Some("temp_master") {
        if rest.eq_ignore_ascii_case("temp_schema") {
            return true;
        }
        if !has_db {
            return false;
        }
        rest.eq_ignore_ascii_case("master") || rest.eq_ignore_ascii_case("schema")
    } else {
        rest.eq_ignore_ascii_case("schema")
    }
}

/// `extendFJMatch`: add a reference to column `i_column` of the FROM term
/// `m` to the matches of a FULL JOIN … USING column.
fn extend_fj_match(list: &mut Option<ExprList>, m: &SrcItem, i_column: i16) {
    let mut e = Expr::leaf(TK_COLUMN);
    e.i_table = m.i_cursor;
    e.i_column = i_column;
    e.y_tab = m.p_tab.clone();
    e.flags |= EP_CanBeNull;
    list.get_or_insert_with(ExprList::default).append(e);
}

/// `incrAggFunctionDepth`: add `n` to the `op2` (nesting depth) of every
/// `TK_AGG_FUNCTION` of `e`, not descending into subqueries.
fn incr_agg_function_depth(e: &mut Expr, n: u8) {
    if n == 0 {
        return;
    }
    if e.op == TK_AGG_FUNCTION {
        e.op2 = e.op2.wrapping_add(n);
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        incr_agg_function_depth(l, n);
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        incr_agg_function_depth(r, n);
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            incr_agg_function_depth(&mut it.p_expr, n);
        }
    }
}

/// `areDoubleQuotedStringsEnabled`. Expressions read from the schema
/// (CHECK, generated columns, index expressions and partial-index WHEREs,
/// all resolved under an `NC_SelfRef` flag here) were accepted when the
/// schema was created or loaded (`db->init.busy`), so they always allow the
/// fallback; everything else is DML (`SQLITE_DqsDML`).
fn are_double_quoted_strings_enabled(p: &Parse, nc: &NameContext) -> bool {
    // A CREATE statement being compiled (not a schema expression read back).
    if nc.nc_flags & NC_IsDDL != 0 {
        return p.trig.db_flags & SQLITE_DqsDDL != 0;
    }
    nc.nc_flags & NC_SelfRef != 0 || p.trig.db_flags & SQLITE_DqsDML != 0
}

/// `NC_IsDDL`: resolving names in a CREATE statement (`sqlite3ResolveSelfReference`
/// while it is compiled).
pub const NC_IsDDL: u32 = 0x010000;
/// `NC_FromDDL`: the expression is of a schema element outside TEMP; each
/// call it resolves reports its errors with no source position.
pub const NC_FromDDL: u32 = 0x040000;

/// `EP_SubtArg`: an argument of a `SQLITE_SUBTYPE` function.
pub const EP_SubtArg: u32 = 0x8000_0000;

/// `resolveSetOneExprSubtypeArg`: set `EP_SubtArg` on `e` (and on the
/// first result column of a subquery, the operands of CASE, and with
/// `b_deep` the arguments of a function `e` computes).
pub fn resolve_set_one_expr_subtype_arg(e: &mut Expr, b_deep: bool) {
    let mut e = e;
    loop {
        e.flags |= EP_SubtArg;
        if e.op == TK_SELECT {
            if let Some(sel) = e.x_select.as_deref_mut() {
                resolve_set_expr_subtype_arg(Some(&mut sel.p_e_list), b_deep);
            }
            break;
        }
        if e.op == TK_UPLUS || e.op == TK_CAST || e.op == TK_COLLATE {
            match e.p_left.as_deref_mut() {
                Some(l) => e = l,
                None => break,
            }
        } else if e.op == TK_CASE {
            resolve_set_expr_subtype_arg(e.x_list.as_mut(), b_deep);
            break;
        } else if b_deep && (e.op == TK_FUNCTION || e.op == TK_AGG_FUNCTION) {
            resolve_set_expr_subtype_arg(e.x_list.as_mut(), true);
            break;
        } else {
            break;
        }
    }
}

/// `resolveSetExprSubtypeArg`.
pub fn resolve_set_expr_subtype_arg(list: Option<&mut ExprList>, b_deep: bool) {
    if let Some(list) = list {
        for it in &mut list.a {
            resolve_set_one_expr_subtype_arg(&mut it.p_expr, b_deep);
        }
    }
}

/// `NC_AllowAgg`: aggregate functions are allowed here.
pub const NC_AllowAgg: u32 = 0x000001;
/// `NC_PartIdx`.
pub const NC_PartIdx: u32 = 0x000002;
/// `NC_IsCheck`.
pub const NC_IsCheck: u32 = 0x000004;
/// `NC_GenCol`.
pub const NC_GenCol: u32 = 0x000008;
/// `NC_HasAgg`: one or more aggregate functions seen.
pub const NC_HasAgg: u32 = 0x000010;
/// `NC_IdxExpr`.
pub const NC_IdxExpr: u32 = 0x000020;
/// `NC_SelfRef`: `NC_PartIdx|NC_IsCheck|NC_GenCol|NC_IdxExpr`.
pub const NC_SelfRef: u32 = 0x00002e;
/// `NC_Subquery`.
pub const NC_Subquery: u32 = 0x000040;
/// `NC_UEList`: `p.agg.p_e_list` holds the result set, whose AS-names
/// may be referenced (`uNC.pEList`).
pub const NC_UEList: u32 = 0x000080;
/// `NC_InAggFunc`: true if analyzing arguments to an agg func.
pub const NC_InAggFunc: u32 = 0x020000;
/// `NC_MinMaxAgg`: min/max aggregates seen.
pub const NC_MinMaxAgg: u32 = 0x001000;
/// `NC_AllowWin`: window functions are allowed here.
pub const NC_AllowWin: u32 = 0x004000;
/// `NC_HasWin`: one or more window functions seen.
pub const NC_HasWin: u32 = 0x008000;
/// `NC_OrderAgg`: has an aggregate other than count/min/max.
pub const NC_OrderAgg: u32 = 0x8000000;

/// `exprProbability`: the probability of a `likelihood()` second argument,
/// scaled to 2^27, or -1 if it is not a constant in 0.0..=1.0.
fn expr_probability(p: &Expr) -> i32 {
    if p.op != TK_FLOAT {
        return -1;
    }
    let r = p.r_value;
    if r > 1.0 {
        return -1;
    }
    (r * 134217728.0) as i32
}

/// The `TK_FUNCTION` case of `resolveExprStep`.
fn resolve_function(p: &mut Parse, nc: &mut NameContext, e: &mut Expr) -> Result<()> {
    // `if( pNC->ncFlags & NC_FromDDL ) ExprSetProperty(pExpr, EP_FromDDL)`:
    // from here on (not for an error at the comparison above it, whose
    // position is this call's) the call has no source position.
    if nc.nc_flags & NC_FromDDL != 0 {
        e.flags |= EP_Reduced;
    }
    let n = e.x_list.as_ref().map_or(0, |l| l.n_expr());
    let z_id = e.u_token.clone().unwrap_or_default();
    let saved_allow_flags = nc.nc_flags & (NC_AllowAgg | NC_AllowWin);
    let mut no_such_func = 0;
    let mut wrong_num_args = false;
    let mut is_agg = false;
    let mut p_def = sqlite3_find_function_db(p, &z_id, n);
    match &p_def {
        None => {
            // pDef = sqlite3FindFunction(.., -2, ..): kept, so a windowed
            // known scalar still reports "may not be used as a window
            // function" before "wrong number of arguments".
            p_def = sqlite3_find_function(&z_id, -2);
            if p_def.is_none() {
                no_such_func = 1;
            } else {
                wrong_num_args = true;
            }
        }
        Some(def) => {
            is_agg = def.x_finalize;
            e.conn_func = def.func_flags & super::func::SQLITE_FUNC_BUILTIN == 0;
            if def.func_flags & SQLITE_FUNC_UNLIKELY != 0 {
                e.flags |= EP_Unlikely;
                if n == 2 {
                    e.i_table = expr_probability(&e.x_list.as_ref().expect("args").a[1].p_expr);
                    if e.i_table < 0 {
                        nc_error(
                            p,
                            format!(
                                "second argument to {z_id}() must be a constant between 0.0 and 1.0"
                            ),
                        );
                        record_error_offset_of_expr(p, e);
                    }
                } else {
                    // unlikely(X) == likelihood(X, 0.0625); likely(X) ==
                    // likelihood(X, 0.9375).
                    e.i_table = if def.name.starts_with('u') {
                        8388608
                    } else {
                        125829120
                    };
                }
            }
            // The authorizer: `SQLITE_IGNORE` makes the call a NULL.
            let auth = super::auth::sqlite3_auth_check(
                p,
                super::auth::action::FUNCTION,
                None,
                Some(&def.name),
                None,
            );
            if auth != super::auth::SQLITE_OK {
                if auth == super::auth::SQLITE_DENY {
                    let msg = format!("not authorized to use function: {z_id}");
                    p.z_err_msg = None;
                    nc_error(p, msg);
                    record_error_offset_of_expr(p, e);
                    return Err(pending_error(p));
                }
                e.op = TK_NULL;
                return Ok(());
            }
            // A function that may call sqlite3_value_subtype() (or one that
            // is itself such an argument) marks its arguments EP_SubtArg, so
            // that where.c does not read them from an expression index.
            if def.func_flags & SQLITE_SUBTYPE != 0 || e.has(EP_SubtArg) {
                resolve_set_expr_subtype_arg(e.x_list.as_mut(), false);
            }
            if def.func_flags & (SQLITE_FUNC_CONSTANT | SQLITE_FUNC_SLOCHNG) != 0 {
                e.flags |= EP_ConstFunc;
            }
            // An application-defined function is registered without
            // SQLITE_DETERMINISTIC (graphitesql's registration API has no
            // such flag): non-deterministic, as in SQLite.
            if def.func_flags & SQLITE_FUNC_CONSTANT == 0 {
                // Curiously, they can be used in a CHECK constraint.
                if nc.nc_flags & (NC_IdxExpr | NC_PartIdx | NC_GenCol) != 0 {
                    not_valid_impl(p, nc, "non-deterministic functions", None, e);
                    // (`pParse->nErr`: the next node the walk visits stops
                    // it, unless it is a name.)
                    p.agg.n_nc_err += 1;
                }
            } else {
                e.op2 = (nc.nc_flags & NC_SelfRef) as u8;
            }
            if def.func_flags & SQLITE_FUNC_INTERNAL != 0 && p.nested == 0 {
                // Internal-use-only functions are invisible to name
                // resolution outside nested parses.
                no_such_func = 2;
                p_def = None;
            }
        }
    }
    let p_win_is = super::window::is_window_func(e);
    let is_win_flag = p_def
        .as_ref()
        .is_some_and(|d| d.func_flags & SQLITE_FUNC_WINDOW != 0);
    if let Some(def) = p_def.as_ref()
        && !def.x_value
        && p_win_is
    {
        nc_error(p, format!("{z_id}() may not be used as a window function"));
        record_error_offset_of_expr(p, e);
    } else if (is_agg && nc.nc_flags & NC_AllowAgg == 0)
        || (is_agg && is_win_flag && !p_win_is)
        || (is_agg && p_win_is && nc.nc_flags & NC_AllowWin == 0)
    {
        let z_type = if is_win_flag || p_win_is {
            "window"
        } else {
            "aggregate"
        };
        nc_error(p, format!("misuse of {z_type} function {z_id}()"));
        record_error_offset_of_expr(p, e);
        is_agg = false;
    } else if no_such_func != 0 && p.explain == 0 {
        // "no such function: %#T" (SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION: not
        // while preparing an EXPLAIN). The connection's application-defined
        // functions are in the catalogue (`VarList::app_funcs`).
        nc_error(p, format!("no such function: {z_id}"));
        record_error_offset_of_expr(p, e);
    } else if wrong_num_args {
        nc_error(p, format!("wrong number of arguments to function {z_id}()"));
        record_error_offset_of_expr(p, e);
    } else if !is_agg && e.has(EP_WinFunc) {
        nc_error(
            p,
            format!("FILTER may not be used with non-aggregate {z_id}()"),
        );
        record_error_offset_of_expr(p, e);
    } else if !is_agg && e.p_left.is_some() {
        // sqlite3ExprOrderByAggregateError
        nc_error(
            p,
            format!("ORDER BY may not be used with non-aggregate {z_id}()"),
        );
        record_error_offset_of_expr(p, e);
    }
    if is_agg {
        // Window functions may not be arguments of aggregate functions, nor
        // of other window functions; aggregates may be arguments of window
        // functions.
        nc.nc_flags &= !(NC_AllowWin | if p_win_is { 0 } else { NC_AllowAgg });
    }
    walk_expr_list(p, nc, e.x_list.as_mut())?;
    if is_agg {
        walk_expr_list(
            p,
            nc,
            e.p_left.as_deref_mut().and_then(|o| o.x_list.as_mut()),
        )?;
        // `if( pWin && pParse->nErr==0 )`: not in the partial resolution
        // that follows a recorded error (`probe_err`) either.
        if p_win_is && p.agg.n_nc_err == 0 && p.sq.probe_err.is_none() {
            // sqlite3WindowUpdate, then the window's own expressions, then
            // sqlite3WindowLink (window.c).
            let def = p_def.clone().expect("window function def");
            let defn = p
                .agg
                .win_sel
                .as_ref()
                .map(|c| c.defn.clone())
                .unwrap_or_default();
            let w = e.y_win.as_deref_mut().expect("window");
            if let Err(msg) = super::window::sqlite3_window_update(&defn, w, &def) {
                set_error(p, msg);
            }
            walk_expr_list(p, nc, w.p_partition.as_mut())?;
            walk_expr_list(p, nc, w.p_order_by.as_mut())?;
            if let Some(f) = w.p_filter.as_deref_mut() {
                ignore_abort(resolve_expr_step(p, nc, f))?;
            }
            w.i_win = match p.agg.win_sel.as_mut() {
                Some(ctx) => super::window::sqlite3_window_link(ctx, &mut p.agg.n_win, w),
                None => 0,
            };
            nc.nc_flags |= NC_HasWin;
            nc.nc_flags |= saved_allow_flags;
            return Ok(());
        }
        if p_win_is {
            nc.nc_flags |= saved_allow_flags;
            return Ok(());
        }
        let def = p_def.as_ref().expect("aggregate def");
        e.op = TK_AGG_FUNCTION;
        e.op2 = 0;
        if let Some(f) = e
            .y_win
            .as_deref_mut()
            .and_then(|w| w.p_filter.as_deref_mut())
        {
            // sqlite3WalkExpr(pWalker, pWin->pFilter): result ignored.
            ignore_abort(resolve_expr_step(p, nc, f))?;
        }
        // Find the name context the aggregate belongs to: the innermost
        // one whose FROM clause its arguments reference (`pNC2`). `op2`
        // counts the SELECTs between (the walker depth at which the outer
        // query's sqlite3ExprAnalyzeAggregates meets it).
        let n_outer = p.sq.nc_stack.len();
        let mut level = 0;
        loop {
            let src = if level == 0 {
                nc.p_src_list.as_deref()
            } else {
                Some(&p.sq.nc_stack[n_outer - level].src)
            };
            if references_src_list_except(e, src, p.ins.base_reg_cursor) != 0 {
                break;
            }
            let nested = if level == 0 {
                0
            } else {
                p.sq.nc_stack[n_outer - level].n_nested_select
            };
            e.op2 = e.op2.wrapping_add(1 + nested as u8);
            if level == n_outer {
                level += 1;
                break;
            }
            level += 1;
        }
        if level <= n_outer {
            let flags = NC_HasAgg
                | ((def.func_flags ^ SQLITE_FUNC_ANYORDER)
                    & (SQLITE_FUNC_MINMAX | SQLITE_FUNC_ANYORDER));
            if level == 0 {
                nc.nc_flags |= flags;
            } else {
                let f = &mut p.sq.nc_stack[n_outer - level];
                e.op2 = e.op2.wrapping_add(f.n_nested_select as u8);
                f.nc_flags |= flags;
            }
        }
        nc.nc_flags |= saved_allow_flags;
    }
    Ok(())
}

/// `sqlite3ReferencesSrcList`: 1 if the arguments (and ORDER BY, FILTER)
/// of the aggregate `e` reference a table of `src`, 0 if they reference a
/// table that is neither in `src` nor defined in a subquery of `e` itself,
/// -1 if they reference no table at all (or only tables of their own
/// subqueries).
pub fn sqlite3_references_src_list(e: &Expr, src: Option<&SrcList>) -> i32 {
    references_src_list_except(e, src, None)
}

/// [`sqlite3_references_src_list`], not counting the columns of cursor
/// `reg` (RETURNING's modified table: `TK_REGISTER` nodes in SQLite).
fn references_src_list_except(e: &Expr, src: Option<&SrcList>, reg: Option<i32>) -> i32 {
    /// `exprRefToSrcList` + `selectRefEnter` / `selectRefLeave`.
    fn walk(
        e: &Expr,
        src: Option<&SrcList>,
        exclude: &mut Vec<i32>,
        code: &mut u8,
        reg: Option<i32>,
    ) {
        if (e.op == TK_COLUMN || e.op == TK_AGG_COLUMN) && Some(e.i_table) != reg {
            if src.is_some_and(|s| s.a.iter().any(|it| it.i_cursor == e.i_table)) {
                *code |= 1;
            } else if !exclude.contains(&e.i_table) {
                *code |= 2;
            }
        }
        if e.has(EP_TokenOnly | EP_Leaf) {
            return;
        }
        for c in [e.p_left.as_deref(), e.p_right.as_deref()]
            .into_iter()
            .flatten()
        {
            walk(c, src, exclude, code, reg);
        }
        if let Some(l) = &e.x_list {
            for it in &l.a {
                walk(&it.p_expr, src, exclude, code, reg);
            }
        }
        if let Some(sel) = e.x_select.as_deref() {
            walk_select(sel, src, exclude, code, reg);
        }
        if let Some(w) = e.y_win.as_deref() {
            for l in [w.p_partition.as_ref(), w.p_order_by.as_ref()]
                .into_iter()
                .flatten()
            {
                for it in &l.a {
                    walk(&it.p_expr, src, exclude, code, reg);
                }
            }
            for x in [
                w.p_filter.as_deref(),
                w.p_start.as_deref(),
                w.p_end.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                walk(x, src, exclude, code, reg);
            }
        }
    }
    /// `sqlite3WalkSelect` with `selectRefEnter` / `selectRefLeave`.
    fn walk_select(
        sel: &Select,
        src: Option<&SrcList>,
        exclude: &mut Vec<i32>,
        code: &mut u8,
        reg: Option<i32>,
    ) {
        let mut cur = Some(sel);
        while let Some(s) = cur {
            let n0 = exclude.len();
            exclude.extend(s.p_src.a.iter().map(|it| it.i_cursor));
            for it in &s.p_e_list.a {
                walk(&it.p_expr, src, exclude, code, reg);
            }
            if let Some(w) = &s.p_where {
                walk(w, src, exclude, code, reg);
            }
            for l in [s.p_group_by.as_ref(), s.p_order_by.as_ref()]
                .into_iter()
                .flatten()
            {
                for it in &l.a {
                    walk(&it.p_expr, src, exclude, code, reg);
                }
            }
            if let Some(h) = &s.p_having {
                walk(h, src, exclude, code, reg);
            }
            if let Some((l, o)) = &s.p_limit {
                walk(l, src, exclude, code, reg);
                if let Some(o) = o {
                    walk(o, src, exclude, code, reg);
                }
            }
            for it in &s.p_src.a {
                if let Some(on) = &it.p_on {
                    walk(on, src, exclude, code, reg);
                }
                if let Some(sub) = it.p_select.as_deref() {
                    walk_select(sub, src, exclude, code, reg);
                }
            }
            exclude.truncate(n0);
            cur = s.p_prior.as_deref();
        }
    }
    let mut code = 0u8;
    let mut exclude = Vec::new();
    if let Some(l) = &e.x_list {
        for it in &l.a {
            walk(&it.p_expr, src, &mut exclude, &mut code, reg);
        }
    }
    if let Some(l) = e.p_left.as_deref().and_then(|o| o.x_list.as_ref()) {
        for it in &l.a {
            walk(&it.p_expr, src, &mut exclude, &mut code, reg);
        }
    }
    if e.has(EP_WinFunc)
        && let Some(f) = e.y_win.as_deref().and_then(|w| w.p_filter.as_deref())
    {
        walk(f, src, &mut exclude, &mut code, reg);
    }
    if code & 1 != 0 {
        1
    } else if code != 0 {
        0
    } else {
        -1
    }
}

/// A walk result whose `WRC_Abort` the caller ignores (the error stays
/// recorded); anything not a resolution error still propagates.
fn ignore_abort(r: Result<()>) -> Result<()> {
    match r {
        Err(Error::Error(_)) => Ok(()),
        r => r,
    }
}

/// `sqlite3WalkExprList` from the `TK_FUNCTION` case, whose result
/// `resolveExprStep` ignores: an abort stops this list only.
fn walk_expr_list(p: &mut Parse, nc: &mut NameContext, list: Option<&mut ExprList>) -> Result<()> {
    if let Some(list) = list {
        for it in &mut list.a {
            match resolve_expr_step(p, nc, &mut it.p_expr) {
                Ok(()) => {}
                Err(Error::Error(m)) => {
                    // The walk stops, but the error stands (`pParse->nErr`):
                    // one raised outside `nc_error` (a subquery's
                    // expansion) is recorded for sqlite3ResolveExprNames.
                    if p.agg.n_nc_err == 0 {
                        p.z_err_msg = Some(m);
                        p.agg.n_nc_err += 1;
                    }
                    break;
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// `resolveExprStep`: resolve `e` and (unless pruned) its children.
fn resolve_expr_step(p: &mut Parse, nc: &mut NameContext, e: &mut Expr) -> Result<()> {
    super::tree::check_stack()?; // native-stack guard (see `check_stack`)
    if !resolve_expr_node(p, nc, e)? {
        return Ok(());
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        resolve_expr_step(p, nc, l)?;
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        resolve_expr_step(p, nc, r)?;
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            resolve_expr_step(p, nc, &mut it.p_expr)?;
        }
    }
    Ok(())
}

/// The work of [`resolve_expr_step`] on the node `e` itself, in a frame
/// of its own (the walk into the children does not hold its locals):
/// whether the walk continues into the children (`WRC_Continue`).
#[inline(never)]
fn resolve_expr_node(p: &mut Parse, nc: &mut NameContext, e: &mut Expr) -> Result<bool> {
    match e.op {
        TK_ID => {
            // TK_DOT: `tbl.col` (the qualifier hangs off `p_left`): the
            // error stands even when the name resolves.
            if e.p_left.is_some() && nc.nc_flags & (NC_IdxExpr | NC_GenCol) != 0 {
                let at = e.clone();
                not_valid_impl(p, nc, "the \".\" operator", None, &at);
                p.agg.n_nc_err += 1;
            }
            return lookup_name(p, nc, e).map(|()| false);
        }
        super::update::TK_ROW => {
            // The rowid (or a column) of the first FROM term: UPDATE … FROM.
            let Some(item) = nc.p_src_list.as_deref().and_then(|s| s.a.first()) else {
                // TK_ROW is made by UPDATE … FROM, whose FROM list holds
                // the target first.
                return Err(super::internal_error("TK_ROW without a FROM clause"));
            };
            e.op = TK_COLUMN;
            e.y_tab = item.p_tab.clone();
            e.i_table = item.i_cursor;
            e.i_column -= 1;
            e.aff_expr = SQLITE_AFF_INTEGER;
        }
        TK_FUNCTION => return resolve_function(p, nc, e).map(|()| false),
        TK_VARIABLE if nc.nc_flags & NC_SelfRef != 0 => {
            let at = e.clone();
            not_valid_impl(p, nc, "parameters", Some(e), &at);
            return Err(pending_error(p));
        }
        TK_SELECT | TK_EXISTS => {
            // Subqueries area.
            return super::subquery::resolve_expr_subselect(p, nc, e).map(|()| false);
        }
        TK_IN if e.x_select.is_some() => {
            // The subquery first, then (the walker's children) the LHS.
            super::subquery::resolve_expr_subselect(p, nc, e)?;
            if let Some(l) = e.p_left.as_deref_mut() {
                resolve_expr_step(p, nc, l)?;
            }
            return Ok(false);
        }
        TK_NOTNULL | TK_ISNULL => {
            // NOT NULL strength reduction (WHERE clause of a SELECT). The
            // result of the walk of the operand is ignored: an error in it
            // stands, but the walk goes on (a later one replaces it).
            // `anRef[]`: the nRef of the first 8 contexts (this one, whose
            // count is not kept, and 7 enclosing ones), restored when the
            // operand is folded away.
            let n_outer = p.sq.nc_stack.len();
            let an_ref: Vec<i32> = (1..8usize.min(n_outer + 1))
                .map(|k| p.sq.nc_stack[n_outer - k].n_ref)
                .collect();
            if let Some(l) = e.p_left.as_deref_mut() {
                match resolve_expr_step(p, nc, l) {
                    Ok(()) => {}
                    Err(Error::Error(m)) => {
                        if p.agg.n_nc_err == 0 {
                            p.z_err_msg = Some(m);
                            p.agg.n_nc_err += 1;
                        }
                        return Ok(false);
                    }
                    Err(e) => return Err(e),
                }
            }
            if e.p_left
                .as_deref()
                .is_some_and(super::expr::sqlite3_expr_can_be_null)
                || nc.nc_flags & NC_Where == 0
                || p.sq.nc_stack.iter().any(|f| f.nc_flags & NC_Where == 0)
            {
                // Not in a WHERE clause (of this or any enclosing
                // context): unsafe to optimize.
                return Ok(false);
            }
            for (k, &r) in an_ref.iter().enumerate() {
                p.sq.nc_stack[n_outer - 1 - k].n_ref = r;
            }
            e.i_value = i64::from(e.op == TK_NOTNULL);
            e.flags |= EP_IntValue;
            e.op = TK_INTEGER;
            e.p_left = None;
            return Ok(false);
        }
        TK_IS | TK_ISNOT | TK_BETWEEN | TK_EQ | TK_NE | TK_LT | TK_LE | TK_GT | TK_GE => {
            if e.op == TK_IS || e.op == TK_ISNOT {
                // A bare name on the right is resolved first (to tell `x
                // IS TRUE` from a column), ahead of the left operand.
                if let Some(r) = e.p_right.as_deref_mut() {
                    let r = super::window::skip_collate_and_likely_mut(r);
                    if r.op == TK_ID
                        && r.p_left.is_none()
                        && !r.u_token.as_deref().is_some_and(|z| {
                            z.eq_ignore_ascii_case("true") || z.eq_ignore_ascii_case("false")
                        })
                    {
                        resolve_expr_step(p, nc, r)?;
                    }
                }
                // `x IS TRUE` → TK_TRUTH
                if let Some(r) = e.p_right.as_deref_mut()
                    && r.op == TK_ID
                    && r.p_left.is_none()
                {
                    let z = r.u_token.clone().unwrap_or_default();
                    if z.eq_ignore_ascii_case("true") || z.eq_ignore_ascii_case("false") {
                        r.op = TK_TRUEFALSE;
                        r.flags |= if z.eq_ignore_ascii_case("true") {
                            EP_IsTrue
                        } else {
                            EP_IsFalse
                        };
                    }
                }
                if e.p_right.as_ref().is_some_and(|r| r.op == TK_TRUEFALSE) {
                    e.op2 = e.op;
                    e.op = TK_TRUTH;
                }
            }
            if e.op != TK_TRUTH {
                let n_left = sqlite3_expr_vector_size(e.left());
                let n_right = if e.op == TK_BETWEEN {
                    let list = e.x_list.as_ref().expect("BETWEEN list");
                    let nr = sqlite3_expr_vector_size(&list.a[0].p_expr);
                    if nr == n_left {
                        sqlite3_expr_vector_size(&list.a[1].p_expr)
                    } else {
                        nr
                    }
                } else {
                    sqlite3_expr_vector_size(e.right())
                };
                if n_left != n_right {
                    let msg = String::from("row value misused");
                    set_error(p, msg.clone());
                    record_error_offset_of_expr(p, e);
                    return Err(Error::Error(msg));
                }
            }
        }
        _ => {}
    }
    // `return pParse->nErr ? WRC_Abort : WRC_Continue;`
    if p.agg.n_nc_err > 0 {
        return Err(pending_error(p));
    }
    Ok(true)
}

/// `sqlite3ResolveExprNames`: resolve every name in `e`; sets `EP_Agg` on
/// `e` when it contains an aggregate function.
pub fn sqlite3_resolve_expr_names(p: &mut Parse, nc: &mut NameContext, e: &mut Expr) -> Result<()> {
    let saved_has_agg = nc.nc_flags & (NC_HasAgg | NC_MinMaxAgg | NC_HasWin | NC_OrderAgg);
    nc.nc_flags &= !(NC_HasAgg | NC_MinMaxAgg | NC_HasWin | NC_OrderAgg);
    let saved_err = core::mem::take(&mut p.agg.n_nc_err);
    let r = resolve_expr_step(p, nc, e);
    let n_err = core::mem::replace(&mut p.agg.n_nc_err, saved_err);
    r?;
    if n_err > 0 {
        return Err(pending_error(p));
    }
    if nc.nc_flags & NC_HasAgg != 0 {
        e.flags |= EP_Agg;
    }
    if nc.nc_flags & NC_HasWin != 0 {
        e.flags |= EP_Win;
    }
    nc.nc_flags |= saved_has_agg;
    Ok(())
}

/// `sqlite3ResolveExprNames(&sNC, p->pLimit)`: the LIMIT and the OFFSET
/// are the operands of one `TK_LIMIT` node, walked in one go — an error
/// the walk of the LIMIT went on after (a call's) leaves the OFFSET to be
/// walked with it recorded.
pub fn sqlite3_resolve_limit(
    p: &mut Parse,
    nc: &mut NameContext,
    limit: &mut Expr,
    offset: Option<&mut Expr>,
) -> Result<()> {
    let saved_err = core::mem::take(&mut p.agg.n_nc_err);
    let mut r = resolve_expr_step(p, nc, limit);
    if r.is_ok()
        && let Some(o) = offset
    {
        r = resolve_expr_step(p, nc, o);
    }
    let n_err = core::mem::replace(&mut p.agg.n_nc_err, saved_err);
    r?;
    if n_err > 0 {
        return Err(pending_error(p));
    }
    Ok(())
}

/// `sqlite3ResolveSelfReference` of a `CREATE INDEX` term (`NC_IdxExpr`) or
/// partial-index WHERE clause (`NC_PartIdx`) for the errors only that
/// resolution raises — unknown columns, the `.` operator, "parameters /
/// subqueries / non-deterministic
/// functions prohibited in …" — at the statement's source offsets.
pub fn check_index_self_ref(
    p: &mut Parse,
    tab: &crate::vm::schema::Table,
    e: &crate::sql::ast::Expr,
    nc_flags: u32,
) -> Result<()> {
    use crate::sql::ast::Expr as A;
    let mut risky = false;
    crate::sql::ast::walk_shallow(e, &mut |x| {
        risky |= matches!(
            x,
            A::Parameter(_, _)
                | A::Subquery(_)
                | A::Exists { .. }
                | A::InSelect { .. }
                | A::Function { .. }
                | A::Column { .. }
                // A row value: "row value misused" has the position of its
                // comparison's left operand.
                | A::RowValue(_)
        );
    });
    if !risky {
        return Ok(());
    }
    // A parse action of the statement (a multi-row VALUES co-routine would
    // land in its program; the subquery is an error anyway).
    let mut x = super::select::sqlite3_run_parser(p, |p| expr_from_ast(e, &mut p.vars))?;
    // sqlite3 reports the errors of a function call of an index (misuse,
    // non-deterministic) with no source position (NC_FromDDL).
    let nc_flags = if tab.i_db != 1 {
        nc_flags | NC_FromDDL
    } else {
        nc_flags
    };
    let mut src = SrcList {
        a: alloc::vec![SrcItem {
            z_name: tab.name.clone(),
            p_tab: Some(alloc::rc::Rc::new(tab.clone())),
            i_cursor: -1,
            ..SrcItem::default()
        }],
    };
    let mut nc = NameContext {
        p_src_list: Some(&mut src),
        nc_flags,
    };
    super::auth::without_auth(p, |p| sqlite3_resolve_expr_names(p, &mut nc, &mut x))?;
    // A non-deterministic function is reported without stopping the walk.
    match &p.z_err_msg {
        Some(m) => Err(Error::Error(m.clone())),
        None => Ok(()),
    }
}
