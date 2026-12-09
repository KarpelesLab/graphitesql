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
use alloc::string::String;

/// `BTREE_FILE_FORMAT`.
const BTREE_FILE_FORMAT: i32 = 2;
/// `INITFLAG_AlterAdd`.
const INITFLAG_ALTER_ADD: u16 = 3;

/// `INITFLAG_AlterRename`.
const INITFLAG_ALTER_RENAME: u16 = 1;
/// `INITFLAG_AlterDrop`.
const INITFLAG_ALTER_DROP: u16 = 2;

/// `ALTER TABLE`.
pub fn sqlite3_alter(p: &mut Parse, a: &ast::Alter) -> Result<()> {
    match &a.action {
        ast::AlterAction::AddColumn(col, _) => sqlite3_alter_add_column(p, a, col),
        ast::AlterAction::RenameTable(new) => sqlite3_alter_rename_table(p, a, new),
        ast::AlterAction::RenameColumn { old, new, .. } => {
            sqlite3_alter_rename_column(p, a, old, new)
        }
        ast::AlterAction::DropColumn(col) => sqlite3_alter_drop_column(p, a, col),
    }
}

/// The `SQLITE_ALTER_TABLE` check (arguments: database, table, column).
fn auth_alter(p: &mut Parse, z_db: &str, z_tab: &str, z_col: Option<&str>) -> Result<bool> {
    super::auth::auth_check(
        p,
        super::auth::action::ALTER_TABLE,
        Some(z_db),
        Some(z_tab),
        z_col,
    )
}

/// `sqlite3ErrorMsg` + abandon the statement.
fn fail<T>(p: &mut Parse, msg: String) -> Result<T> {
    p.error_msg(msg.clone());
    Err(Error::Error(msg))
}

/// What `sqlite3LocateTableItem` found for an `ALTER TABLE` target.
struct Target {
    obj: crate::schema::SchemaObject,
    view: bool,
    /// `IsVirtual(pTab)`.
    virt: bool,
}

/// Whether the catalog entry `obj` is a virtual table.
fn is_virtual_obj(obj: &crate::schema::SchemaObject) -> bool {
    obj.obj_type == ObjectType::Table
        && obj.sql.as_deref().is_some_and(|s| {
            s.len() >= 14 && s.as_bytes()[..14].eq_ignore_ascii_case(b"create virtual")
        })
}

/// `sqlite3LocateTableItem` of the table an `ALTER TABLE` names (main
/// database only; a virtual table is not ported).
fn locate_target(p: &mut Parse, a: &ast::Alter) -> Result<Target> {
    check_main_schema(a.schema.as_deref())?;
    let Some(obj) = find_table_obj(p, &a.table).cloned() else {
        // sqlite3LocateTableItem finds the schema tables (under their
        // canonical names), which the VM catalog does not model; every
        // ALTER form then fails isAlterableTable on them.
        let schema = a.schema.as_deref().map(str::to_ascii_lowercase);
        let canonical = match (schema.as_deref(), a.table.to_ascii_lowercase().as_str()) {
            (Some("temp"), "sqlite_master" | "sqlite_schema")
            | (None | Some("temp"), "sqlite_temp_master" | "sqlite_temp_schema") => {
                Some("sqlite_temp_master")
            }
            (None | Some("main"), "sqlite_master" | "sqlite_schema") => Some("sqlite_master"),
            _ => None,
        };
        if let Some(c) = canonical {
            return fail(p, format!("table {c} may not be altered"));
        }
        let name = match &a.schema {
            Some(db) => format!("{db}.{}", a.table),
            None => a.table.clone(),
        };
        return fail(p, format!("no such table: {name}"));
    };
    let view = obj.obj_type == ObjectType::View;
    let virt = is_virtual_obj(&obj);
    Ok(Target { obj, view, virt })
}

/// `isAlterableTable`.
fn is_alterable_table(p: &mut Parse, name: &str) -> Result<()> {
    if name.len() >= 7 && name.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_") {
        return fail(p, format!("table {name} may not be altered"));
    }
    Ok(())
}

/// `isRealTable` (`iOp` 0: rename columns, 1: drop column).
fn is_real_table(p: &mut Parse, t: &Target, i_op: usize) -> Result<()> {
    if t.view || t.virt {
        let op = ["rename columns of", "drop column from"][i_op];
        let ty = if t.virt { "virtual table" } else { "view" };
        return fail(p, format!("cannot {op} {ty} \"{}\"", t.obj.name));
    }
    Ok(())
}

/// The parsed `CREATE TABLE` of a target table.
fn target_create(t: &Target) -> Result<ast::CreateTable> {
    match t.obj.sql.as_deref().map(crate::sql::parse_one) {
        Some(Ok(Statement::CreateTable(ct))) => Ok(ct),
        _ => Err(Error::Unsupported("vm: ALTER TABLE target definition")),
    }
}

/// The source text of the column-name token of `ALTER TABLE … RENAME
/// [COLUMN] x` / `DROP [COLUMN] x` (`%T` of `pOld` / `pName`).
fn action_token(p: &Parse, kw: &str) -> Option<String> {
    let z = super::ddl::z_sql(p).ok()?;
    let toks = tokenize(z).ok()?;
    let word = |i: usize, w: &str| {
        toks.get(i)
            .is_some_and(|t| z[t.start..t.end].eq_ignore_ascii_case(w))
    };
    let mut i = (3..toks.len()).find(|&i| word(i, kw))? + 1;
    if word(i, "column") && !word(i + 1, "to") && toks.get(i + 1).is_some() {
        i += 1;
    }
    toks.get(i).map(|t| String::from(&z[t.start..t.end]))
}

/// `%w`: double the `"` of an identifier.
fn quote_w(z: &str) -> String {
    z.replace('"', "\"\"")
}

/// `renameTestSchema`.
fn rename_test_schema(
    p: &mut Parse,
    z_db: &str,
    b_temp: bool,
    z_when: &str,
    no_dqs: i32,
) -> Result<()> {
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "SELECT 1 FROM \"{}\".sqlite_master WHERE name NOT LIKE 'sqliteX_%' ESCAPE 'X' \
             AND sql NOT LIKE 'create virtual%' AND sqlite_rename_test({}, sql, type, name, {}, {}, {})=NULL ",
            quote_w(z_db),
            quote_q(Some(z_db)),
            b_temp as i32,
            quote_q(Some(z_when)),
            no_dqs
        ),
    )?;
    if !b_temp {
        super::ddl::sqlite3_nested_parse(
            p,
            &format!(
                "SELECT 1 FROM temp.sqlite_master WHERE name NOT LIKE 'sqliteX_%' ESCAPE 'X' \
                 AND sql NOT LIKE 'create virtual%' AND sqlite_rename_test({}, sql, type, name, 1, {}, {})=NULL ",
                quote_q(Some(z_db)),
                quote_q(Some(z_when)),
                no_dqs
            ),
        )?;
    }
    Ok(())
}

/// `renameFixQuotes`.
fn rename_fix_quotes(p: &mut Parse, z_db: &str, b_temp: bool) -> Result<()> {
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "UPDATE \"{}\".sqlite_master SET sql = sqlite_rename_quotefix({}, sql)\
             WHERE name NOT LIKE 'sqliteX_%' ESCAPE 'X' AND sql NOT LIKE 'create virtual%'",
            quote_w(z_db),
            quote_q(Some(z_db))
        ),
    )?;
    if !b_temp {
        super::ddl::sqlite3_nested_parse(
            p,
            "UPDATE temp.sqlite_master SET sql = sqlite_rename_quotefix('temp', sql)\
             WHERE name NOT LIKE 'sqliteX_%' ESCAPE 'X' AND sql NOT LIKE 'create virtual%'",
        )?;
    }
    Ok(())
}

/// `renameReloadSchema`.
fn rename_reload_schema(p: &mut Parse, i_db: i32, p5: u16) {
    sqlite3_change_cookie(p, i_db);
    let dbs: &[i32] = if i_db != 1 { &[0, 1] } else { &[1] };
    for &db in dbs {
        p.v.add_op4(OP_ParseSchema, db, 0, 0, P4::NotUsed);
        p.v.change_p5(p5);
        p.may_abort();
    }
}

/// `sqlite3AlterRenameTable`.
fn sqlite3_alter_rename_table(p: &mut Parse, a: &ast::Alter, z_name: &str) -> Result<()> {
    let t = locate_target(p, a)?;
    let z_db = "main";
    let i_db = 0;
    if find_table_obj(p, z_name).is_some()
        || p.ddl
            .objects
            .iter()
            .any(|o| o.obj_type == ObjectType::Index && o.name.eq_ignore_ascii_case(z_name))
    {
        return fail(
            p,
            format!("there is already another table or index with this name: {z_name}"),
        );
    }
    is_alterable_table(p, &t.obj.name)?;
    if z_name.len() >= 7 && z_name.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_") {
        return fail(
            p,
            format!("object name reserved for internal use: {z_name}"),
        );
    }
    if t.view {
        return fail(p, format!("view {} may not be altered", t.obj.name));
    }
    if !auth_alter(p, z_db, &t.obj.name, None)? {
        return Ok(());
    }
    // sqlite3ViewGetColumnNames connects the virtual table (a module the
    // VM implements); OP_VRename runs its xRename.
    let p_vtab = if t.virt {
        match p.db_schema(i_db).find_vtab(&t.obj.name) {
            Some(tab) => tab.vtab.clone().filter(|v| v.module.has_rename()),
            None => return Err(Error::Unsupported("vm: RENAME of a virtual table")),
        }
    } else {
        None
    };
    p.may_abort();
    let z_tab = t.obj.name.clone();
    let n_tab = z_tab.chars().count();
    let (qdb, qtab, qname) = (
        quote_q(Some(z_db)),
        quote_q(Some(&z_tab)),
        quote_q(Some(z_name)),
    );
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "UPDATE \"{wdb}\".sqlite_master SET \
             sql = CASE WHEN type='index' AND name LIKE 'sqliteX_autoindex%' ESCAPE 'X' THEN sql \
             ELSE sqlite_rename_table({qdb}, type, name, sql, {qtab}, {qname}, {tmp}) END, \
             tbl_name = CASE WHEN tbl_name={qtab} COLLATE nocase AND (type!='trigger' OR {tmp}=0 OR \
               sqlite_rename_test({qdb}, sql, type, name, 1, 'after rename', 0)) \
             THEN {qname} ELSE tbl_name END, \
             name = CASE WHEN type='table' AND tbl_name={qtab} COLLATE nocase THEN {qname} \
             WHEN type='index' AND name LIKE 'sqliteX_autoindex%' ESCAPE 'X' \
             THEN 'sqlite_autoindex_' || {qname} || substr(name,{n_tab}+18) \
             ELSE name END \
             WHERE (type!='index' OR tbl_name={qtab} COLLATE nocase) \
             AND (name NOT LIKE 'sqliteX_%' ESCAPE 'X' \
             OR (type='index' AND name LIKE 'sqliteX_autoindex%' ESCAPE 'X'))",
            wdb = quote_w(z_db),
            tmp = (i_db == 1) as i32,
        ),
    )?;
    if find_table_obj(p, "sqlite_sequence").is_some() {
        super::ddl::sqlite3_nested_parse(
            p,
            &format!(
                "UPDATE \"{}\".sqlite_sequence set name = {qname} WHERE name = {qtab}",
                quote_w(z_db)
            ),
        )?;
    }
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "UPDATE sqlite_temp_schema SET \
             sql = sqlite_rename_table({qdb}, type, name, sql, {qtab}, {qname}, 1), \
             tbl_name = CASE WHEN tbl_name={qtab} COLLATE nocase AND \
               sqlite_rename_test({qdb}, sql, type, name, 1, 'after rename', 0) \
             THEN {qname} ELSE tbl_name END \
             WHERE type IN ('view', 'trigger')"
        ),
    )?;
    if let Some(vt) = p_vtab {
        let i = p.alloc_mem();
        p.v.load_string(i, z_name);
        p.v.add_op4(OP_VRename, i, 0, 0, crate::vm::vdbe::P4::Vtab(vt));
    }
    rename_reload_schema(p, i_db, INITFLAG_ALTER_RENAME);
    rename_test_schema(p, z_db, false, "after rename", 0)
}

/// `isRowidAlias`.
fn is_rowid_alias(p: &mut Parse, has_rowid: bool, z_col: &str, z_op: &str) -> Result<()> {
    if has_rowid
        && ["rowid", "_rowid_", "oid"]
            .iter()
            .any(|r| z_col.eq_ignore_ascii_case(r))
    {
        return fail(p, format!("cannot {z_op} rowid alias: {z_col}"));
    }
    Ok(())
}

/// `sqlite3AlterRenameColumn`.
fn sqlite3_alter_rename_column(
    p: &mut Parse,
    a: &ast::Alter,
    z_old: &str,
    z_new: &str,
) -> Result<()> {
    let t = locate_target(p, a)?;
    is_alterable_table(p, &t.obj.name)?;
    is_real_table(p, &t, 0)?;
    let z_db = "main";
    let i_schema = 0;
    if !auth_alter(p, z_db, &t.obj.name, None)? {
        return Ok(());
    }
    let ct = target_create(&t)?;
    let Some(i_col) = ct
        .columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(z_old))
    else {
        let tok = action_token(p, "rename").unwrap_or_else(|| String::from(z_old));
        return fail(p, format!("no such column: \"{tok}\""));
    };
    rename_test_schema(p, z_db, false, "", 0)?;
    rename_fix_quotes(p, z_db, false)?;
    p.may_abort();
    let has_rowid = !ct.without_rowid;
    is_rowid_alias(p, has_rowid, z_old, "rename from")?;
    is_rowid_alias(p, has_rowid, z_new, "rename to")?;
    // bQuote: the new name was written quoted (`sqlite3Isquote` is the
    // ctype bit 0x80, which the nested `%d` prints as 128).
    let b_quote = {
        let z = super::ddl::z_sql(p)?;
        let toks = tokenize(z).map_err(|_| Error::Unsupported("vm: ALTER text"))?;
        let last = toks
            .iter()
            .rev()
            .find(|t| t.token != Token::Semicolon)
            .ok_or(Error::Unsupported("vm: ALTER text"))?;
        matches!(z.as_bytes()[last.start], b'"' | b'\'' | b'`' | b'[')
    };
    let (qdb, qtab, qnew) = (
        quote_q(Some(z_db)),
        quote_q(Some(&t.obj.name)),
        quote_q(Some(z_new)),
    );
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "UPDATE \"{}\".sqlite_master SET \
             sql = sqlite_rename_column(sql, type, name, {qdb}, {qtab}, {i_col}, {qnew}, {bq}, {tmp}) \
             WHERE name NOT LIKE 'sqliteX_%' ESCAPE 'X'  AND (type != 'index' OR tbl_name = {qtab})",
            quote_w(z_db),
            bq = if b_quote { 128 } else { 0 },
            tmp = (i_schema == 1) as i32,
        ),
    )?;
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "UPDATE temp.sqlite_master SET \
             sql = sqlite_rename_column(sql, type, name, {qdb}, {qtab}, {i_col}, {qnew}, {bq}, 1) \
             WHERE type IN ('trigger', 'view')",
            bq = if b_quote { 128 } else { 0 },
        ),
    )?;
    rename_reload_schema(p, i_schema, INITFLAG_ALTER_RENAME);
    rename_test_schema(p, z_db, false, "after rename", 1)
}

/// `sqlite3AlterDropColumn`.
fn sqlite3_alter_drop_column(p: &mut Parse, a: &ast::Alter, z_col: &str) -> Result<()> {
    let t = locate_target(p, a)?;
    is_alterable_table(p, &t.obj.name)?;
    is_real_table(p, &t, 1)?;
    let ct = target_create(&t)?;
    let Some(i_col) = ct
        .columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(z_col))
    else {
        let tok = action_token(p, "drop").unwrap_or_else(|| String::from(z_col));
        return fail(p, format!("no such column: \"{tok}\""));
    };
    is_rowid_alias(p, !ct.without_rowid, z_col, "drop")?;
    // COLFLAG_PRIMKEY / COLFLAG_UNIQUE.
    let col = &ct.columns[i_col];
    let primkey = col
        .constraints
        .iter()
        .any(|k| matches!(k, ColumnConstraint::PrimaryKey { .. }))
        || ct.constraints.iter().any(|k| {
            matches!(k, ast::TableConstraint::PrimaryKey(cols, _)
                if cols.iter().any(|(n, _)| n.eq_ignore_ascii_case(&col.name)))
        });
    let unique = col
        .constraints
        .iter()
        .any(|k| matches!(k, ColumnConstraint::Unique(_)));
    if primkey || unique {
        return fail(
            p,
            format!(
                "cannot drop {} column: \"{z_col}\"",
                if primkey { "PRIMARY KEY" } else { "UNIQUE" }
            ),
        );
    }
    if ct.columns.len() <= 1 {
        return fail(
            p,
            format!("cannot drop column \"{z_col}\": no other columns exist"),
        );
    }
    let tab = p
        .schema
        .find_table(&t.obj.name)
        .cloned()
        .ok_or(Error::Unsupported("vm: DROP COLUMN of an unported table"))?;
    let z_db = "main";
    let i_db = 0;
    if !auth_alter(p, z_db, &t.obj.name, Some(z_col))? {
        return Ok(());
    }
    rename_test_schema(p, z_db, false, "", 0)?;
    rename_fix_quotes(p, z_db, false)?;
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "UPDATE \"{}\".sqlite_master SET sql = sqlite_drop_column({i_db}, sql, {i_col}) \
             WHERE (type=='table' AND tbl_name={} COLLATE nocase)",
            quote_w(z_db),
            quote_q(Some(&tab.name))
        ),
    )?;
    rename_reload_schema(p, i_db, INITFLAG_ALTER_DROP);
    rename_test_schema(p, z_db, false, "after drop column", 1)?;
    if p.z_err_msg.is_some() {
        return Ok(());
    }
    p.v.add_op0(OP_DbLock);
    use crate::vm::schema::COLFLAG_VIRTUAL;
    if tab.a_col[i_col].col_flags & COLFLAG_VIRTUAL != 0 {
        return Ok(());
    }
    let i_cur = p.n_tab;
    p.n_tab += 1;
    super::build::sqlite3_open_table(p, i_cur, i_db, &tab, OP_OpenWrite);
    let addr = p.v.add_op1(OP_Rewind, i_cur);
    p.n_mem += 1;
    let reg = p.n_mem;
    let mut n_field = 0;
    let pk = if tab.has_rowid() {
        p.v.add_op2(OP_Rowid, i_cur, reg);
        p.n_mem += tab.n_col();
        None
    } else {
        let pk = super::build::sqlite3_primary_key_index(&tab)
            .cloned()
            .ok_or(Error::Unsupported("vm: WITHOUT ROWID table without PK"))?;
        p.n_mem += pk.n_column as i32;
        for i in 0..pk.n_key_col as i32 {
            p.v.add_op3(OP_Column, i_cur, i, reg + i + 1);
        }
        n_field = pk.n_key_col as i32;
        Some(pk)
    };
    p.n_mem += 1;
    let reg_rec = p.n_mem;
    for i in 0..tab.a_col.len() {
        if i == i_col || tab.a_col[i].col_flags & COLFLAG_VIRTUAL != 0 {
            continue;
        }
        let reg_out = if let Some(pk) = &pk {
            let i_pos = pk.table_column_to_index(i as i16);
            let i_col_pos = pk.table_column_to_index(i_col as i16);
            if i_pos < pk.n_key_col as i32 {
                continue;
            }
            reg + 1 + i_pos - (i_pos > i_col_pos) as i32
        } else {
            reg + 1 + n_field
        };
        if i as i32 == tab.i_pkey as i32 {
            p.v.add_op2(OP_Null, 0, reg_out);
        } else {
            super::expr::sqlite3_expr_code_get_column_of_table(p, &tab, i_cur, i as i32, reg_out)?;
            p.v.delete_prior_opcode(OP_RealAffinity);
        }
        n_field += 1;
    }
    if n_field == 0 {
        p.n_mem += 1;
        p.v.add_op2(OP_Null, 0, reg + 1);
        n_field = 1;
    }
    p.v.add_op3(OP_MakeRecord, reg + 1, n_field, reg_rec);
    if let Some(pk) = &pk {
        p.v.add_op4_int(OP_IdxInsert, i_cur, reg_rec, reg + 1, pk.n_key_col as i32);
    } else {
        p.v.add_op3(OP_Insert, i_cur, reg_rec, reg);
    }
    p.v.change_p5(crate::vm::vdbe::OPFLAG_SAVEPOSITION);
    p.v.add_op2(OP_Next, i_cur, addr + 1);
    p.v.jump_here(addr);
    Ok(())
}

/// `pTab->u.tab.addColOffset` of a stored `CREATE TABLE` (set by
/// `sqlite3EndTable`): `13 +` the distance from the table name to the `,`
/// that starts the table constraints, or to the closing `)`.
pub(crate) fn add_col_offset(sql: &str) -> Option<usize> {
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
    if is_virtual_obj(&obj) {
        return fail(p, "virtual tables may not be altered".into());
    }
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
    // sqlite3AlterFinishAddColumn.
    if !auth_alter(p, "main", &obj.name, None)? {
        return Ok(());
    }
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
