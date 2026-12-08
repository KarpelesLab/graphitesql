//! `ALTER TABLE` (alter.c).
//!
//! Ported so far: `ADD [COLUMN]` (`sqlite3AlterBeginAddColumn` +
//! `sqlite3AlterFinishAddColumn`) for the column shapes that need no
//! run-time check of the existing rows. The rename and drop forms rewrite
//! the schema with the `sqlite_rename_*` / `sqlite_drop_column` SQL
//! functions, which the VM does not provide yet: they return `Unsupported`.

use super::Parse;
use super::ddl::{check_main_schema, find_table_obj, quote_q, sqlite3_change_cookie};
use crate::error::{Error, Result};
use crate::schema::ObjectType;
use crate::sql::ast::{self, ColumnConstraint, Statement};
use crate::sql::token::{Token, tokenize};
use crate::vm::opcodes::*;
use crate::vm::vdbe::P4;
use alloc::format;

/// `BTREE_FILE_FORMAT`.
const BTREE_FILE_FORMAT: i32 = 2;
/// `INITFLAG_AlterAdd`.
const INITFLAG_ALTER_ADD: u16 = 3;

/// `ALTER TABLE`.
pub fn sqlite3_alter(p: &mut Parse, a: &ast::Alter) -> Result<()> {
    match &a.action {
        ast::AlterAction::AddColumn(col, _) => sqlite3_alter_add_column(p, a, col),
        _ => Err(Error::Unsupported("vm: ALTER TABLE action not ported")),
    }
}

/// `pTab->u.tab.addColOffset` of a stored `CREATE TABLE` (set by
/// `sqlite3EndTable`): `13 +` the distance from the table name to the `,`
/// that starts the table constraints, or to the closing `)`.
fn add_col_offset(sql: &str) -> Option<usize> {
    let toks = tokenize(sql).ok()?;
    let word = |i: usize, w: &str| {
        toks.get(i)
            .is_some_and(|t| sql[t.start..t.end].eq_ignore_ascii_case(w))
    };
    if !word(0, "create") || !word(1, "table") || toks.get(3)?.token != Token::LParen {
        return None;
    }
    let name = toks[2].start;
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate().skip(3) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(13 + t.start - name);
                }
            }
            Token::Comma
                if depth == 1
                    && ["constraint", "primary", "unique", "check", "foreign"]
                        .iter()
                        .any(|w| word(i + 1, w)) =>
            {
                return Some(13 + t.start - name);
            }
            _ => {}
        }
    }
    None
}

/// `pColDef` after `alterRtrimFragment`: the column definition from its
/// name to the end of the statement, keeping a trailing `/* … */` comment.
/// `None` for shapes this port does not take apart (other trailing
/// comments, a column named `column`).
fn column_def_text<'a>(z: &'a str, name: &str) -> Option<&'a str> {
    if name.eq_ignore_ascii_case("column") {
        return None;
    }
    let toks = tokenize(z).ok()?;
    let word = |i: usize, w: &str| {
        toks.get(i)
            .is_some_and(|t| z[t.start..t.end].eq_ignore_ascii_case(w))
    };
    let mut i = (0..toks.len()).find(|&i| word(i, "add"))? + 1;
    if word(i, "column") {
        i += 1;
    }
    let start = toks.get(i)?.start;
    let last = toks.iter().rev().find(|t| t.token != Token::Semicolon)?.end;
    let tail = z[last..].trim();
    let end = if tail.is_empty() {
        last
    } else if tail.len() >= 4
        && tail.starts_with("/*")
        && tail.ends_with("*/")
        && !tail[2..tail.len() - 2].contains("*/")
    {
        last + z[last..].find("*/")? + 2
    } else {
        return None;
    };
    Some(&z[start..end])
}

/// `ALTER TABLE … ADD [COLUMN] …`.
fn sqlite3_alter_add_column(p: &mut Parse, a: &ast::Alter, col: &ast::ColumnDef) -> Result<()> {
    let unsupported = || Error::Unsupported("vm: ADD COLUMN shape not ported");
    check_main_schema(a.schema.as_deref())?;
    let i_db = 0;
    // sqlite3AlterBeginAddColumn: sqlite3LocateTableItem, not a virtual
    // table, not a view, isAlterableTable.
    let obj = find_table_obj(p, &a.table)
        .cloned()
        .ok_or_else(unsupported)?;
    let sql = obj.sql.as_deref().ok_or_else(unsupported)?;
    if obj.obj_type != ObjectType::Table
        || obj.name.len() >= 7 && obj.name[..7].eq_ignore_ascii_case("sqlite_")
        || !sql.is_ascii()
    {
        return Err(unsupported());
    }
    let Ok(Statement::CreateTable(ct)) = crate::sql::parse_one(sql) else {
        return Err(unsupported());
    };
    if ct.strict || ct.as_select.is_some() {
        return Err(unsupported());
    }
    let add_col_offset = add_col_offset(sql).ok_or_else(unsupported)?;
    p.may_abort();
    // sqlite3AddColumn on the copy: a new, non-rowid name.
    if ct
        .columns
        .iter()
        .any(|c| c.name.eq_ignore_ascii_case(&col.name))
        || ["rowid", "_rowid_", "oid"]
            .iter()
            .any(|r| col.name.eq_ignore_ascii_case(r))
        || ct.columns.len() >= 2000
    {
        return Err(unsupported());
    }
    // The column shapes whose checks are compile-time only: no PRIMARY KEY /
    // UNIQUE, CHECK, REFERENCES or generated column, a constant literal
    // default, and NOT NULL only with a non-NULL default.
    let mut not_null = false;
    let mut has_default = false;
    for k in &col.constraints {
        match k {
            ColumnConstraint::NotNull(_) => not_null = true,
            ColumnConstraint::Default(e, _) => {
                has_default = match e {
                    ast::Expr::Literal(ast::Literal::Null) => false,
                    ast::Expr::Literal(_) => true,
                    ast::Expr::Unary { expr, .. }
                        if matches!(
                            &**expr,
                            ast::Expr::Literal(ast::Literal::Integer(_) | ast::Literal::Real(_))
                        ) =>
                    {
                        true
                    }
                    _ => return Err(unsupported()),
                }
            }
            ColumnConstraint::Collate(z) => {
                if crate::vm::schema::sqlite3_locate_coll_seq(z).is_none() {
                    return Err(unsupported());
                }
            }
            _ => return Err(unsupported()),
        }
    }
    if not_null && !has_default {
        return Err(unsupported());
    }
    // Modify the CREATE TABLE statement (alterRtrimFragment of the column
    // definition).
    let z_col = column_def_text(super::ddl::z_sql(p)?, &col.name).ok_or_else(unsupported)?;
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "UPDATE \"main\".sqlite_master SET sql = printf('%.{n}s, ',sql) || {col} || \
             substr(sql,1+length(printf('%.{n}s',sql))) WHERE type = 'table' AND name = {tab}",
            n = add_col_offset,
            col = quote_q(Some(z_col)),
            tab = quote_q(Some(&obj.name)),
        ),
    )?;
    // sqlite3FailIfConcurrentWriter
    p.v.add_op2(OP_NoWriter, obj.rootpage as i32, i_db);
    // The file format is at least 3.
    let r1 = p.get_temp_reg();
    p.v.add_op3(OP_ReadCookie, i_db, r1, BTREE_FILE_FORMAT);
    p.v.add_op2(OP_AddImm, r1, -2);
    let here = p.v.current_addr();
    p.v.add_op2(OP_IfPos, r1, here + 2);
    p.v.add_op3(OP_SetCookie, i_db, BTREE_FILE_FORMAT, 3);
    p.release_temp_reg(r1);
    // renameReloadSchema
    sqlite3_change_cookie(p, i_db);
    for db in [i_db, 1] {
        // sqlite3VdbeAddParseSchemaOp with no WHERE clause.
        p.v.add_op4(OP_ParseSchema, db, 0, 0, P4::NotUsed);
        p.v.change_p5(INITFLAG_ALTER_ADD);
        p.may_abort();
    }
    Ok(())
}
