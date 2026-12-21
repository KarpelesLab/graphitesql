//! The FROM clause of a SELECT (select.c / build.c): building the
//! multi-table `SrcList` (`sqlite3SrcListAppendFromTerm`,
//! `sqlite3SrcListShiftJoinType`), `sqlite3ProcessJoin` (NATURAL, USING and
//! ON moved into the WHERE clause), the join part of `selectExpander`
//! (`*` over several tables), `sqlite3SelectCheckOnClauses`, and the
//! outer-join strength reduction of `sqlite3Select`.

use super::Parse;
use super::build::sqlite3_src_list_single;
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// The `JT_*` flags of one join operator (`sqlite3JoinType`).
fn join_type(j: &ast::Join) -> u8 {
    let mut jt = match j.kind {
        ast::JoinKind::Inner => {
            if j.cross {
                JT_INNER | JT_CROSS
            } else if j.natural {
                0
            } else {
                JT_INNER
            }
        }
        ast::JoinKind::Left => JT_LEFT | JT_OUTER,
        ast::JoinKind::Right => JT_RIGHT | JT_OUTER,
        ast::JoinKind::Full => JT_LEFT | JT_RIGHT | JT_OUTER,
    };
    if j.natural {
        jt |= JT_NATURAL;
    }
    jt
}

/// One table term of the FROM clause (`sqlite3SrcListAppendFromTerm`).
/// A subquery is parsed into its `Select` tree; a name that may be a CTE
/// or a view is left unresolved (`p_tab == None`) for `selectExpander`
/// (subqueries area).
fn from_term(p: &mut Parse, t: &ast::TableRef) -> Result<SrcItem> {
    if t.tvf_args.is_some() {
        // Virtual-table area: a table-valued function (an eponymous
        // virtual table with arguments).
        let maybe_cte = p
            .vars
            .cte_names
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&t.name));
        if !maybe_cte && let Some(item) = super::vtab::src_item_vtab(p, t)? {
            return Ok(item);
        }
        // selectExpander: sqlite3LocateTableItem, then cannotBeFunction for
        // anything but a virtual table.
        let not_fn = || Error::Error(format!("'{}' is not a function", t.name));
        if maybe_cte {
            return Err(not_fn());
        }
        return Err(
            match super::build::sqlite3_locate_db(p, t.schema.as_deref(), &t.name)? {
                // "no such table" once selectExpander looks it up (never,
                // in a CTE nothing reads).
                super::build::Located::Missing(_) => {
                    return Ok(SrcItem {
                        z_name: t.name.clone(),
                        z_alias: t.alias.clone(),
                        z_database: t.schema.clone(),
                        i_cursor: -1,
                        // The arguments are converted by src_item_func_args.
                        func_args: Some(ExprList::default()),
                        ..SrcItem::default()
                    });
                }
                // A virtual table is never located as a table (its FROM term
                // is built by `vtab::src_item_vtab`).
                super::build::Located::Table(tab) if tab.is_virtual() => {
                    super::internal_error("table function on a virtual table")
                }
                _ => not_fn(),
            },
        );
    }
    if let Some(sub) = &t.subquery {
        return super::subquery::src_item_subquery(p, sub, t);
    }
    if let Some(item) = super::subquery::src_item_deferred(p, t)? {
        return Ok(item);
    }
    if let Some(item) = super::vtab::src_item_vtab(p, t)? {
        return Ok(item);
    }
    // A missing table is only an error once selectExpander looks it up
    // (sqlite3LocateTableItem): the FROM clause of a CTE nothing reads is
    // never expanded.
    if matches!(
        super::build::sqlite3_locate_db(p, t.schema.as_deref(), &t.name),
        Ok(super::build::Located::Missing(_))
    ) {
        return Ok(SrcItem {
            z_name: t.name.clone(),
            z_alias: t.alias.clone(),
            z_database: t.schema.clone(),
            not_indexed: matches!(t.index_hint, Some(ast::IndexHint::NotIndexed)),
            z_indexed_by: match &t.index_hint {
                Some(ast::IndexHint::IndexedBy(z)) => Some(z.clone()),
                _ => None,
            },
            i_cursor: -1,
            ..SrcItem::default()
        });
    }
    let mut l = sqlite3_src_list_single(
        p,
        &t.name,
        t.schema.as_deref(),
        t.alias.as_deref(),
        t.index_hint.as_ref(),
    )?;
    let mut item = l.a.remove(0);
    item.z_database = t.schema.clone();
    item.fixed_schema = p.fixed_db();
    // Cursors are assigned by selectExpander (sqlite3SrcListAssignCursors).
    item.i_cursor = -1;
    Ok(item)
}

/// Build the `SrcList` of a FROM clause: one item per table (cursors are
/// assigned by `selectExpander`), and the join types shifted onto the right-hand
/// operand (`sqlite3SrcListShiftJoinType`). ON clauses are converted later
/// by [`sqlite3_from_on_clauses`], so that `?` parameters are numbered in
/// source order.
pub fn sqlite3_src_list_from_ast(p: &mut Parse, f: &ast::FromClause) -> Result<SrcList> {
    let mut src = SrcList::default();
    src.a.push(from_term(p, &f.first)?);
    for j in &f.joins {
        let mut item = from_term(p, &j.table)?;
        item.jointype = join_type(j);
        if !j.using.is_empty() {
            if j.on.is_some() {
                let msg = "cannot have both ON and USING clauses in the same join".to_string();
                p.error_msg(msg.clone());
                return Err(Error::Error(msg));
            }
            item.using = Some(j.using.clone());
        }
        src.a.push(item);
    }
    src.a[0].jointype = 0;
    // The NATURAL part of sqlite3ProcessJoin (and its ON / USING check)
    // needs the tables: it runs in selectExpander
    // ([`sqlite3_natural_using`]).
    let all = src.a.iter().fold(0u8, |a, it| a | it.jointype);
    if all & JT_RIGHT != 0 {
        let mut i = src.a.len() - 1;
        while i > 0 && src.a[i].jointype & JT_RIGHT == 0 {
            i -= 1;
        }
        for it in &mut src.a[..i] {
            it.jointype |= JT_LTORJ;
        }
    }
    Ok(src)
}

/// The NATURAL part of `sqlite3ProcessJoin`: synthesize the USING clause
/// of every NATURAL join (run by `selectExpander`, once the FROM terms are
/// resolved, so that `*` expansion sees it).
pub fn sqlite3_natural_using(p: &mut Parse, src: &mut SrcList) -> Result<()> {
    for i in 0..src.a.len().saturating_sub(1) {
        let r = &src.a[i + 1];
        if r.jointype & JT_NATURAL != 0
            && ((r.using.is_some() && !r.is_synth_using) || r.p_on.is_some())
        {
            let msg = "a NATURAL join may not have an ON or USING clause".to_string();
            p.error_msg(msg.clone());
            return Err(Error::Error(msg));
        }
        if src.a[i + 1].jointype & JT_NATURAL == 0 || src.a[i + 1].using.is_some() {
            continue;
        }
        let right_tab = src.a[i + 1].p_tab.clone().expect("table");
        let mut using: Vec<String> = Vec::new();
        for c in &right_tab.a_col {
            // IsHiddenColumn: hidden (virtual-table) columns never join.
            if c.col_flags & crate::vm::schema::COLFLAG_HIDDEN != 0 {
                continue;
            }
            let hit = table_and_column_index(src, 0, i, &c.name).is_some_and(|(t, k)| {
                src.a[t].p_tab.as_ref().expect("table").a_col[k].col_flags
                    & crate::vm::schema::COLFLAG_HIDDEN
                    == 0
            });
            if hit {
                using.push(c.name.clone());
            }
        }
        if !using.is_empty() {
            let r = &mut src.a[i + 1];
            r.using = Some(using);
            r.is_synth_using = true;
        }
    }
    Ok(())
}

/// Convert the ON clauses of `f` into the `pOn` of each right-hand item.
pub fn sqlite3_from_on_clauses(
    p: &mut Parse,
    f: &ast::FromClause,
    src: &mut SrcList,
) -> Result<()> {
    // Virtual-table area: table-valued-function arguments, each before
    // the ON clause that follows it in the source text.
    super::vtab::src_item_func_args(p, &f.first, &mut src.a[0])?;
    for (i, j) in f.joins.iter().enumerate() {
        super::vtab::src_item_func_args(p, &j.table, &mut src.a[i + 1])?;
        if let Some(on) = &j.on {
            src.a[i + 1].p_on = Some(expr_from_ast(on, &mut p.vars)?);
        }
    }
    Ok(())
}

/// `sqlite3ExprAnd`.
pub fn sqlite3_expr_and(l: Option<Expr>, r: Option<Expr>) -> Option<Expr> {
    match (l, r) {
        (None, r) => r,
        (l, None) => l,
        (Some(l), Some(r)) => {
            let f = l.flags | r.flags;
            if f & (EP_OuterON | EP_InnerON | EP_IsFalse | EP_HasFunc) == EP_IsFalse {
                Some(Expr::int(0))
            } else {
                Some(Expr::pexpr(TK_AND, Some(l), Some(r)))
            }
        }
    }
}

/// `sqlite3SetJoinExpr`.
pub fn sqlite3_set_join_expr(e: &mut Expr, i_table: i32, join_flag: u32) {
    e.flags |= join_flag;
    e.w_i_join = i_table;
    if let Some(l) = &mut e.x_list {
        for it in &mut l.a {
            sqlite3_set_join_expr(&mut it.p_expr, i_table, join_flag);
        }
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        sqlite3_set_join_expr(l, i_table, join_flag);
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        sqlite3_set_join_expr(r, i_table, join_flag);
    }
}

/// `unsetJoinExpr` (for the subqueries area's push-down).
pub fn sqlite3_unset_join_expr(e: &mut Expr, i_table: i32, nullable: bool) {
    unset_join_expr(e, i_table, nullable);
}

/// `unsetJoinExpr`.
fn unset_join_expr(e: &mut Expr, i_table: i32, nullable: bool) {
    if i_table < 0 || (e.has(EP_OuterON) && e.w_i_join == i_table) {
        e.flags &= !(EP_OuterON | EP_InnerON);
        if i_table >= 0 {
            e.flags |= EP_InnerON;
        }
    }
    if e.op == TK_COLUMN && e.i_table == i_table && !nullable {
        e.flags &= !EP_CanBeNull;
    }
    if e.op == TK_FUNCTION
        && let Some(l) = &mut e.x_list
    {
        for it in &mut l.a {
            unset_join_expr(&mut it.p_expr, i_table, nullable);
        }
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        unset_join_expr(l, i_table, nullable);
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        unset_join_expr(r, i_table, nullable);
    }
}

/// `clearOuterOnExpr`: drop the outer-join marks of the terms of `iTable`.
fn clear_outer_on_expr(e: &mut Expr, i_table: i32) {
    if e.has(EP_OuterON) && e.w_i_join == i_table {
        e.flags &= !(EP_OuterON | EP_InnerON);
    }
    if let Some(l) = &mut e.x_list {
        for it in &mut l.a {
            clear_outer_on_expr(&mut it.p_expr, i_table);
        }
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        clear_outer_on_expr(l, i_table);
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        clear_outer_on_expr(r, i_table);
    }
}

/// `sqlite3ColumnIndex`.
fn column_index(item: &SrcItem, z: &str) -> Option<usize> {
    item.p_tab.as_ref().and_then(|t| t.column_index(z))
}

/// `tableAndColumnIndex`.
fn table_and_column_index(
    src: &SrcList,
    i_start: usize,
    i_end: usize,
    z_col: &str,
) -> Option<(usize, usize)> {
    (i_start..=i_end).find_map(|i| column_index(&src.a[i], z_col).map(|c| (i, c)))
}

/// `sqlite3CreateColumnExpr`, then `sqlite3SrcItemColumnUsed` (every
/// caller marks the column used).
fn create_column_expr(src: &mut SrcList, i_src: usize, i_col: usize) -> Expr {
    let item = &mut src.a[i_src];
    if is_nested_from(item)
        && let Some(x) = item
            .p_select
            .as_mut()
            .and_then(|s| s.p_e_list.a.get_mut(i_col))
    {
        x.b_used = true;
    }
    let tab = item.p_tab.clone().expect("table");
    let mut e = Expr::leaf(TK_COLUMN);
    e.i_table = item.i_cursor;
    if tab.i_pkey as i32 == i_col as i32 {
        e.i_column = -1;
    } else {
        e.i_column = i_col as i16;
        item.col_used |= 1u64 << i_col.min(63);
    }
    e.y_tab = Some(tab);
    e
}

/// `sqlite3ProcessJoin`.
pub fn sqlite3_process_join(p: &mut Parse, sel: &mut Select) -> Result<()> {
    let n = sel.p_src.a.len();
    if n <= 1 {
        return Ok(());
    }
    for i in 0..n - 1 {
        let right = &sel.p_src.a[i + 1];
        let right_tab = right.p_tab.clone().expect("table");
        let join_flag = if right.jointype & JT_OUTER != 0 {
            EP_OuterON
        } else {
            EP_InnerON
        };
        if let Some(using) = sel.p_src.a[i + 1].using.clone() {
            for z_name in &using {
                let i_right_col = right_tab.column_index(z_name);
                let left = table_and_column_index(&sel.p_src, 0, i, z_name);
                let (Some(i_right_col), Some((i_left, i_left_col))) = (i_right_col, left) else {
                    let msg = format!(
                        "cannot join using column {z_name} - column not present in both tables"
                    );
                    p.error_msg(msg.clone());
                    return Err(Error::Error(msg));
                };
                let mut e1 = create_column_expr(&mut sel.p_src, i_left, i_left_col);
                if sel.p_src.a[0].jointype & JT_LTORJ != 0 {
                    e1.flags |= EP_CanBeNull;
                    // Several left tables with the column: a coalesce() of
                    // them, each of which must be in a prior USING clause.
                    let mut func_args: Option<ExprList> = None;
                    let mut i_left = i_left;
                    while i_left < i
                        && let Some((l, c)) =
                            table_and_column_index(&sel.p_src, i_left + 1, i, z_name)
                    {
                        let in_using = sel.p_src.a[l]
                            .using
                            .as_ref()
                            .is_some_and(|u| u.iter().any(|n| n.eq_ignore_ascii_case(z_name)));
                        if !in_using {
                            // sqlite3ErrorMsg with no offset: no caret.
                            let msg = format!("ambiguous reference to {z_name} in USING()");
                            p.z_err_msg = Some(msg.clone());
                            p.err_offset = super::resolve::ErrOffset::None;
                            return Err(Error::Error(msg));
                        }
                        func_args
                            .get_or_insert_with(ExprList::default)
                            .append(core::mem::take(&mut e1));
                        e1 = create_column_expr(&mut sel.p_src, l, c);
                        i_left = l;
                    }
                    if let Some(mut args) = func_args {
                        args.append(e1);
                        e1 = expr_function(Some(args), "coalesce", false)?;
                        e1.aff_expr = super::resolve::SQLITE_AFF_DEFER;
                    }
                } else if sel.p_src.a[i + 1].jointype & JT_LEFT != 0 {
                    e1.flags |= EP_CanBeNull;
                }
                let e2 = create_column_expr(&mut sel.p_src, i + 1, i_right_col);
                let i_join = e2.i_table;
                let mut eq = Expr::pexpr(TK_EQ, Some(e1), Some(e2));
                eq.flags |= join_flag;
                eq.w_i_join = i_join;
                sel.p_where = sqlite3_expr_and(sel.p_where.take(), Some(eq));
            }
        } else if let Some(mut on) = sel.p_src.a[i + 1].p_on.take() {
            let cur = sel.p_src.a[i + 1].i_cursor;
            sqlite3_set_join_expr(&mut on, cur, join_flag);
            sel.p_where = sqlite3_expr_and(sel.p_where.take(), Some(on));
            sel.p_src.a[i + 1].is_on = true;
        }
    }
    Ok(())
}

/// The `*` / `TABLE.*` expansion of `selectExpander` (`z_t_name` is the
/// `TABLE` of `TABLE.*`). Over several FROM terms the columns are
/// qualified; an unqualified `*` omits the right-hand USING columns. In an
/// SF_NestedFrom subquery (`sel_flags`) every column is kept under its
/// `DB.TABLE.NAME` (`ENAME_TAB`), plus the rowid of each table that has one
/// (`ENAME_ROWID`) and a `..NAME` entry for each USING column of the next
/// term; a FROM term that is itself a nested FROM expands to its own
/// result columns.
pub fn select_expand_star(
    p: &Parse,
    sel_flags: u32,
    src: &SrcList,
    z_t_name: Option<&str>,
    i_err_ofst: i32,
    out: &mut ExprList,
) -> Result<()> {
    let nested_sel = sel_flags & SF_NestedFrom != 0;
    let in_list = |l: Option<&Vec<String>>, z: &str| {
        l.is_some_and(|u| u.iter().any(|n| n.eq_ignore_ascii_case(z)))
    };
    let leaf = |z: &str| {
        let mut e = Expr::leaf(TK_ID);
        e.u_token = Some(String::from(z));
        e
    };
    let n_src = src.a.len();
    let mut table_seen = false;
    for (i, item) in src.a.iter().enumerate() {
        let tab = item.p_tab.as_ref().expect("table");
        let z_tab_name = item.z_alias.clone().unwrap_or_else(|| tab.name.clone());
        // `pNestedFrom`: the result set of a parenthesized join.
        let nested = if is_nested_from(item) {
            item.p_select.as_ref().map(|s| &s.p_e_list)
        } else {
            None
        };
        let mut z_schema_name: Option<String> = None;
        if nested.is_none() {
            if let Some(t) = z_t_name
                && !t.eq_ignore_ascii_case(&z_tab_name)
            {
                continue;
            }
            // "*" for a table of no schema (a subquery).
            z_schema_name = Some(if tab.i_db >= 0 {
                String::from(p.db_name(tab.i_db))
            } else {
                String::from("*")
            });
        }
        // The USING columns of the next term, once, as `..NAME`.
        let p_using = match src.a.get(i + 1).and_then(|n| n.using.as_ref()) {
            Some(u) if nested_sel => {
                for z_u in u {
                    let mut r = leaf(z_u);
                    r.w_i_ofst = i_err_ofst;
                    out.a.push(ExprListItem {
                        p_expr: r,
                        z_e_name: Some(format!("..{z_u}")),
                        e_e_name: ENAME_TAB,
                        b_using_term: true,
                        ..ExprListItem::default()
                    });
                }
                Some(u)
            }
            _ => None,
        };
        let n_col = tab.a_col.len();
        let visible_rowid = tab.tab_flags & super::subquery::TF_NoVisibleRowid == 0;
        let n_add = n_col + usize::from(visible_rowid && nested_sel);
        for j in 0..n_add {
            let z_name = if j == n_col {
                match rowid_alias(tab) {
                    Some(z) => String::from(z),
                    None => continue,
                }
            } else {
                let col = &tab.a_col[j];
                if let Some(ne) = nested {
                    // A nested FROM's own rowid entries are not expanded.
                    if ne.a.get(j).is_some_and(|x| x.e_e_name == ENAME_ROWID) {
                        continue;
                    }
                    if let Some(t) = z_t_name
                        && ne
                            .a
                            .get(j)
                            .is_none_or(|x| sqlite3_match_e_name(x, None, Some(t), None).is_none())
                    {
                        continue;
                    }
                }
                // IsHiddenColumn (virtual-table area).
                if col.col_flags & crate::vm::schema::COLFLAG_HIDDEN != 0 {
                    continue;
                }
                if col.col_flags & crate::vm::schema::COLFLAG_NOEXPAND != 0
                    && z_t_name.is_none()
                    && !nested_sel
                {
                    continue;
                }
                col.name.clone()
            };
            table_seen = true;
            if i > 0 && z_t_name.is_none() && !nested_sel && in_list(item.using.as_ref(), &z_name) {
                // In a join with a USING clause, omit the right table's
                // USING columns.
                continue;
            }
            let mut r = leaf(&z_name);
            // A USING column of a RIGHT JOIN stays unqualified, so that it
            // resolves to the table that has a value (inAnyUsingClause).
            let qualify = n_src > 1
                && (item.jointype & JT_LTORJ == 0
                    || z_t_name.is_some()
                    || nested_sel
                    || !src.a[i + 1..]
                        .iter()
                        .any(|it| in_list(it.using.as_ref(), &z_name)));
            if qualify {
                let mut q = leaf(&z_tab_name);
                if let Some(zs) = &z_schema_name {
                    q.p_left = Some(alloc::boxed::Box::new(leaf(zs)));
                    q.flags &= !EP_Leaf;
                }
                r.p_left = Some(alloc::boxed::Box::new(q));
                r.flags &= !EP_Leaf;
            }
            r.w_i_ofst = i_err_ofst;
            let mut x = ExprListItem {
                p_expr: r,
                ..ExprListItem::default()
            };
            if nested_sel {
                x.z_e_name = match nested.and_then(|ne| ne.a.get(j)) {
                    Some(n) => n.z_e_name.clone(),
                    None => Some(format!(
                        "{}.{z_tab_name}.{z_name}",
                        z_schema_name.as_deref().unwrap_or("")
                    )),
                };
                x.e_e_name = if j == n_col { ENAME_ROWID } else { ENAME_TAB };
                if in_list(item.using.as_ref(), &z_name)
                    || in_list(p_using, &z_name)
                    || (j < n_col
                        && tab.a_col[j].col_flags & crate::vm::schema::COLFLAG_NOEXPAND != 0)
                {
                    x.b_no_expand = true;
                }
            } else {
                // longNames: `PRAGMA full_column_names=ON` +
                // `short_column_names=OFF` names the column TABLE.COLUMN.
                x.z_e_name = Some(if super::select::long_names(p) {
                    format!("{z_tab_name}.{z_name}")
                } else {
                    z_name
                });
                x.e_e_name = ENAME_NAME;
            }
            out.a.push(x);
        }
    }
    if !table_seen {
        let msg = match z_t_name {
            Some(t) => format!("no such table: {t}"),
            None => "no tables specified".to_string(),
        };
        return Err(Error::Error(msg));
    }
    Ok(())
}

/// `ENAME_ROWID`: `zEName` is `DB.TABLE._ROWID_` (the rowid of a table of
/// an SF_NestedFrom subquery).
pub const ENAME_ROWID: u8 = 3;

/// `IsNestedFrom`: a FROM term that is a parenthesized join (an
/// SF_NestedFrom subquery).
pub fn is_nested_from(item: &SrcItem) -> bool {
    item.p_select
        .as_ref()
        .is_some_and(|s| s.sel_flags & SF_NestedFrom != 0)
}

/// `sqlite3RowidAlias`: the first of `_ROWID_`, `ROWID`, `OID` that is not
/// a column name of `tab`.
fn rowid_alias(tab: &crate::vm::schema::Table) -> Option<&'static str> {
    ["_ROWID_", "ROWID", "OID"]
        .into_iter()
        .find(|z| tab.column_index(z).is_none())
}

/// `sqlite3MatchEName`: whether the result column `item` (an expanded
/// `DB.TABLE.NAME`) matches `z_col` / `z_tab`. `Some(true)` for a match on
/// the rowid (`ENAME_ROWID`).
pub fn sqlite3_match_e_name(
    item: &ExprListItem,
    z_col: Option<&str>,
    z_tab: Option<&str>,
    z_db: Option<&str>,
) -> Option<bool> {
    if item.e_e_name != ENAME_TAB && item.e_e_name != ENAME_ROWID {
        return None;
    }
    let span = item.z_e_name.as_deref()?;
    let mut parts = span.splitn(3, '.');
    let schema = parts.next()?;
    if let Some(zd) = z_db
        && !zd.eq_ignore_ascii_case(schema)
    {
        return None;
    }
    let tab = parts.next().unwrap_or("");
    let col = parts.next().unwrap_or("");
    if let Some(zt) = z_tab
        && !zt.eq_ignore_ascii_case(tab)
    {
        return None;
    }
    if let Some(zc) = z_col {
        if item.e_e_name == ENAME_TAB && !zc.eq_ignore_ascii_case(col) {
            return None;
        }
        if item.e_e_name == ENAME_ROWID && !super::is_rowid_name(zc) {
            return None;
        }
    }
    Some(item.e_e_name == ENAME_ROWID)
}

/// `CheckOnCtx`: one FROM clause of the `selectCheckOnClauses` walk.
#[derive(Clone, Copy)]
struct CheckOnCtx<'a> {
    /// `pSrc`.
    src: &'a SrcList,
    /// `iJoin`: cursors must be left of this one, if not negative.
    i_join: i32,
    /// `bFuncArg`: checking a table-function argument.
    b_func_arg: bool,
    /// `pParent`.
    parent: Option<&'a CheckOnCtx<'a>>,
}

/// `hasRightJoin`.
fn has_right_join(src: &SrcList) -> bool {
    src.a.first().is_some_and(|it| it.jointype & JT_LTORJ != 0)
}

/// `selectCheckOnClausesExpr` (and the walk below it). `Err(b_func_arg)`
/// aborts the walk: the expression references a table to its right.
fn check_on_expr(ctx: &CheckOnCtx<'_>, e: &Expr) -> core::result::Result<(), bool> {
    if (e.has(EP_OuterON) || (e.has(EP_InnerON) && has_right_join(ctx.src))) && ctx.i_join < 0 {
        let c2 = CheckOnCtx {
            i_join: e.w_i_join,
            ..*ctx
        };
        return check_on_expr(&c2, e);
    }
    if e.op == TK_COLUMN {
        let i_tab = e.i_table;
        let mut c = Some(ctx);
        while let Some(x) = c {
            if let Some(ii) = x.src.a.iter().position(|it| it.i_cursor == i_tab) {
                if x.i_join >= 0 && x.src.a[..ii].iter().any(|it| it.i_cursor == x.i_join) {
                    return Err(x.b_func_arg);
                }
                break;
            }
            c = x.parent;
        }
    }
    if let Some(l) = e.p_left.as_deref() {
        check_on_expr(ctx, l)?;
    }
    if let Some(r) = e.p_right.as_deref() {
        check_on_expr(ctx, r)?;
    }
    if let Some(l) = &e.x_list {
        check_on_list(ctx, l)?;
    }
    if let Some(sel) = e.x_select.as_deref() {
        check_on_select(ctx, sel)?;
    }
    if e.has(EP_WinFunc)
        && let Some(w) = e.y_win.as_deref()
    {
        for l in [w.p_partition.as_ref(), w.p_order_by.as_ref()]
            .into_iter()
            .flatten()
        {
            check_on_list(ctx, l)?;
        }
        for x in [
            w.p_filter.as_deref(),
            w.p_start.as_deref(),
            w.p_end.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            check_on_expr(ctx, x)?;
        }
    }
    Ok(())
}

fn check_on_list(ctx: &CheckOnCtx<'_>, l: &ExprList) -> core::result::Result<(), bool> {
    l.a.iter().try_for_each(|it| check_on_expr(ctx, &it.p_expr))
}

/// `selectCheckOnClausesSelect` + `sqlite3WalkSelect`: a subquery with a
/// FROM clause of its own is walked in a child context.
fn check_on_select(ctx: &CheckOnCtx<'_>, sel: &Select) -> core::result::Result<(), bool> {
    let mut arm = Some(sel);
    while let Some(s) = arm {
        if core::ptr::eq(&s.p_src, ctx.src) || s.p_src.a.is_empty() {
            check_on_select_parts(ctx, s)?;
        } else {
            let c2 = CheckOnCtx {
                src: &s.p_src,
                i_join: -1,
                b_func_arg: false,
                parent: Some(ctx),
            };
            check_on_select_parts(&c2, s)?;
        }
        arm = s.p_prior.as_deref();
    }
    Ok(())
}

/// `sqlite3WalkSelectExpr` + `sqlite3WalkSelectFrom` of one SELECT.
fn check_on_select_parts(ctx: &CheckOnCtx<'_>, s: &Select) -> core::result::Result<(), bool> {
    check_on_list(ctx, &s.p_e_list)?;
    if let Some(w) = &s.p_where {
        check_on_expr(ctx, w)?;
    }
    if let Some(l) = &s.p_group_by {
        check_on_list(ctx, l)?;
    }
    if let Some(h) = &s.p_having {
        check_on_expr(ctx, h)?;
    }
    if let Some(l) = &s.p_order_by {
        check_on_list(ctx, l)?;
    }
    if let Some((a, b)) = &s.p_limit {
        check_on_expr(ctx, a)?;
        if let Some(b) = b {
            check_on_expr(ctx, b)?;
        }
    }
    for it in &s.p_src.a {
        if let Some(sub) = it.p_select.as_deref() {
            check_on_select(ctx, sub)?;
        }
        if let Some(args) = &it.func_args {
            check_on_list(ctx, args)?;
        }
    }
    Ok(())
}

/// Whether `sqlite3ProcessJoin` set `SF_OnToWhere`: an ON clause was moved
/// into the WHERE clause, or a table-valued function with arguments is on
/// the right of an outer join or to the left of one.
fn on_to_where(src: &SrcList) -> bool {
    let mut seen_tfunc = false;
    for i in 0..src.a.len().saturating_sub(1) {
        let (left, right) = (&src.a[i], &src.a[i + 1]);
        let outer = right.jointype & JT_OUTER != 0;
        if right.is_on {
            return true;
        }
        if !seen_tfunc {
            seen_tfunc = left.func_args.is_some();
        }
        if (right.func_args.is_some() && outer) || (seen_tfunc && outer) {
            return true;
        }
    }
    false
}

/// `sqlite3SelectCheckOnClauses`.
pub fn sqlite3_select_check_on_clauses(p: &mut Parse, sel: &Select) -> Result<()> {
    if sel.p_src.a.len() < 2 || !on_to_where(&sel.p_src) {
        return Ok(());
    }
    let mut ctx = CheckOnCtx {
        src: &sel.p_src,
        i_join: -1,
        b_func_arg: false,
        parent: None,
    };
    let mut r = match &sel.p_where {
        Some(w) => check_on_expr(&ctx, w),
        None => Ok(()),
    };
    // Table-function arguments attached to a virtual table on the RHS of
    // an outer join are subject to similar constraints.
    ctx.b_func_arg = true;
    let n = sel.p_src.a.len();
    for ii in 0..n {
        if r.is_err() {
            break;
        }
        let item = &sel.p_src.a[ii];
        let Some(args) = &item.func_args else {
            continue;
        };
        ctx.i_join = -1;
        if item.jointype & (JT_LTORJ | JT_RIGHT) != 0 {
            ctx.i_join = item.i_cursor;
        } else if let Some(jj) = (ii + 1..n).find(|&jj| sel.p_src.a[jj].jointype & JT_OUTER != 0) {
            ctx.i_join = sel.p_src.a[jj - 1].i_cursor;
        }
        if ctx.i_join >= 0 {
            r = check_on_list(&ctx, args);
        }
    }
    if let Err(func_arg) = r {
        let msg = format!(
            "{} references tables to its right",
            if func_arg {
                "table-function argument"
            } else {
                "ON clause"
            }
        );
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    Ok(())
}

/// The walker of `sqlite3ExprImpliesNonNullRow`; returns true to abort.
fn implies_not_null_row(e: &Expr, i_cur: i32, is_rj: bool, ecode: &mut bool) -> bool {
    if e.has(EP_OuterON) {
        return false;
    }
    if e.has(EP_InnerON) && is_rj {
        return false;
    }
    match e.op {
        TK_ISNOT | TK_ISNULL | TK_NOTNULL | TK_IS | TK_VECTOR | TK_FUNCTION | TK_TRUTH
        | TK_CASE => {
            return false;
        }
        TK_COLUMN => {
            if e.i_table == i_cur {
                *ecode = true;
                return true;
            }
            return false;
        }
        TK_OR | TK_AND => {
            both_imply(
                e.p_left.as_deref(),
                e.p_right.as_deref(),
                i_cur,
                is_rj,
                ecode,
            );
            return false;
        }
        TK_IN => {
            if e.x_list.as_ref().is_some_and(|l| !l.a.is_empty())
                && let Some(l) = &e.p_left
            {
                walk(l, i_cur, is_rj, ecode);
            }
            return false;
        }
        TK_BETWEEN => {
            if let Some(l) = &e.p_left {
                walk(l, i_cur, is_rj, ecode);
            }
            let list = e.x_list.as_ref().expect("BETWEEN operands");
            both_imply(
                Some(&list.a[0].p_expr),
                Some(&list.a[1].p_expr),
                i_cur,
                is_rj,
                ecode,
            );
            return false;
        }
        _ => {}
    }
    // WRC_Continue: walk the children.
    if let Some(l) = &e.p_left
        && walk(l, i_cur, is_rj, ecode)
    {
        return true;
    }
    if let Some(r) = &e.p_right
        && walk(r, i_cur, is_rj, ecode)
    {
        return true;
    }
    if let Some(list) = &e.x_list {
        for it in &list.a {
            if walk(&it.p_expr, i_cur, is_rj, ecode) {
                return true;
            }
        }
    }
    false
}

fn walk(e: &Expr, i_cur: i32, is_rj: bool, ecode: &mut bool) -> bool {
    implies_not_null_row(e, i_cur, is_rj, ecode) || *ecode
}

/// `bothImplyNotNullRow`.
fn both_imply(e1: Option<&Expr>, e2: Option<&Expr>, i_cur: i32, is_rj: bool, ecode: &mut bool) {
    if !*ecode {
        if let Some(e1) = e1 {
            walk(e1, i_cur, is_rj, ecode);
        }
        if *ecode {
            *ecode = false;
            if let Some(e2) = e2 {
                walk(e2, i_cur, is_rj, ecode);
            }
        }
    }
}

/// `sqlite3ExprImpliesNonNullRow`.
pub fn sqlite3_expr_implies_non_null_row(e: Option<&Expr>, i_tab: i32, is_rj: bool) -> bool {
    let Some(mut e) = e.map(super::expr::sqlite3_expr_skip_collate_and_likely) else {
        return false;
    };
    if e.op == TK_NOTNULL {
        e = e.left();
    } else {
        while e.op == TK_AND {
            if sqlite3_expr_implies_non_null_row(e.p_left.as_deref(), i_tab, is_rj) {
                return true;
            }
            e = e.right();
        }
    }
    let mut ecode = false;
    walk(e, i_tab, is_rj, &mut ecode);
    ecode
}

/// The outer-join strength reduction of `sqlite3Select`: a LEFT JOIN whose
/// right table the WHERE clause requires to be non-NULL becomes an inner
/// join.
pub fn sqlite3_simplify_outer_joins(sel: &mut Select) -> Result<()> {
    for i in 0..sel.p_src.a.len() {
        simplify_outer_join_item(sel, i)?;
    }
    Ok(())
}

/// The OUTER JOIN strength reduction of `sqlite3Select` for FROM term `i`
/// (tag-select-0220), run by the subqueries area's FROM-clause loop.
pub fn sqlite3_simplify_outer_join_item(_p: &mut Parse, sel: &mut Select, i: usize) -> Result<()> {
    simplify_outer_join_item(sel, i)
}

fn simplify_outer_join_item(sel: &mut Select, i: usize) -> Result<()> {
    {
        let item = &sel.p_src.a[i];
        if item.jointype & (JT_LEFT | JT_LTORJ) != 0
            && sqlite3_expr_implies_non_null_row(
                sel.p_where.as_ref(),
                item.i_cursor,
                item.jointype & JT_LTORJ != 0,
            )
        {
            let jt = item.jointype;
            let cur = item.i_cursor;
            if jt & JT_LEFT != 0 {
                if jt & JT_RIGHT != 0 {
                    // FULL JOIN simplifies to RIGHT JOIN.
                    sel.p_src.a[i].jointype &= !JT_LEFT;
                } else {
                    sel.p_src.a[i].jointype &= !(JT_LEFT | JT_OUTER);
                    if let Some(w) = &mut sel.p_where {
                        unset_join_expr(w, cur, false);
                    }
                }
            }
            if jt & JT_LTORJ != 0 {
                for j in i + 1..sel.p_src.a.len() {
                    let jt2 = sel.p_src.a[j].jointype;
                    if jt2 & JT_RIGHT != 0 {
                        if jt2 & JT_LEFT != 0 {
                            // FULL JOIN simplifies to LEFT JOIN.
                            sel.p_src.a[j].jointype &= !JT_RIGHT;
                        } else {
                            // RIGHT JOIN simplifies to JOIN.
                            sel.p_src.a[j].jointype &= !(JT_RIGHT | JT_OUTER);
                            let c2 = sel.p_src.a[j].i_cursor;
                            if let Some(w) = &mut sel.p_where {
                                unset_join_expr(w, c2, true);
                            }
                        }
                    }
                }
                for j in (0..sel.p_src.a.len()).rev() {
                    sel.p_src.a[j].jointype &= !JT_LTORJ;
                    let jt2 = sel.p_src.a[j].jointype;
                    if jt2 & (JT_LEFT | JT_RIGHT) == 0 {
                        let c2 = sel.p_src.a[j].i_cursor;
                        if let Some(w) = &mut sel.p_where {
                            clear_outer_on_expr(w, c2);
                        }
                        // unwrapIfNullRow: no subquery flattening on the VM.
                    }
                    if jt2 & JT_RIGHT != 0 {
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

/// `struct WhereConst` of the constant-propagation optimization.
struct WhereConst {
    /// `mExcludeOn`.
    m_exclude_on: u32,
    /// `bHasAffBlob`.
    b_has_aff_blob: bool,
    /// `nChng`.
    n_chng: usize,
    /// `apExpr[]`: the COLUMN node (identity, cursor, column, affinity) and
    /// its VALUE.
    a: Vec<(*const Expr, i32, i16, u8, Expr)>,
}

/// `constInsert`.
fn const_insert(p: &Parse, c: &mut WhereConst, col: &Expr, val: &Expr, e: &Expr) -> Result<()> {
    if col.has(EP_FixedCol) {
        return Ok(());
    }
    if super::expr::sqlite3_expr_affinity(val) != 0 {
        return Ok(());
    }
    let coll = super::expr::sqlite3_expr_compare_coll_seq(p, e)?;
    if coll.is_some_and(|c| !c.name.eq_ignore_ascii_case("BINARY")) {
        return Ok(());
    }
    if super::subquery::expr_can_return_subtype(val) {
        return Ok(());
    }
    if c.a
        .iter()
        .any(|x| x.1 == col.i_table && x.2 == col.i_column)
    {
        return Ok(());
    }
    let aff = super::expr::sqlite3_expr_affinity(col);
    if aff <= crate::vm::schema::SQLITE_AFF_BLOB {
        c.b_has_aff_blob = true;
    }
    c.a.push((
        col as *const Expr,
        col.i_table,
        col.i_column,
        aff,
        val.clone(),
    ));
    Ok(())
}

/// `findConstInWhere`.
fn find_const_in_where(p: &Parse, c: &mut WhereConst, e: &Expr) -> Result<()> {
    if e.has(c.m_exclude_on) {
        return Ok(());
    }
    if e.op == TK_AND {
        find_const_in_where(p, c, e.right())?;
        return find_const_in_where(p, c, e.left());
    }
    if e.op != TK_EQ {
        return Ok(());
    }
    let (l, r) = (e.left(), e.right());
    if r.op == TK_COLUMN && super::expr::sqlite3_expr_is_constant(l) {
        const_insert(p, c, r, l, e)?;
    }
    if l.op == TK_COLUMN && super::expr::sqlite3_expr_is_constant(r) {
        const_insert(p, c, l, r, e)?;
    }
    Ok(())
}

/// `propagateConstantExprRewriteOne`: true for `WRC_Prune`.
fn propagate_rewrite_one(c: &mut WhereConst, e: &mut Expr, ignore_aff_blob: bool) -> bool {
    if e.op != TK_COLUMN {
        return false;
    }
    if e.has(EP_FixedCol | c.m_exclude_on) {
        return false;
    }
    for x in &c.a {
        if core::ptr::eq(x.0, e) || x.1 != e.i_table || x.2 != e.i_column {
            continue;
        }
        if ignore_aff_blob && x.3 <= crate::vm::schema::SQLITE_AFF_BLOB {
            break;
        }
        c.n_chng += 1;
        e.flags &= !EP_Leaf;
        e.flags |= EP_FixedCol;
        e.p_left = Some(alloc::boxed::Box::new(x.4.clone()));
        break;
    }
    true
}

/// The walk of `propagateConstantExprRewrite`.
fn propagate_rewrite(c: &mut WhereConst, e: &mut Expr) {
    if c.b_has_aff_blob && ((TK_EQ..=TK_GE).contains(&e.op) || e.op == TK_IS) {
        let ra = e
            .p_right
            .as_deref()
            .map_or(0, super::expr::sqlite3_expr_affinity);
        let la = e
            .p_left
            .as_deref()
            .map_or(0, super::expr::sqlite3_expr_affinity);
        if ra != crate::vm::schema::SQLITE_AFF_TEXT
            && let Some(l) = e.p_left.as_deref_mut()
        {
            propagate_rewrite_one(c, l, false);
        }
        if la != crate::vm::schema::SQLITE_AFF_TEXT
            && let Some(r) = e.p_right.as_deref_mut()
        {
            propagate_rewrite_one(c, r, false);
        }
    }
    let ign = c.b_has_aff_blob;
    if propagate_rewrite_one(c, e, ign) {
        return;
    }
    if e.x_select.is_some() {
        return;
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        propagate_rewrite(c, l);
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        propagate_rewrite(c, r);
    }
    if let Some(list) = &mut e.x_list {
        for it in &mut list.a {
            propagate_rewrite(c, &mut it.p_expr);
        }
    }
}

/// `propagateConstants` (called by `sqlite3Select` when the WHERE clause
/// is an AND): substitute `col = constant` into the other uses of `col`.
pub fn sqlite3_propagate_constants(p: &mut Parse, sel: &mut Select) -> Result<usize> {
    if sel.p_where.as_ref().is_none_or(|w| w.op != TK_AND) {
        return Ok(0);
    }
    let mut n_chng = 0;
    loop {
        let mut c = WhereConst {
            m_exclude_on: if sel
                .p_src
                .a
                .first()
                .is_some_and(|it| it.jointype & JT_LTORJ != 0)
            {
                EP_InnerON | EP_OuterON
            } else {
                EP_OuterON
            },
            b_has_aff_blob: false,
            n_chng: 0,
            a: Vec::new(),
        };
        let w = sel.p_where.as_mut().expect("WHERE");
        find_const_in_where(p, &mut c, w)?;
        if !c.a.is_empty() {
            propagate_rewrite(&mut c, w);
            n_chng += c.n_chng;
        }
        if c.n_chng == 0 {
            break;
        }
    }
    Ok(n_chng)
}
