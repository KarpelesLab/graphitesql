//! Shadow-table plumbing for the VM's virtual-table modules.
//!
//! A module like R-Tree keeps its content in ordinary "shadow" tables
//! (`%_node`, `%_rowid`, …). In SQLite the module reaches them through
//! nested SQL (`sqlite3_exec` / prepared statements); here a module method
//! runs inside a VM opcode, so it does the same work on the b-trees
//! directly: the rows an `INSERT OR REPLACE … VALUES(?1, ?2)` or a
//! `DELETE … WHERE rowid = ?1` would write, and the `sqlite_schema` rows,
//! b-tree roots and schema-cookie changes a `CREATE TABLE`, `DROP TABLE`
//! or `ALTER TABLE … RENAME` would make. The connection reloads its
//! catalog from `sqlite_schema` once the statement ends.

use crate::btree::TableCursor;
use crate::error::{Error, Result};
use crate::format::header::TextEncoding;
use crate::format::record::{decode_record, encode_record};
use crate::pager::{PageSource, WritePager};
use crate::value::{Text, Value};
use alloc::string::String;
use alloc::vec::Vec;

/// `SQLITE_CORRUPT_VTAB` (no module message).
pub(crate) fn corrupt_vtab() -> Error {
    Error::CorruptCode(
        String::from("database disk image is malformed"),
        crate::error::SQLITE_CORRUPT_VTAB,
    )
}

/// A text value.
pub(crate) fn text(z: &str) -> Value {
    Value::Text(Text::from_bytes(z.as_bytes().to_vec()))
}

/// The text of a value (`None` unless TEXT).
fn value_str(v: &Value) -> Option<&str> {
    match v {
        Value::Text(t) => Some(t.as_str()),
        _ => None,
    }
}

/// `%w`: double the double quotes.
pub(crate) fn quote_w(z: &str) -> String {
    z.replace('"', "\"\"")
}

/// One `sqlite_schema` row: its rowid and the five columns.
pub(crate) struct MasterRow {
    pub rowid: i64,
    pub cols: Vec<Value>,
}

impl MasterRow {
    fn col_str(&self, i: usize) -> &str {
        self.cols.get(i).and_then(value_str).unwrap_or("")
    }
    /// `type`.
    pub fn typ(&self) -> &str {
        self.col_str(0)
    }
    /// `name`.
    pub fn name(&self) -> &str {
        self.col_str(1)
    }
    /// `tbl_name`.
    pub fn tbl_name(&self) -> &str {
        self.col_str(2)
    }
    /// `rootpage`.
    pub fn rootpage(&self) -> i64 {
        match self.cols.get(3) {
            Some(Value::Integer(i)) => *i,
            _ => 0,
        }
    }
}

/// Every row of `sqlite_schema` of the database `src`.
pub(crate) fn master_rows(src: &dyn PageSource) -> Result<Vec<MasterRow>> {
    let enc = src.header().text_encoding;
    let mut out = Vec::new();
    let mut c = TableCursor::new(src, 1);
    let mut ok = c.first()?;
    while ok {
        let rowid = c.rowid()?;
        let cols = decode_record(&c.payload()?, enc)?;
        out.push(MasterRow { rowid, cols });
        ok = c.next()?;
    }
    Ok(out)
}

/// The root page of table `z_name` (`sqlite3FindTable`, case-insensitive).
pub(crate) fn table_root(rows: &[MasterRow], z_name: &str) -> Option<u32> {
    rows.iter()
        .find(|r| r.typ() == "table" && r.name().eq_ignore_ascii_case(z_name))
        .map(|r| r.rootpage() as u32)
}

/// The row of table `root` whose rowid is `rowid`, decoded.
pub(crate) fn read_row(src: &dyn PageSource, root: u32, rowid: i64) -> Result<Option<Vec<Value>>> {
    let mut c = TableCursor::new(src, root);
    if !c.seek(rowid)? {
        return Ok(None);
    }
    Ok(Some(decode_record(
        &c.payload()?,
        src.header().text_encoding,
    )?))
}

/// The largest rowid of table `root` (0 when empty).
pub(crate) fn max_rowid(src: &dyn PageSource, root: u32) -> Result<i64> {
    let mut c = TableCursor::new(src, root);
    if c.last()? { c.rowid() } else { Ok(0) }
}

/// `OP_NewRowid`: the next rowid of `root`. Once the largest rowid is
/// taken, up to 100 random candidates are tried (a deterministic sequence
/// here: any unused rowid will do) before giving up with `SQLITE_FULL`.
pub(crate) fn new_rowid(src: &dyn PageSource, root: u32) -> Result<i64> {
    let m = max_rowid(src, root)?;
    if m != i64::MAX {
        return Ok(m + 1);
    }
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15 ^ u64::from(root);
    for _ in 0..100 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let v = ((x as i64) & (i64::MAX >> 1)) + 1;
        if read_row(src, root, v)?.is_none() {
            return Ok(v);
        }
    }
    Err(Error::Error(String::from("database or disk is full")))
}

/// The number of rows of table `root`.
pub(crate) fn count_rows(src: &dyn PageSource, root: u32) -> Result<i64> {
    let mut c = TableCursor::new(src, root);
    let mut n = 0;
    let mut ok = c.first()?;
    while ok {
        n += 1;
        ok = c.next()?;
    }
    Ok(n)
}

/// The record of `cols` in the database text encoding `enc`: the module's
/// (UTF-8) text is translated, as `OP_MakeRecord` does in a UTF-16
/// database (`sqlite3VdbeChangeEncoding`).
pub(crate) fn encode_record_in(cols: &[Value], enc: TextEncoding) -> Vec<u8> {
    let to = match enc {
        TextEncoding::Utf8 => return encode_record(cols),
        TextEncoding::Utf16Le => 2,
        TextEncoding::Utf16Be => 3,
    };
    let cols: Vec<Value> = cols
        .iter()
        .map(|c| match c {
            Value::Text(t) => {
                let mut z = Vec::with_capacity(t.as_bytes().len() * 2);
                crate::vm::vdbe::mem::sqlite3_vdbe_mem_translate(t.as_bytes(), 1, to, &mut z);
                Value::Text(Text::from_bytes(z))
            }
            other => other.clone(),
        })
        .collect();
    encode_record(&cols)
}

/// Insert (or replace) row `rowid` of table `root`.
pub(crate) fn write_row(wp: &mut WritePager, root: u32, rowid: i64, cols: &[Value]) -> Result<()> {
    let rec = encode_record_in(cols, wp.header().text_encoding);
    crate::btree::insert_table(wp, root, rowid, &rec)
}

/// Delete row `rowid` of table `root`, if present.
pub(crate) fn delete_row(wp: &mut WritePager, root: u32, rowid: i64) -> Result<()> {
    crate::btree::delete_table(wp, root, rowid).map(|_| ())
}

/// `sqlite3ChangeCookie` as the nested statement runs it.
fn bump_cookie(wp: &mut WritePager) {
    let h = wp.header_mut();
    h.schema_cookie = h.schema_cookie.wrapping_add(1);
}

/// A nested `CREATE TABLE "z_name"(…)` whose stored text is `z_sql`:
/// allocate the root, append the `sqlite_schema` row, bump the cookie.
/// Returns the root page.
pub(crate) fn create_table(wp: &mut WritePager, z_name: &str, z_sql: &str) -> Result<u32> {
    {
        let rows = master_rows(&*wp)?;
        if rows
            .iter()
            .any(|r| r.typ() != "trigger" && r.name().eq_ignore_ascii_case(z_name))
        {
            return Err(Error::Error(alloc::format!(
                "table \"{z_name}\" already exists"
            )));
        }
    }
    let root = crate::btree::create_table_root(wp)?;
    let rowid = new_rowid(&*wp, 1)?;
    write_row(
        wp,
        1,
        rowid,
        &[
            text("table"),
            text(z_name),
            text(z_name),
            Value::Integer(i64::from(root)),
            text(z_sql),
        ],
    )?;
    bump_cookie(wp);
    Ok(root)
}

/// A nested `DROP TABLE z_name` (`sqlite3DropTable` of a plain table with
/// no index): the statistics rows, the `sqlite_schema` rows, the b-tree
/// (relocating the largest root on an auto-vacuum database) and the cookie.
pub(crate) fn drop_table(wp: &mut WritePager, z_name: &str) -> Result<()> {
    let rows = master_rows(&*wp)?;
    let Some(root) = table_root(&rows, z_name) else {
        return Err(Error::Error(alloc::format!("no such table: {z_name}")));
    };
    // sqlite3ClearStatTables: DELETE FROM sqlite_statN WHERE tbl=%Q.
    let enc = wp.header().text_encoding;
    for stat in [
        "sqlite_stat1",
        "sqlite_stat2",
        "sqlite_stat3",
        "sqlite_stat4",
    ] {
        let Some(sroot) = table_root(&rows, stat) else {
            continue;
        };
        let mut del = Vec::new();
        {
            let mut c = TableCursor::new(&*wp, sroot);
            let mut ok = c.first()?;
            while ok {
                let cols = decode_record(&c.payload()?, enc)?;
                if cols.first().and_then(value_str) == Some(z_name) {
                    del.push(c.rowid()?);
                }
                ok = c.next()?;
            }
        }
        for r in del {
            delete_row(wp, sroot, r)?;
        }
    }
    // DELETE FROM sqlite_schema WHERE tbl_name=%Q and type!='trigger'.
    for r in &rows {
        if r.tbl_name().eq_ignore_ascii_case(z_name) && r.typ() != "trigger" {
            delete_row(wp, 1, r.rowid)?;
        }
    }
    // destroyRootPage.
    if wp.header().largest_root_page != 0 {
        let moved = crate::vm::vdbe::exec_ddl::btree_drop_table_autovacuum(wp, root)?;
        if moved != 0 {
            // UPDATE sqlite_schema SET rootpage=%d WHERE #%d AND rootpage=%d
            for r in master_rows(&*wp)? {
                if r.rootpage() == moved {
                    let mut cols = r.cols.clone();
                    cols[3] = Value::Integer(i64::from(root));
                    write_row(wp, 1, r.rowid, &cols)?;
                }
            }
        }
    } else {
        crate::btree::index_writer::free_tree(wp, root)?;
    }
    bump_cookie(wp);
    Ok(())
}

/// A nested `ALTER TABLE z_old RENAME TO "z_new"` of a shadow table whose
/// text is `CREATE TABLE "z_old"(…)`: the new name (quoted) replaces the
/// old in the text, and `name` / `tbl_name` follow.
pub(crate) fn rename_table(wp: &mut WritePager, z_old: &str, z_new: &str) -> Result<()> {
    let rows = master_rows(&*wp)?;
    if rows
        .iter()
        .any(|r| r.typ() != "trigger" && r.name().eq_ignore_ascii_case(z_new))
    {
        return Err(Error::Error(alloc::format!(
            "there is already another table or index with this name: {z_new}"
        )));
    }
    let Some(row) = rows
        .iter()
        .find(|r| r.typ() == "table" && r.name().eq_ignore_ascii_case(z_old))
    else {
        return Err(Error::Error(alloc::format!("no such table: {z_old}")));
    };
    let sql = row.cols.get(4).and_then(value_str).unwrap_or("");
    let new_sql = rename_in_create(sql, z_new)
        .ok_or_else(|| Error::Corrupt(String::from("malformed database schema (ALTER TABLE)")))?;
    let mut cols = row.cols.clone();
    cols[1] = text(z_new);
    cols[2] = text(z_new);
    cols[4] = text(&new_sql);
    write_row(wp, 1, row.rowid, &cols)?;
    // Indexes and triggers of the table follow it (tbl_name).
    for r in &rows {
        if r.rowid != row.rowid && r.tbl_name().eq_ignore_ascii_case(z_old) {
            let mut cols = r.cols.clone();
            cols[2] = text(z_new);
            write_row(wp, 1, r.rowid, &cols)?;
        }
    }
    bump_cookie(wp);
    Ok(())
}

/// `CREATE TABLE <name>(…)` with `<name>` replaced by `"z_new"`.
fn rename_in_create(sql: &str, z_new: &str) -> Option<String> {
    let head = "CREATE TABLE ";
    if sql.len() < head.len() || !sql[..head.len()].eq_ignore_ascii_case(head) {
        return None;
    }
    let rest = &sql[head.len()..];
    let n = token_len(rest);
    if n == 0 {
        return None;
    }
    Some(alloc::format!(
        "{}\"{}\"{}",
        &sql[..head.len()],
        quote_w(z_new),
        &rest[n..]
    ))
}

/// `sqlite3GetToken` for the tokens a column or table name can start with:
/// the length of the leading token of `z`.
pub(crate) fn token_len(z: &str) -> usize {
    let b = z.as_bytes();
    let Some(&c) = b.first() else {
        return 0;
    };
    match c {
        b'"' | b'\'' | b'`' => {
            let mut i = 1;
            while i < b.len() {
                if b[i] == c {
                    if b.get(i + 1) == Some(&c) {
                        i += 2;
                        continue;
                    }
                    return i + 1;
                }
                i += 1;
            }
            i
        }
        b'[' => b.iter().position(|&x| x == b']').map_or(b.len(), |p| p + 1),
        _ if is_id_char(c) && !c.is_ascii_digit() => {
            b.iter().take_while(|&&x| is_id_char(x)).count()
        }
        _ if c.is_ascii_digit() => b
            .iter()
            .take_while(|&&x| x.is_ascii_alphanumeric() || x == b'.')
            .count(),
        b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' => {
            b.iter().take_while(|x| x.is_ascii_whitespace()).count()
        }
        _ => 1,
    }
}

/// `sqlite3IsIdChar`.
fn is_id_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}
