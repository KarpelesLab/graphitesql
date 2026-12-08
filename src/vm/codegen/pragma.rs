//! `PRAGMA` (pragma.c `sqlite3Pragma`).
//!
//! Ported so far: the database-header pragmas (`PragTyp_HEADER_VALUE`:
//! `application_id`, `data_version`, `freelist_count`, `schema_version`,
//! `user_version`). Every other pragma returns `Unsupported`, which keeps it
//! on the legacy engine.

use super::Parse;
use crate::error::{Error, Result};
use crate::sql::ast::{self, Expr, Literal, UnaryOp};
use crate::vm::opcodes::*;

/// `PragFlg_ReadOnly`.
const PRAGFLG_READONLY: u8 = 0x08;

/// The `PragTyp_HEADER_VALUE` rows of `aPragmaName`: name, flags, `iArg`
/// (the `BTREE_*` header field).
const HEADER_PRAGMAS: &[(&str, u8, i32)] = &[
    ("application_id", 0, 8),
    ("data_version", PRAGFLG_READONLY, 15),
    ("freelist_count", PRAGFLG_READONLY, 0),
    ("schema_version", 0, 1),
    ("user_version", 0, 6),
];

/// `sqlite3Atoi` of the pragma value, for the shapes this port accepts: an
/// integer literal, optionally negated, within `i32`.
fn pragma_int(e: &Expr) -> Option<i32> {
    match e {
        Expr::Literal(Literal::Integer(n)) => i32::try_from(*n).ok(),
        Expr::Unary {
            op: UnaryOp::Negate,
            expr,
        } => match &**expr {
            Expr::Literal(Literal::Integer(n)) => i32::try_from(-*n).ok(),
            _ => None,
        },
        _ => None,
    }
}

/// `sqlite3Pragma`.
pub fn sqlite3_pragma(p: &mut Parse, pr: &ast::Pragma) -> Result<()> {
    let unsupported = || Error::Unsupported("vm: PRAGMA not ported");
    // sqlite3TwoPartName: only `main` is modelled.
    if pr
        .schema
        .as_deref()
        .is_some_and(|s| !s.eq_ignore_ascii_case("main"))
    {
        return Err(unsupported());
    }
    let i_db = 0;
    if pr.name.eq_ignore_ascii_case("table_info") || pr.name.eq_ignore_ascii_case("table_xinfo") {
        let xinfo = pr.name.eq_ignore_ascii_case("table_xinfo");
        return pragma_table_info(p, pr, xinfo);
    }
    let &(z_name, flags, i_cookie) = HEADER_PRAGMAS
        .iter()
        .find(|(n, _, _)| n.eq_ignore_ascii_case(&pr.name))
        .ok_or_else(unsupported)?;
    // sqlite3VdbeRunOnlyOnce
    p.v.add_op2(OP_Expire, 1, 1);
    p.n_mem = 2;
    // case PragTyp_HEADER_VALUE (sqlite3VdbeUsesBtree only marks the btree).
    match &pr.value {
        Some(v) if flags & PRAGFLG_READONLY == 0 => {
            // Writing schema_version also changes how the connection
            // reloads its catalog: left to the legacy engine.
            if i_cookie == 1 {
                return Err(unsupported());
            }
            let n = pragma_int(v).ok_or_else(unsupported)?;
            p.v.add_op2(OP_Transaction, i_db, 1);
            p.v.add_op3(OP_SetCookie, i_db, i_cookie, n);
            p.v.change_p5(1);
        }
        // A value on a read-only header pragma is ignored by SQLite but
        // still parsed; keep the odd shape on the legacy engine.
        Some(_) => return Err(unsupported()),
        None => {
            // setPragmaResultColumnNames: the pragma's canonical name.
            p.v.a_col_name = alloc::vec![alloc::string::String::from(z_name)];
            p.v.add_op2(OP_Transaction, i_db, 0);
            p.v.add_op3(OP_ReadCookie, i_db, 1, i_cookie);
            p.v.add_op2(OP_ResultRow, 1, 1);
            // sqlite3VdbeReusable
            p.v.change_opcode(1, OP_Noop);
        }
    }
    Ok(())
}

/// `sqlite3NameFromToken` of the pragma value, for an identifier or a
/// string.
fn pragma_name_arg(e: &Expr) -> Option<&str> {
    match e {
        Expr::Column {
            schema: None,
            table: None,
            column,
            ..
        } => Some(column),
        Expr::Literal(Literal::Str(s)) => Some(s),
        _ => None,
    }
}

/// One value of `sqlite3VdbeMultiLoad`: `OP_Integer`, or `OP_String8` /
/// `OP_Null`.
enum Load<'a> {
    I(i32),
    S(Option<&'a str>),
}

/// `sqlite3VdbeMultiLoad(v, iDest, …)` + the trailing `OP_ResultRow`.
fn multi_load(p: &mut Parse, i_dest: i32, vals: &[Load]) {
    for (i, v) in vals.iter().enumerate() {
        let reg = i_dest + i as i32;
        match v {
            Load::I(n) => {
                p.v.add_op2(OP_Integer, *n, reg);
            }
            Load::S(Some(z)) => {
                p.v.add_op4_str(OP_String8, 0, reg, 0, z);
            }
            Load::S(None) => {
                p.v.add_op2(OP_Null, 0, reg);
            }
        }
    }
    p.v.add_op2(OP_ResultRow, i_dest, vals.len() as i32);
}

/// `case PragTyp_TABLE_INFO` (`table_info`, and `table_xinfo` when
/// `xinfo`).
fn pragma_table_info(p: &mut Parse, pr: &ast::Pragma, xinfo: bool) -> Result<()> {
    use crate::vm::schema::{COLFLAG_GENERATED, COLFLAG_HIDDEN, COLFLAG_PRIMKEY, OE_NONE};
    let unsupported = || Error::Unsupported("vm: PRAGMA table_info shape not ported");
    // The arguments and the tables this port models; everything else
    // (views, virtual tables, generated / hidden columns) is the legacy
    // engine's.
    let Some(v) = &pr.value else {
        return Err(unsupported());
    };
    let z_right = pragma_name_arg(v).ok_or_else(unsupported)?;
    let tab = match p.schema.find_table(z_right) {
        Some(t) => Some(alloc::rc::Rc::clone(t)),
        None if p.schema.has_unported(z_right)
            || z_right.len() >= 7 && z_right[..7].eq_ignore_ascii_case("sqlite_") =>
        {
            return Err(unsupported());
        }
        None => None,
    };
    if tab.as_ref().is_some_and(|t| {
        t.a_col
            .iter()
            .any(|c| c.col_flags & (COLFLAG_HIDDEN | COLFLAG_GENERATED) != 0)
    }) {
        return Err(unsupported());
    }
    // sqlite3VdbeRunOnlyOnce, pParse->nMem = 2, setPragmaResultColumnNames.
    p.v.add_op2(OP_Expire, 1, 1);
    p.n_mem = 2;
    let mut names = alloc::vec!["cid", "name", "type", "notnull", "dflt_value", "pk"];
    if xinfo {
        names.push("hidden");
    }
    p.v.a_col_name = names.into_iter().map(alloc::string::String::from).collect();
    // sqlite3CodeVerifyNamedSchema
    p.code_verify_schema(0);
    let Some(tab) = tab else {
        return Ok(());
    };
    let pk = tab.p_index.iter().find(|ix| ix.is_primary_key()).cloned();
    p.n_mem = 7;
    for (i, col) in tab.a_col.iter().enumerate() {
        let k = if col.col_flags & COLFLAG_PRIMKEY == 0 {
            0
        } else if let Some(pk) = &pk {
            let mut k = 1;
            while k <= tab.a_col.len() && pk.ai_column.get(k - 1).copied() != Some(i as i16) {
                k += 1;
            }
            k as i32
        } else {
            1
        };
        let mut vals = alloc::vec![
            Load::I(i as i32),
            Load::S(Some(&col.name)),
            Load::S(Some(column_type(col.z_type.as_deref()))),
            Load::I(i32::from(col.not_null != OE_NONE)),
            Load::S(col.default_text.as_deref()),
            Load::I(k),
        ];
        if xinfo {
            vals.push(Load::I(0));
        }
        multi_load(p, 1, &vals);
    }
    Ok(())
}

/// `sqlite3ColumnType(pCol, "")`: a declared type that is one of the
/// standard (STRICT) type names is kept in its canonical spelling.
fn column_type(z: Option<&str>) -> &str {
    const STD: [&str; 6] = ["ANY", "BLOB", "INT", "INTEGER", "REAL", "TEXT"];
    match z {
        None => "",
        Some(z) => STD
            .iter()
            .find(|s| s.eq_ignore_ascii_case(z))
            .copied()
            .unwrap_or(z),
    }
}
