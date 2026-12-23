//! `ALTER TABLE` (alter.c).
//!
//! Ported so far: `ADD [COLUMN]` (`sqlite3AlterBeginAddColumn` +
//! `sqlite3AlterFinishAddColumn`) for the column shapes that need no
//! run-time check of the existing rows. The rename and drop forms rewrite
//! the schema with the `sqlite_rename_*` / `sqlite_drop_column` SQL
//! functions, which the VM does not provide yet: they return `Unsupported`.

use super::Parse;
use super::ddl::{find_index_obj_in, find_table_obj_in, quote_q, sqlite3_change_cookie};
use crate::error::{Error, Result};
use crate::schema::ObjectType;
use crate::sql::ast::{self, ColumnConstraint, Statement};
use crate::sql::token::{Token, tokenize};
use crate::vm::opcodes::*;
use crate::vm::vdbe::P4;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};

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
    // The ALTER TABLE functions resolve names in every database
    // (`zDbSName`, by `iDb`).
    p.v.vtab_db_names = (0..p.n_db()).map(|i| String::from(p.db_name(i))).collect();
    // ... and read `SQLITE_TrustedSchema`.
    p.v.vtab_db_flags = p.trig.db_flags;
    match &a.action {
        ast::AlterAction::AddColumn(col, _) => sqlite3_alter_add_column(p, a, col),
        ast::AlterAction::RenameTable(new) => sqlite3_alter_rename_table(p, a, new),
        ast::AlterAction::RenameColumn { old, new, .. } => {
            sqlite3_alter_rename_column(p, a, old, new)
        }
        ast::AlterAction::DropColumn(col) => sqlite3_alter_drop_column(p, a, col),
        ast::AlterAction::DropConstraint(name) => {
            sqlite3_alter_drop_constraint(p, a, Some(name), None)
        }
        ast::AlterAction::DropNotNull(col) => sqlite3_alter_drop_constraint(p, a, None, Some(col)),
        ast::AlterAction::SetNotNull {
            column,
            constraint_text,
        } => sqlite3_alter_set_not_null(p, a, column, constraint_text),
        ast::AlterAction::AddCheck {
            name,
            expr,
            expr_text,
            constraint_text,
        } => sqlite3_alter_add_constraint(p, a, name.as_deref(), expr, expr_text, constraint_text),
    }
}

/// `INITFLAG_AlterDropCons`.
const INITFLAG_ALTER_DROP_CONS: u16 = 4;
/// `SQLITE_CONSTRAINT`.
const SQLITE_CONSTRAINT: i32 = 19;

/// `alterFindTable`: the table an `ALTER TABLE` constraint edit names, a
/// real (`edit constraints of`), alterable table; the `SQLITE_ALTER_TABLE`
/// check when `b_auth`. `None`: the authorizer said ignore.
fn alter_find_table(p: &mut Parse, a: &ast::Alter, b_auth: bool) -> Result<Option<Target>> {
    let t = locate_target(p, a)?;
    if t.view || t.virt {
        let ty = if t.virt { "virtual table" } else { "view" };
        return fail(
            p,
            format!("cannot edit constraints of {ty} \"{}\"", t.obj.name),
        );
    }
    is_alterable_table(p, &t.obj.name)?;
    if b_auth && !auth_alter(p, &t.z_db.clone(), &t.obj.name.clone(), None)? {
        return Ok(None);
    }
    Ok(Some(t))
}

/// `alterFindCol`: the index of column `z_col` of the target (`no such
/// column: %s`), then the `SQLITE_ALTER_TABLE` check on it. `None`: the
/// authorizer said ignore.
fn alter_find_col(p: &mut Parse, t: &Target, z_col: &str) -> Result<Option<usize>> {
    let ct = target_create(t)?;
    let Some(i_col) = ct
        .columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(z_col))
    else {
        // sqlite3ErrorMsg with `%s`: no error offset.
        let msg = format!("no such column: {z_col}");
        p.error_msg(msg.clone());
        return Err(Error::ErrorAt(msg, usize::MAX));
    };
    let col = ct.columns[i_col].name.clone();
    if !auth_alter(p, &t.z_db.clone(), &t.obj.name.clone(), Some(&col))? {
        return Ok(None);
    }
    Ok(Some(i_col))
}

/// `sqlite3AlterDropConstraint`: `DROP CONSTRAINT name` (`z_cons`) or
/// `ALTER col DROP NOT NULL` (`z_col`).
fn sqlite3_alter_drop_constraint(
    p: &mut Parse,
    a: &ast::Alter,
    z_cons: Option<&str>,
    z_col: Option<&str>,
) -> Result<()> {
    let Some(t) = alter_find_table(p, a, z_cons.is_some())? else {
        return Ok(());
    };
    let z_arg = match (z_cons, z_col) {
        (Some(c), _) => quote_q(Some(c)),
        (None, Some(col)) => match alter_find_col(p, &t, col)? {
            Some(i) => format!("{i}"),
            None => return Ok(()),
        },
        (None, None) => return Err(super::internal_error("DROP CONSTRAINT target")),
    };
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "UPDATE \"{}\".sqlite_master SET sql = sqlite_drop_constraint(sql, {z_arg}) \
             WHERE type='table' AND tbl_name={} COLLATE nocase",
            quote_w(&t.z_db),
            quote_q(Some(&t.obj.name))
        ),
    )?;
    rename_reload_schema(p, t.i_db, INITFLAG_ALTER_DROP_CONS);
    Ok(())
}

/// `sqlite3AlterSetNotNull`: `ALTER col SET NOT NULL [ON CONFLICT …]`.
fn sqlite3_alter_set_not_null(
    p: &mut Parse,
    a: &ast::Alter,
    z_col: &str,
    z_cons: &str,
) -> Result<()> {
    let Some(t) = alter_find_table(p, a, false)? else {
        return Ok(());
    };
    let Some(i_col) = alter_find_col(p, &t, z_col)? else {
        return Ok(());
    };
    // The column as written (`%.*s` of the token).
    let col_tok =
        alter_col_token(p).unwrap_or_else(|| format!("\"{}\"", z_col.replace('"', "\"\"")));
    p.v.add_op2(OP_NoWriter, t.obj.rootpage as i32, t.i_db);
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "SELECT sqlite_fail('constraint failed', {SQLITE_CONSTRAINT}) \
             FROM {}.{} AS x WHERE x.{col_tok} IS NULL",
            quote_q(Some(&t.z_db)),
            quote_q(Some(&t.obj.name))
        ),
    )?;
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "UPDATE \"{}\".sqlite_master SET sql = sqlite_add_constraint(\
             sqlite_drop_constraint(sql, {i_col}), {}, {i_col}) \
             WHERE type='table' AND tbl_name={} COLLATE nocase",
            quote_w(&t.z_db),
            quote_q(Some(z_cons)),
            quote_q(Some(&t.obj.name))
        ),
    )?;
    rename_reload_schema(p, t.i_db, INITFLAG_ALTER_DROP_CONS);
    Ok(())
}

/// The source text of the column token of `ALTER TABLE … ALTER [COLUMN]
/// col …`.
fn alter_col_token(p: &Parse) -> Option<String> {
    let z = super::ddl::z_sql(p).ok()?;
    let toks = tokenize(z).ok()?;
    let is = |i: usize, kw: &str| matches!(toks.get(i).map(|t| &t.token), Some(Token::Word(w)) if w.eq_ignore_ascii_case(kw));
    // The second ALTER (the first is the statement's).
    let k = (1..toks.len()).find(|&i| is(i, "alter"))?;
    let i = if is(k + 1, "column") && !is(k + 2, "drop") && !is(k + 2, "set") {
        k + 2
    } else {
        k + 1
    };
    toks.get(i).map(|t| String::from(&z[t.start..t.end]))
}

/// `sqlite3AlterAddConstraint`: `ADD [CONSTRAINT name] CHECK(expr) [ON
/// CONFLICT …]`.
fn sqlite3_alter_add_constraint(
    p: &mut Parse,
    a: &ast::Alter,
    z_name: Option<&str>,
    expr: &ast::Expr,
    z_expr: &str,
    z_cons: &str,
) -> Result<()> {
    let Some(t) = alter_find_table(p, a, true)? else {
        return Ok(());
    };
    // sqlite3ResolveSelfReference(NC_IsCheck): no internal-use function.
    let tab = p
        .db_schema(t.i_db)
        .find_table(&t.obj.name)
        .cloned()
        .ok_or_else(|| super::internal_error("ADD CONSTRAINT of an unmodelled table"))?;
    // The expression is the statement's own: its errors keep their offsets.
    let x = super::tree::expr_from_ast(expr, &mut p.vars)?;
    super::ddl::resolve_self_reference_expr(p, &tab, x, super::resolve::NC_IsCheck)?;
    if let Some(name) = z_name {
        let msg = format!("constraint {} already exists", name.replace('\'', "''"));
        super::ddl::sqlite3_nested_parse(
            p,
            &format!(
                "SELECT sqlite_fail('{msg}', 1) FROM \"{}\".sqlite_master \
                 WHERE type='table' AND tbl_name={} COLLATE nocase \
                 AND sqlite_find_constraint(sql, {})",
                quote_w(&t.z_db),
                quote_q(Some(&t.obj.name)),
                quote_q(Some(name))
            ),
        )?;
    }
    p.v.add_op2(OP_NoWriter, t.obj.rootpage as i32, t.i_db);
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "SELECT sqlite_fail('constraint failed', {SQLITE_CONSTRAINT}) \
             FROM {}.{} WHERE ({z_expr}) IS FALSE",
            quote_q(Some(&t.z_db)),
            quote_q(Some(&t.obj.name))
        ),
    )?;
    // The constraint's text runs to the end of the statement
    // (alterRtrimFragment keeps the C comments after it).
    let z_cons = match super::ddl::z_sql(p) {
        Ok(z) => match z.rfind(z_cons) {
            Some(at) => String::from(&z[at..rtrim_fragment_end(z, at + z_cons.len())]),
            None => String::from(z_cons),
        },
        Err(_) => String::from(z_cons),
    };
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "UPDATE \"{}\".sqlite_master SET sql = sqlite_add_constraint(sql, {}, -1) \
             WHERE type='table' AND tbl_name={} COLLATE nocase",
            quote_w(&t.z_db),
            quote_q(Some(&z_cons)),
            quote_q(Some(&t.obj.name))
        ),
    )?;
    rename_reload_schema(p, t.i_db, INITFLAG_ALTER_DROP_CONS);
    Ok(())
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
    /// The database holding it (`iDb`).
    i_db: i32,
    /// Its name (`zDbSName`).
    z_db: String,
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

/// `sqlite3LocateTableItem` of the table an `ALTER TABLE` names: in the
/// database named, else the first holding it (TEMP, main, then the
/// attached ones).
fn locate_target(p: &mut Parse, a: &ast::Alter) -> Result<Target> {
    let found = p
        .db_search_order(a.schema.as_deref())
        .into_iter()
        .find_map(|i| find_table_obj_in(p, i, &a.table).map(|o| (i, o.clone())));
    let Some((i_db, obj)) = found else {
        // sqlite3LocateTableItem finds the schema tables (under their
        // canonical names), which the VM catalog does not model; every
        // ALTER form then fails isAlterableTable on them.
        let schema = a.schema.as_deref().map(|s| match p.find_db_name(s) {
            Some(1) => "temp",
            Some(_) => "main",
            None => "?",
        });
        let canonical = match (schema, a.table.to_ascii_lowercase().as_str()) {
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
        // An eponymous virtual table (`json_each`, `pragma_table_info`, …):
        // TF_Eponymous fails isAlterableTable (ADD COLUMN refuses any
        // virtual table first).
        let main_or_any = a
            .schema
            .as_deref()
            .is_none_or(|s| p.find_db_name(s).is_some());
        if main_or_any
            && let Ok(Some(t)) =
                super::vtab::sqlite3_vtab_eponymous_table(&a.table, p.vars.conn_ext.as_deref())
        {
            if let ast::AlterAction::AddColumn(..) = &a.action {
                return fail(p, "virtual tables may not be altered".into());
            }
            if let ast::AlterAction::RenameTable(z_name) = &a.action
                && find_table_obj_in(p, 0, z_name).is_some()
            {
                return fail(
                    p,
                    format!("there is already another table or index with this name: {z_name}"),
                );
            }
            return fail(p, format!("table {} may not be altered", t.name));
        }
        let name = match &a.schema {
            Some(db) => format!("{db}.{}", a.table),
            None => a.table.clone(),
        };
        return fail(p, format!("no such table: {name}"));
    };
    let view = obj.obj_type == ObjectType::View;
    let virt = is_virtual_obj(&obj);
    Ok(Target {
        obj,
        i_db,
        z_db: String::from(p.db_name(i_db)),
        view,
        virt,
    })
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
        // A table's schema text is the CREATE TABLE SQLite stored (views
        // and virtual tables are rejected before this is called).
        _ => Err(super::internal_error("ALTER TABLE target definition")),
    }
}

/// The source text of the column-name token of `ALTER TABLE … RENAME
/// [COLUMN] x` / `DROP [COLUMN] x` (`%T` of `pOld` / `pName`) and its
/// offset (`%T` records it as the error offset).
fn action_token(p: &Parse, kw: &str) -> Option<(String, usize)> {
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
    toks.get(i).map(|t| {
        (
            String::from(&z[t.start..t.end]),
            super::ddl::z_sql_at(p, t.start),
        )
    })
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
    let dbs: &[i32] = if i_db != 1 { &[i_db, 1] } else { &[1] };
    for &db in dbs {
        p.v.add_op4(OP_ParseSchema, db, 0, 0, P4::NotUsed);
        p.v.change_p5(p5);
        p.may_abort();
    }
}

/// `sqlite3AlterRenameTable`.
fn sqlite3_alter_rename_table(p: &mut Parse, a: &ast::Alter, z_name: &str) -> Result<()> {
    let t = locate_target(p, a)?;
    let (i_db, z_db) = (t.i_db, t.z_db.clone());
    let z_db = z_db.as_str();
    if find_table_obj_in(p, i_db, z_name).is_some() || find_index_obj_in(p, i_db, z_name).is_some()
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
            Some(tab) => {
                let tab = Rc::clone(tab);
                super::vtab::sqlite3_vtab_call_connect(p, &tab)?;
                tab.vtab.clone().filter(|v| v.module.has_rename())
            }
            // Not connected: sqlite3ViewGetColumnNames fails with the
            // module's error (`no such module: %s`, the constructor's).
            None => {
                return Err(super::vtab::unconnected_vtab_error(p, i_db, &t.obj.name)
                    .unwrap_or_else(|| super::internal_error("RENAME of a virtual table")));
            }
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
    if find_table_obj_in(p, i_db, "sqlite_sequence").is_some() {
        super::ddl::sqlite3_nested_parse(
            p,
            &format!(
                "UPDATE \"{}\".sqlite_sequence set name = {qname} WHERE name = {qtab}",
                quote_w(z_db)
            ),
        )?;
    }
    // The views and triggers of TEMP, unless the table is TEMP's.
    if i_db != 1 {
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
    }
    if let Some(vt) = p_vtab {
        let i = p.alloc_mem();
        p.v.load_string(i, z_name);
        p.v.add_op4(OP_VRename, i, 0, 0, crate::vm::vdbe::P4::Vtab(vt));
    }
    rename_reload_schema(p, i_db, INITFLAG_ALTER_RENAME);
    rename_test_schema(p, z_db, i_db == 1, "after rename", 0)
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
    let (i_schema, z_db) = (t.i_db, t.z_db.clone());
    let z_db = z_db.as_str();
    if !auth_alter(p, z_db, &t.obj.name, None)? {
        return Ok(());
    }
    let ct = target_create(&t)?;
    let Some(i_col) = ct
        .columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(z_old))
    else {
        let (tok, ofs) =
            action_token(p, "rename").unwrap_or_else(|| (String::from(z_old), usize::MAX));
        let msg = format!("no such column: \"{tok}\"");
        p.error_msg(msg.clone());
        return Err(Error::ErrorAt(msg, ofs));
    };
    rename_test_schema(p, z_db, i_schema == 1, "", 0)?;
    rename_fix_quotes(p, z_db, i_schema == 1)?;
    p.may_abort();
    let has_rowid = !ct.without_rowid;
    is_rowid_alias(p, has_rowid, z_old, "rename from")?;
    is_rowid_alias(p, has_rowid, z_new, "rename to")?;
    // bQuote: the new name was written quoted (`sqlite3Isquote` is the
    // ctype bit 0x80, which the nested `%d` prints as 128).
    let b_quote = {
        let z = super::ddl::z_sql(p)?;
        // The text of the statement being compiled: it tokenizes.
        let toks = tokenize(z).map_err(|_| super::internal_error("ALTER text"))?;
        let last = toks
            .iter()
            .rev()
            .find(|t| t.token != Token::Semicolon)
            .ok_or_else(|| super::internal_error("ALTER text"))?;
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
    if i_schema != 1 {
        super::ddl::sqlite3_nested_parse(
            p,
            &format!(
                "UPDATE temp.sqlite_master SET \
                 sql = sqlite_rename_column(sql, type, name, {qdb}, {qtab}, {i_col}, {qnew}, {bq}, 1) \
                 WHERE type IN ('trigger', 'view')",
                bq = if b_quote { 128 } else { 0 },
            ),
        )?;
    }
    rename_reload_schema(p, i_schema, INITFLAG_ALTER_RENAME);
    rename_test_schema(p, z_db, i_schema == 1, "after rename", 1)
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
        let (tok, ofs) =
            action_token(p, "drop").unwrap_or_else(|| (String::from(z_col), usize::MAX));
        let msg = format!("no such column: \"{tok}\"");
        p.error_msg(msg.clone());
        return Err(Error::ErrorAt(msg, ofs));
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
    let (i_db, z_db) = (t.i_db, t.z_db.clone());
    let z_db = z_db.as_str();
    let tab = p
        .db_schema(i_db)
        .find_table(&t.obj.name)
        .cloned()
        // Every table SQLite can load builds (start_table).
        .ok_or_else(|| super::internal_error("DROP COLUMN of an unmodelled table"))?;
    if !auth_alter(p, z_db, &t.obj.name, Some(z_col))? {
        return Ok(());
    }
    rename_test_schema(p, z_db, i_db == 1, "", 0)?;
    rename_fix_quotes(p, z_db, i_db == 1)?;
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
    rename_test_schema(p, z_db, i_db == 1, "after drop column", 1)?;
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
            // A WITHOUT ROWID table always has its PRIMARY KEY index.
            .ok_or_else(|| super::internal_error("WITHOUT ROWID table without PK"))?;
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
/// name to the statement's `;` (or its end), without the trailing spaces,
/// `;` and comments other than properly terminated `/* … */` ones.
fn column_def_text(z: &str) -> Option<&str> {
    let toks = tokenize(z).ok()?;
    let word = |i: usize, w: &str| {
        toks.get(i)
            .is_some_and(|t| z[t.start..t.end].eq_ignore_ascii_case(w))
    };
    // ADD kwcolumn_opt nm: the parser shifts COLUMNKW when a name follows.
    let mut i = (0..toks.len()).find(|&i| word(i, "add"))? + 1;
    if word(i, "column") && toks.get(i + 1).is_some_and(|t| t.token != Token::Semicolon) {
        i += 1;
    }
    let start = toks.get(i)?.start;
    // The last token of the definition, before the `;` ending it.
    let last = toks[i..]
        .iter()
        .take_while(|t| t.token != Token::Semicolon)
        .last()?
        .end;
    Some(&z[start..rtrim_fragment_end(z, last)])
}

/// The end of a fragment whose last token ends at `last`, as
/// `alterRtrimFragment` trims the text up to the statement's `;`: the C
/// comments that follow it are kept; the spaces, `--` comments and an
/// unterminated `/*` are dropped.
fn rtrim_fragment_end(z: &str, last: usize) -> usize {
    let b = z.as_bytes();
    let (mut k, mut end) = (last, last);
    while k < b.len() {
        match b[k] {
            b';' => break,
            c if c.is_ascii_whitespace() => k += 1,
            b'/' if b.get(k + 1) == Some(&b'*') => match z[k + 2..].find("*/") {
                Some(n) => {
                    k += n + 4;
                    end = k;
                }
                None => break,
            },
            b'-' if b.get(k + 1) == Some(&b'-') => match z[k..].find('\n') {
                Some(n) => k += n + 1,
                None => break,
            },
            _ => break,
        }
    }
    end
}

/// `sqlite3ValueFromExpr` (without a function context) of a column's
/// `DEFAULT`: `Some(true)` for NULL, `Some(false)` for a non-NULL value,
/// `None` for an expression it cannot evaluate (a non-constant default to
/// `ALTER TABLE … ADD COLUMN`).
fn default_value_is_null(e: &ast::Expr) -> Option<bool> {
    match e {
        ast::Expr::Literal(ast::Literal::Null, _) => Some(true),
        ast::Expr::Literal(_, _) => Some(false),
        ast::Expr::Paren(x)
        | ast::Expr::Collate { expr: x, .. }
        | ast::Expr::Cast { expr: x, .. } => default_value_is_null(x),
        ast::Expr::Unary {
            op: ast::UnaryOp::Negate | ast::UnaryOp::Identity,
            expr,
        } => default_value_is_null(expr),
        _ => None,
    }
}

/// `ALTER TABLE … ADD [COLUMN] …` (`sqlite3AlterBeginAddColumn`, the parse
/// actions of the column definition on a copy of the table, and
/// `sqlite3AlterFinishAddColumn`).
/// The error the reload of the table rewritten by `ADD COLUMN` meets when
/// it resolves the new column's CHECK constraints (see the caller).
fn add_column_check_error(
    p: &mut Parse,
    new: &crate::vm::schema::Table,
    z_tab: &str,
    col: &ast::ColumnDef,
) -> Result<Option<String>> {
    let checks: alloc::vec::Vec<&ast::Expr> = col
        .constraints
        .iter()
        .filter_map(|k| match k {
            ast::ColumnConstraint::Check(e, _) => Some(e),
            _ => None,
        })
        .collect();
    if checks.is_empty() {
        return Ok(None);
    }
    let mut tab = new.clone();
    tab.name = String::from(z_tab);
    let tab = Rc::new(tab);
    // The schema reload runs with the authorizer off (db->init.busy).
    let x_auth = p.auth.x_auth.take();
    let (saved_msg, saved_ofs) = (p.z_err_msg.take(), p.err_offset);
    let mut err = None;
    for e in checks {
        if let Err(e) = super::ddl::resolve_self_reference(p, &tab, e, super::resolve::NC_IsCheck) {
            err = Some(p.z_err_msg.clone().unwrap_or_else(|| match e {
                Error::Error(m) | Error::ErrorAt(m, _) => m,
                other => other.to_string(),
            }));
            break;
        }
    }
    p.auth.x_auth = x_auth;
    p.z_err_msg = saved_msg;
    p.err_offset = saved_ofs;
    Ok(err.map(|m| {
        let unknown = m.strip_prefix("no such function: ").filter(|z| {
            super::func::sqlite3_find_function(z, -2)
                .is_none_or(|d| d.func_flags & super::func::SQLITE_FUNC_INTERNAL == 0)
        });
        match unknown {
            Some(z) => format!("unknown function: {z}()"),
            None => format!("error in table {z_tab} after add column: {m}"),
        }
    }))
}

fn sqlite3_alter_add_column(p: &mut Parse, a: &ast::Alter, col: &ast::ColumnDef) -> Result<()> {
    // The table's stored CREATE TABLE (normalized by sqlite3EndTable:
    // `CREATE TABLE name(...)`, never AS SELECT) always takes apart; so does
    // the text of the statement being compiled.
    let unsupported = || super::internal_error("ADD COLUMN of an unexpected schema text");
    // sqlite3AlterBeginAddColumn: sqlite3LocateTableItem, not a virtual
    // table, not a view, isAlterableTable.
    let t = locate_target(p, a)?;
    let (i_db, z_db) = (t.i_db, t.z_db.clone());
    let z_db = z_db.as_str();
    if t.virt {
        return fail(p, "virtual tables may not be altered".into());
    }
    if t.view {
        return fail(p, "Cannot add a column to a view".into());
    }
    is_alterable_table(p, &t.obj.name)?;
    let obj = t.obj;
    let sql = obj.sql.as_deref().ok_or_else(unsupported)?;
    let Ok(Statement::CreateTable(ct)) = crate::sql::parse_one(sql) else {
        return Err(unsupported());
    };
    // The parse error past the column's type, once sqlite3AlterBeginAddColumn
    // and sqlite3AddColumn's duplicate check passed.
    if let Some((m, o)) = &a.deferred_error {
        if ct
            .columns
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(&col.name))
        {
            return fail(p, format!("duplicate column name: {}", col.name));
        }
        return Err(match o {
            Some(o) => Error::ParseAt(m.clone(), *o),
            None => Error::Parse(m.clone()),
        });
    }
    if ct.as_select.is_some() {
        return Err(unsupported());
    }
    let add_col_offset = add_col_offset(sql).ok_or_else(unsupported)?;
    p.may_abort();
    // The parse actions of the new column on `pNew`, a copy of the table's
    // columns named "sqlite_altertab_<name>" (no constraints, indexes or
    // keys of its own).
    let copy = ast::CreateTable {
        if_not_exists: false,
        name: format!("sqlite_altertab_{}", obj.name),
        schema: None,
        columns: ct
            .columns
            .iter()
            .map(|c| ast::ColumnDef {
                name: c.name.clone(),
                type_name: c.type_name.clone(),
                constraints: alloc::vec::Vec::new(),
                custom_type: c.custom_type,
            })
            .chain(core::iter::once(col.clone()))
            .collect(),
        constraints: alloc::vec::Vec::new(),
        without_rowid: false,
        strict: false,
        bad_table_option: None,
        as_select: None,
        deferred_error: None,
        key_collations: alloc::vec::Vec::new(),
        table_action_error: None,
    };
    let max_col = usize::try_from(p.ddl.column_limit).unwrap_or(0);
    let built =
        crate::vm::schema::build_table(&copy, 0, &mut alloc::vec::Vec::new(), Some(&*p), max_col);
    let new = match built {
        Ok(t) => t,
        Err(crate::vm::schema::TableError::Parse(m) | crate::vm::schema::TableError::End(m)) => {
            return fail(p, m);
        }
        Err(crate::vm::schema::TableError::FkOneColumn(c, n)) => {
            let (raw, ofs) =
                super::ddl::references_token(super::ddl::z_sql(p)?, n).ok_or_else(unsupported)?;
            return Err(Error::ErrorAt(
                format!("foreign key on {c} should reference only one column of table {raw}"),
                super::ddl::z_sql_at(p, ofs),
            ));
        }
        Err(crate::vm::schema::TableError::Unmodelled) => return Err(unsupported()),
    };
    let p_col = new.a_col.last().ok_or_else(unsupported)?;
    // The new column's CHECK constraints are only resolved when the
    // rewritten CREATE TABLE is reloaded (renameReloadSchema), so an error
    // there surfaces at run time as "error in table %s after add column:
    // %s" (corruptSchema). A function that does not exist is not an error
    // while the schema loads (unless it is internal-use-only): the
    // quick_check scan raises "unknown function: %s()" when it codes the
    // constraint.
    let check_err = add_column_check_error(p, &new, &obj.name, col)?;
    // sqlite3AlterFinishAddColumn.
    if !auth_alter(p, z_db, &obj.name, None)? {
        return Ok(());
    }
    use crate::vm::schema::{COLFLAG_GENERATED, COLFLAG_PRIMKEY, COLFLAG_STORED};
    if p_col.col_flags & COLFLAG_PRIMKEY != 0 {
        return fail(p, "Cannot add a PRIMARY KEY column".into());
    }
    if !new.p_index.is_empty() {
        return fail(p, "Cannot add a UNIQUE column".into());
    }
    if !ct.without_rowid && crate::vm::codegen::is_rowid_name(&p_col.name) {
        return fail(p, format!("cannot add rowid alias: {}", p_col.name));
    }
    let is_gen = p_col.col_flags & COLFLAG_GENERATED != 0;
    // The type of the column in a STRICT table (`eCType`): ANY or a
    // datatype of its own.
    let std_type = p_col.std_type();
    let typed = std_type.is_some_and(|z| !z.eq_ignore_ascii_case("ANY"));
    // sqlite3ErrorIfNotEmpty: a nested `SELECT sqlite_fail(…)` over the
    // table's rows.
    let mut if_not_empty: alloc::vec::Vec<&str> = alloc::vec::Vec::new();
    let mut has_dflt = false;
    if !is_gen {
        if let Some(d) = &p_col.default {
            match default_value_is_null(d) {
                None => {
                    if_not_empty.push("Cannot add a column with non-constant default");
                    has_dflt = true;
                }
                Some(null) => has_dflt = !null,
            }
        }
        if p.trig.db_flags & crate::vm::codegen::trigger::SQLITE_ForeignKeys != 0
            && new.has_fkeys
            && has_dflt
        {
            if_not_empty.push("Cannot add a REFERENCES column with non-NULL default value");
        }
        if p_col.not_null != crate::vm::schema::OE_NONE && !has_dflt {
            if_not_empty.push("Cannot add a NOT NULL column with default value NULL");
        }
    } else if p_col.col_flags & COLFLAG_STORED != 0 {
        if_not_empty.push("cannot add a STORED column");
    }
    for z_err in if_not_empty {
        super::ddl::sqlite3_nested_parse(
            p,
            &format!(
                "SELECT sqlite_fail({}, 1) FROM \"{}\".\"{}\"",
                quote_q(Some(z_err)),
                quote_w(z_db),
                obj.name.replace('"', "\"\"")
            ),
        )?;
    }
    // Modify the CREATE TABLE statement (alterRtrimFragment of the column
    // definition).
    let z_col = column_def_text(super::ddl::z_sql(p)?).ok_or_else(unsupported)?;
    super::ddl::sqlite3_nested_parse(
        p,
        &format!(
            "UPDATE \"{wdb}\".sqlite_master SET sql = printf('%.{n}s, ',sql) || {col} || \
             substr(sql,1+length(printf('%.{n}s',sql))) WHERE type = 'table' AND name = {tab}",
            wdb = quote_w(z_db),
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
    // The reloaded CREATE TABLE of a STRICT table must still pass
    // sqlite3EndTable's datatype check (corruptSchema's "error in table %s
    // after add column: %s").
    if ct.strict {
        let bad = match p_col.z_type.as_deref() {
            Some(_) if p_col.std_type().is_some() => None,
            Some(z) => Some(format!(
                "unknown datatype for {}.{}: \"{z}\"",
                obj.name, p_col.name
            )),
            None => Some(format!("missing datatype for {}.{}", obj.name, p_col.name)),
        };
        if let Some(m) = bad {
            let msg = format!("error in table {} after add column: {m}", obj.name);
            super::ddl::sqlite3_nested_parse(
                p,
                &format!("SELECT sqlite_fail({}, 1)", quote_q(Some(&msg))),
            )?;
        }
    }
    if let Some(msg) = &check_err {
        super::ddl::sqlite3_nested_parse(
            p,
            &format!("SELECT sqlite_fail({}, 1)", quote_q(Some(msg))),
        )?;
    }
    rename_reload_schema(p, i_db, INITFLAG_ALTER_ADD);
    // Verify that the constraints are still satisfied: a scan of the whole
    // table for a CHECK, a NOT NULL generated column, or a typed generated
    // column of a STRICT table. The statements the nested programs prepare
    // at run time see the schema the OP_ParseSchema above reloaded.
    if !new.checks.is_empty()
        || (p_col.not_null != crate::vm::schema::OE_NONE && is_gen)
        || (ct.strict && is_gen && typed)
    {
        super::ddl::sqlite3_nested_parse(
            p,
            &format!(
                "SELECT CASE WHEN quick_check GLOB 'CHECK*' \
                 THEN sqlite_fail('CHECK constraint failed', 1) \
                 WHEN quick_check GLOB 'non-* value in*' \
                 THEN sqlite_fail('type mismatch on DEFAULT', 1) \
                 ELSE sqlite_fail('NOT NULL constraint failed', 1) END  \
                 FROM pragma_quick_check({},{}) WHERE quick_check GLOB 'CHECK*' \
                 OR quick_check GLOB 'NULL*' OR quick_check GLOB 'non-* value in*'",
                quote_q(Some(&obj.name)),
                quote_q(Some(z_db))
            ),
        )?;
    } else if has_dflt && ct.strict && typed {
        // azTypeof[eCType-1]
        let ty = match std_type.map(str::to_ascii_uppercase).as_deref() {
            Some("BLOB") => "blob",
            Some("INT" | "INTEGER") => "integer",
            Some("REAL") => "real",
            Some("TEXT") => "text",
            _ => "any",
        };
        super::ddl::sqlite3_nested_parse(
            p,
            &format!(
                "SELECT sqlite_fail('type mismatch on DEFAULT', 1) \
                 WHERE sqlite_check_type({}, {}, {}, {})",
                quote_q(Some(z_db)),
                quote_q(Some(&obj.name)),
                quote_q(Some(&p_col.name)),
                quote_q(Some(ty))
            ),
        )?;
    }
    Ok(())
}
