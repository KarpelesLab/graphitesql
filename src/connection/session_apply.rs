//! Session-module helpers that read the database: `sessionTableInfo` and the
//! schema snapshot behind [`Changegroup::schema`](crate::Changegroup::schema).

// A port of C code that walks parallel arrays by index.
#![allow(clippy::needless_range_loop)]

use super::{Connection, Params};
use crate::error::Result;
use crate::session::TableSchema;
use crate::value::Value;
use alloc::string::String;
use alloc::vec::Vec;

/// `SESSIONS_ROWID`: the name of the implicit primary key of a table
/// without one.
pub(crate) const SESSIONS_ROWID: &str = "_rowid_";

/// `sessionTableInfo`'s outputs.
#[derive(Debug, Clone, Default)]
pub(crate) struct TableInfo {
    /// Column names (`_rowid_` first for an implicit-rowid table).
    pub(crate) cols: Vec<String>,
    /// Column default expressions (`dflt_value`).
    pub(crate) dflt: Vec<Option<String>>,
    /// `abPK`: 0, or the column's position in the primary key.
    pub(crate) abpk: Vec<u8>,
    /// The table has no primary key and its rowid stands in for one.
    pub(crate) rowid: bool,
}

/// SQL string literal quoting (`%Q` without the NULL case).
pub(crate) fn quote_lit(s: &str) -> String {
    alloc::format!("'{}'", s.replace('\'', "''"))
}

/// SQL identifier quoting (`"%w"`).
pub(crate) fn quote_ident(s: &str) -> String {
    alloc::format!("\"{}\"", s.replace('"', "\"\""))
}

impl Connection {
    /// `sessionTableInfo(db, zDb, zThis, …, pbRowid)`: the visible columns
    /// of `db.table`, their defaults and primary-key flags. With
    /// `rowid_ok`, a table without a primary key gets an implicit leading
    /// `_rowid_` key column. An unknown table has no columns.
    pub(crate) fn session_table_info(
        &self,
        db: &str,
        table: &str,
        rowid_ok: bool,
    ) -> Result<TableInfo> {
        let rows: Vec<Vec<Value>> = if table.eq_ignore_ascii_case("sqlite_stat1") {
            let exists = self.query_params(
                &alloc::format!(
                    "SELECT 1 FROM {}.sqlite_schema WHERE type='table' AND name='sqlite_stat1'",
                    quote_ident(db)
                ),
                &Params::default(),
            )?;
            if exists.rows.is_empty() {
                Vec::new()
            } else {
                let r = |cid: i64, name: &str, pk: i64| {
                    alloc::vec![
                        Value::Integer(cid),
                        Value::Text(name.into()),
                        Value::Text("".into()),
                        Value::Integer(0),
                        Value::Text("".into()),
                        Value::Integer(pk),
                        Value::Integer(0),
                    ]
                };
                alloc::vec![r(0, "tbl", 1), r(1, "idx", 2), r(2, "stat", 0)]
            }
        } else {
            self.query_params(
                &alloc::format!("PRAGMA {}.table_xinfo({})", quote_lit(db), quote_lit(table)),
                &Params::default(),
            )?
            .rows
        };
        let int = |v: &Value| match v {
            Value::Integer(i) => *i,
            _ => 0,
        };
        let mut info = TableInfo::default();
        let mut rowid = rowid_ok;
        let mut ndb = 0;
        for r in &rows {
            if int(&r[6]) == 0 {
                ndb += 1;
            }
            if int(&r[5]) != 0 {
                rowid = false;
            }
        }
        if ndb == 0 {
            rowid = false;
        }
        if rowid {
            info.cols.push(String::from(SESSIONS_ROWID));
            info.dflt.push(None);
            info.abpk.push(1);
        }
        for r in &rows {
            if int(&r[6]) != 0 {
                continue;
            }
            let Value::Text(name) = &r[1] else { break };
            info.cols.push(String::from(name.as_str()));
            info.dflt.push(match &r[4] {
                Value::Null => None,
                Value::Text(t) => Some(String::from(t.as_str())),
                v => Some(crate::func::ops::to_text(v)),
            });
            info.abpk.push(int(&r[5]) as u8);
        }
        info.rowid = rowid;
        Ok(info)
    }

    /// The column defaults of a table (`sessionPrepareDfltStmt`'s row).
    fn session_defaults(&self, info: &TableInfo) -> Result<Vec<Value>> {
        let exprs: Vec<&str> = info
            .dflt
            .iter()
            .map(|d| d.as_deref().unwrap_or("NULL"))
            .collect();
        let sql = alloc::format!("SELECT {}", exprs.join(", "));
        let res = self.query_params(&sql, &Params::default())?;
        Ok(res.rows.into_iter().next().unwrap_or_default())
    }

    /// Every table of database `db`, for
    /// [`Changegroup::schema`](crate::Changegroup::schema).
    pub(crate) fn session_schema_snapshot(&self, db: &str) -> Result<Vec<TableSchema>> {
        let names = self.query_params(
            &alloc::format!(
                "SELECT name FROM {}.sqlite_schema WHERE type='table'",
                quote_ident(db)
            ),
            &Params::default(),
        )?;
        let mut out = Vec::new();
        for row in names.rows {
            let Some(Value::Text(name)) = row.into_iter().next() else {
                continue;
            };
            let name = String::from(name.as_str());
            let info = self.session_table_info(db, &name, true)?;
            if info.cols.is_empty() {
                continue;
            }
            let defaults = self.session_defaults(&info);
            out.push(TableSchema {
                name,
                abpk: info.abpk,
                defaults,
            });
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// sqlite3changeset_apply and friends (`sessionChangesetApply`).
// ---------------------------------------------------------------------------

use crate::error::Error;
use crate::session::{
    CHANGESETAPPLY_FKNOACTION, CHANGESETAPPLY_IGNORENOOP, CHANGESETAPPLY_INVERT,
    CHANGESETAPPLY_NOSAVEPOINT, CHANGESETAPPLY_NOUPDATELOOP, ChangesetIter, ConflictAction,
    ConflictType,
};

/// The conflict handler, as the engine sees it.
pub(crate) type ConflictFn<'f> = dyn FnMut(ConflictType, &ChangesetIter<'_>) -> ConflictAction + 'f;

/// The table filter: by name (`xFilter`) or by change (`apply_v3`).
pub(crate) enum Filter<'f> {
    None,
    Table(&'f mut dyn FnMut(&str) -> bool),
    Change(&'f mut dyn FnMut(&ChangesetIter<'_>) -> bool),
}

const OP_INSERT: u8 = 18;
const OP_UPDATE: u8 = 23;
const OP_DELETE: u8 = 9;

/// `SessionApplyCtx`.
#[derive(Default)]
struct ApplyCtx {
    ncol: usize,
    cols: Vec<String>,
    abpk: Vec<u8>,
    stat1: bool,
    defer_constraints: bool,
    invert_constraints: bool,
    constraints: Vec<u8>,
    rebase: Vec<u8>,
    rebase_started: bool,
    rebase_on: bool,
    ignore_noop: bool,
    no_update_loop: bool,
    /// The current table's name (`zTab`).
    tab: String,
    sql_select: String,
    sql_insert: String,
    sql_delete: String,
}

/// `SQLITE_ABORT` from a conflict handler.
fn abort_err() -> Error {
    Error::Abort(String::from("query aborted"))
}

fn params(positional: Vec<Value>) -> Params {
    Params {
        positional,
        named: Vec::new(),
    }
}

/// Set positional parameter `n` (1-based), growing the list with NULLs.
fn bind(p: &mut Vec<Value>, n: usize, v: Value) {
    if p.len() < n {
        p.resize(n, Value::Null);
    }
    p[n - 1] = v;
}

impl ApplyCtx {
    fn is_pk(&self, i: usize) -> bool {
        self.abpk.get(i).copied().unwrap_or(0) != 0
    }

    /// `sessionSelectStmt` (with an error message pointer: no exact-key
    /// terms).
    fn build_select(&mut self) {
        let qt = quote_ident(&self.tab);
        let mut nooptest = String::from(", 1");
        let (cols, wheres);
        if self.stat1 {
            nooptest.push_str(" AND (?6 OR ?3 IS stat)");
            cols = String::from("tbl, ?2, stat");
            wheres = String::from("tbl IS ?1 AND idx IS (CASE WHEN ?2=X'' THEN NULL ELSE ?2 END)");
        } else {
            let mut c = Vec::new();
            let mut w = Vec::new();
            for i in 0..self.ncol {
                let qc = quote_ident(&self.cols[i]);
                c.push(qc.clone());
                if self.is_pk(i) {
                    w.push(alloc::format!("{qc} IS ?{}", i + 1));
                } else {
                    nooptest.push_str(&alloc::format!(
                        " AND (?{} OR ?{} IS {qt}.{qc})",
                        i + 1 + self.ncol,
                        i + 1
                    ));
                }
            }
            cols = c.join(", ");
            wheres = w.join(" AND ");
        }
        self.sql_select = alloc::format!(
            "SELECT {cols}{} FROM main.{qt} WHERE {wheres}",
            if self.ignore_noop { &nooptest[..] } else { "" }
        );
    }

    /// `sessionDeleteRow`, `sessionInsertRow` (or `sessionStat1Sql`).
    fn build_dml(&mut self) {
        let qt = quote_ident(&self.tab);
        if self.stat1 {
            self.sql_insert = String::from(
                "INSERT INTO main.sqlite_stat1 VALUES(?1, \
                 CASE WHEN length(?2)=0 AND typeof(?2)='blob' THEN NULL ELSE ?2 END, ?3)",
            );
            self.sql_delete = String::from(
                "DELETE FROM main.sqlite_stat1 WHERE tbl=?1 AND idx IS \
                 CASE WHEN length(?2)=0 AND typeof(?2)='blob' THEN NULL ELSE ?2 END \
                 AND (?4 OR stat IS ?3)",
            );
            return;
        }
        let mut pk = Vec::new();
        let mut other = Vec::new();
        for i in 0..self.ncol {
            let qc = quote_ident(&self.cols[i]);
            if self.is_pk(i) {
                pk.push(alloc::format!("{qc} = ?{}", i + 1));
            } else {
                other.push(alloc::format!("{qc} IS ?{}", i + 1));
            }
        }
        let mut sql = alloc::format!("DELETE FROM main.{qt} WHERE {}", pk.join(" AND "));
        if !other.is_empty() {
            sql.push_str(&alloc::format!(
                " AND (?{} OR {})",
                self.ncol + 1,
                other.join(" AND ")
            ));
        }
        self.sql_delete = sql;
        let cols: Vec<String> = self.cols[..self.ncol]
            .iter()
            .map(|c| quote_ident(c))
            .collect();
        let vars: Vec<String> = (1..=self.ncol).map(|i| alloc::format!("?{i}")).collect();
        self.sql_insert = alloc::format!(
            "INSERT INTO main.{qt}({}) VALUES({})",
            cols.join(", "),
            vars.join(", ")
        );
    }

    /// `sessionRebaseAdd`.
    fn rebase_add(&mut self, action: ConflictAction, it: &ChangesetIter<'_>) {
        if !self.rebase_on {
            return;
        }
        if !self.rebase_started {
            self.rebase.push(b'T');
            crate::session::append_varint(&mut self.rebase, self.ncol as u64);
            self.rebase.extend_from_slice(&self.abpk[..self.ncol]);
            self.rebase.extend_from_slice(it.tab_bytes());
            self.rebase.push(0);
            self.rebase_started = true;
        }
        let op = it.op;
        self.rebase.push(if op == OP_DELETE {
            OP_DELETE
        } else {
            OP_INSERT
        });
        self.rebase
            .push(u8::from(action == ConflictAction::Replace));
        for i in 0..self.ncol {
            let v = if op == OP_DELETE || (op == OP_UPDATE && self.is_pk(i)) {
                it.old_value(i)
            } else {
                it.new_value(i)
            };
            match v.ok().flatten() {
                Some(v) => crate::session::append_value(&mut self.rebase, &v),
                None => self.rebase.push(0),
            }
        }
    }
}

/// A value of the change, which must be defined (`sessionBindRow`).
fn need(v: Result<Option<Value>>) -> Result<Value> {
    v?.ok_or_else(crate::session::corrupt_err)
}

impl Connection {
    /// `sessionChangesetApply`: apply the changes `it` reads to `main`.
    pub(crate) fn session_apply(
        &mut self,
        mut it: ChangesetIter<'_>,
        mut filter: Filter<'_>,
        xconflict: &mut ConflictFn<'_>,
        rebase: bool,
        flags: i32,
    ) -> Result<Vec<u8>> {
        it.input.no_discard = true;
        let mut ap = ApplyCtx {
            rebase_on: rebase,
            invert_constraints: flags & CHANGESETAPPLY_INVERT != 0,
            ignore_noop: flags & CHANGESETAPPLY_IGNORENOOP != 0,
            no_update_loop: flags & CHANGESETAPPLY_NOUPDATELOOP != 0,
            ..ApplyCtx::default()
        };
        // SQLITE_CHANGESETAPPLY_FKNOACTION: foreign-key actions behave as
        // NO ACTION (`SQLITE_FkNoAction`) until the apply ends, so an
        // orphaned child is left in place and counted as a violation.
        let saved_fk_no_action = self.fk_no_action.get();
        if flags & CHANGESETAPPLY_FKNOACTION != 0 {
            self.fk_no_action.set(true);
        }
        let r = self.session_apply_inner(&mut it, &mut filter, xconflict, &mut ap, flags);
        self.fk_no_action.set(saved_fk_no_action);
        r
    }

    /// The body of [`session_apply`](Self::session_apply).
    fn session_apply_inner(
        &mut self,
        it: &mut ChangesetIter<'_>,
        filter: &mut Filter<'_>,
        xconflict: &mut ConflictFn<'_>,
        ap: &mut ApplyCtx,
        flags: i32,
    ) -> Result<Vec<u8>> {
        let nosavepoint = flags & CHANGESETAPPLY_NOSAVEPOINT != 0;
        let mut res: Result<()> = Ok(());
        if !nosavepoint {
            res = self.session_exec("SAVEPOINT changeset_apply");
        }
        if res.is_ok() {
            res = self.session_exec("PRAGMA defer_foreign_keys = 1");
        }
        let mut have_tab = false;
        let mut mismatch = false;
        while res.is_ok() {
            let mut b_new = false;
            match it.next_inner(false, &mut b_new) {
                Ok(crate::session::Step::Row(_)) => {}
                _ => break,
            }
            let ncol = it.ncol;
            if b_new {
                if have_tab
                    && let Err(e) = self.session_retry_constraints(it.patchset, ap, xconflict)
                {
                    res = Err(e);
                    break;
                }
                have_tab = true;
                ap.ncol = 0;
                ap.cols.clear();
                ap.abpk.clear();
                ap.stat1 = false;
                ap.defer_constraints = true;
                ap.rebase_started = false;
                ap.constraints.clear();
                let name = String::from_utf8_lossy(it.tab_bytes()).into_owned();
                mismatch = match filter {
                    Filter::Table(f) => !f(&name),
                    _ => false,
                };
                ap.tab = name;
                if !mismatch {
                    let info = match self.session_table_info("main", &ap.tab, true) {
                        Ok(i) => i,
                        Err(e) => {
                            res = Err(e);
                            break;
                        }
                    };
                    let nmin = info.abpk.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
                    let ntab = info.cols.len();
                    ap.cols = info.cols;
                    ap.abpk = info.abpk;
                    if ntab == 0 || ntab < ncol || ncol < nmin || ap.abpk[..ncol] != it.abpk[..ncol]
                    {
                        // "no such table" / "has N columns, expected M" /
                        // "primary key mismatch": logged and skipped.
                        mismatch = true;
                    } else {
                        ap.ncol = ncol;
                        ap.stat1 = ap.tab.eq_ignore_ascii_case("sqlite_stat1");
                        ap.build_select();
                        ap.build_dml();
                    }
                }
            }
            if mismatch {
                continue;
            }
            if let Filter::Change(f) = filter
                && !f(it)
            {
                continue;
            }
            res = self.session_apply_one_with_retry(it, ap, xconflict);
        }
        let patchset = it.patchset;
        if res.is_ok()
            && let Some(e) = it.rc.take()
        {
            res = Err(e);
        }
        if res.is_ok() && have_tab {
            res = self.session_retry_constraints(patchset, ap, xconflict);
        }
        if res.is_ok() {
            // `sqlite3_db_status(SQLITE_DBSTATUS_DEFERRED_FKS)`.
            let nfk = i32::from(self.fk_pending());
            if nfk != 0 {
                let view = ChangesetIter::fk_view(nfk);
                if xconflict(ConflictType::ForeignKey, &view) != ConflictAction::Omit {
                    res = Err(Error::Constraint(String::from(
                        "FOREIGN KEY constraint failed",
                    )));
                }
            }
        }
        let r2 = self.session_exec("PRAGMA defer_foreign_keys = 0");
        if res.is_ok() {
            res = r2;
        }
        if !nosavepoint {
            if res.is_ok() {
                res = self.session_exec("RELEASE changeset_apply");
            }
            if res.is_err() {
                let _ = self.session_exec("ROLLBACK TO changeset_apply");
                let _ = self.session_exec("RELEASE changeset_apply");
            }
        }
        res?;
        Ok(if patchset {
            Vec::new()
        } else {
            core::mem::take(&mut ap.rebase)
        })
    }

    fn session_exec(&mut self, sql: &str) -> Result<()> {
        self.execute_params(sql, &Params::default()).map(drop)
    }

    /// `sessionApplyOneWithRetry`.
    fn session_apply_one_with_retry(
        &mut self,
        it: &mut ChangesetIter<'_>,
        ap: &mut ApplyCtx,
        xc: &mut ConflictFn<'_>,
    ) -> Result<()> {
        let mut replace = false;
        let mut retry = false;
        self.session_apply_one_op(it, ap, xc, Some(&mut replace), Some(&mut retry))?;
        if retry {
            return self.session_apply_one_op(it, ap, xc, None, None);
        }
        if replace {
            self.session_exec("SAVEPOINT replace_op")?;
            let mut r = (|| {
                let mut p = Vec::new();
                for i in 0..ap.ncol {
                    if ap.is_pk(i) {
                        bind(&mut p, i + 1, need(it.new_value(i))?);
                    }
                }
                bind(&mut p, ap.ncol + 1, Value::Integer(1));
                self.session_run_dml(&ap.sql_delete, p)?;
                self.session_apply_one_op(it, ap, xc, None, None)
            })();
            if r.is_err() {
                let _ = self.session_exec("ROLLBACK TO replace_op");
            }
            let r2 = self.session_exec("RELEASE replace_op");
            if r.is_ok() {
                r = r2;
            }
            return r;
        }
        Ok(())
    }

    /// Run an apply statement with its parameters, trimming the list to
    /// the highest parameter the statement uses.
    fn session_run_dml(&mut self, sql: &str, p: Vec<Value>) -> Result<usize> {
        self.execute_params(sql, &params(p))
    }

    /// `sessionApplyOneOp`.
    fn session_apply_one_op(
        &mut self,
        it: &mut ChangesetIter<'_>,
        ap: &mut ApplyCtx,
        xc: &mut ConflictFn<'_>,
        pb_replace: Option<&mut bool>,
        pb_retry: Option<&mut bool>,
    ) -> Result<()> {
        let ncol = ap.ncol;
        match it.op {
            OP_DELETE => {
                let pk_only = it.patchset;
                let mut p = Vec::new();
                for i in 0..ncol {
                    if !pk_only || ap.is_pk(i) {
                        bind(&mut p, i + 1, need(it.old_value(i))?);
                    }
                }
                let npk = (0..ncol).filter(|i| ap.is_pk(*i)).count();
                let has_flag = if ap.stat1 { true } else { npk < ncol };
                if has_flag {
                    let flag = pb_retry.is_none() || pk_only;
                    bind(&mut p, ncol + 1, Value::Integer(i64::from(flag)));
                }
                if ap.stat1 && p.len() < 4 {
                    p.resize(4, Value::Null);
                }
                match self.session_run_dml(&ap.sql_delete.clone(), p) {
                    Ok(0) => self.session_conflict(ConflictType::Data, ap, it, xc, pb_retry),
                    Ok(_) => Ok(()),
                    Err(e) if e.is_constraint() => {
                        self.session_conflict(ConflictType::Conflict, ap, it, xc, None)
                    }
                    Err(e) => Err(e),
                }
            }
            OP_UPDATE => {
                let bpatch = pb_retry.is_none() || it.patchset;
                let mut sets = Vec::new();
                let mut wheres = Vec::new();
                let mut p = Vec::new();
                let mut any = false;
                for i in 0..ncol {
                    if it.new_value(i)?.is_some() {
                        any = true;
                    }
                }
                if !any {
                    return Err(crate::session::corrupt_err());
                }
                for i in 0..ncol {
                    let old = it.old_value(i)?;
                    let new = it.new_value(i)?;
                    if !ap.is_pk(i) && new.is_some() {
                        sets.push(alloc::format!(
                            "{} = ?{}",
                            quote_ident(&ap.cols[i]),
                            i * 2 + 1
                        ));
                    }
                    if ap.is_pk(i) || (!bpatch && old.is_some()) {
                        if ap.stat1 && i == 1 {
                            wheres.push(String::from(
                                "idx IS CASE WHEN length(?4)=0 AND typeof(?4)='blob' \
                                 THEN NULL ELSE ?4 END ",
                            ));
                        } else {
                            wheres.push(alloc::format!(
                                "{} IS ?{}",
                                quote_ident(&ap.cols[i]),
                                i * 2 + 2
                            ));
                        }
                    }
                    if let Some(o) = old
                        && (ap.is_pk(i) || !bpatch)
                    {
                        bind(&mut p, i * 2 + 2, o);
                    }
                    if let Some(n) = new {
                        bind(&mut p, i * 2 + 1, n);
                    }
                }
                let sql = alloc::format!(
                    "UPDATE main.{} SET {} WHERE {}",
                    quote_ident(&ap.tab),
                    sets.join(", "),
                    wheres.join(" AND ")
                );
                p.resize(p.len().max(ncol * 2), Value::Null);
                match self.session_run_dml(&sql, p) {
                    Ok(0) => self.session_conflict(ConflictType::Data, ap, it, xc, pb_retry),
                    Ok(_) => Ok(()),
                    Err(e) if e.is_constraint() => {
                        self.session_conflict(ConflictType::Conflict, ap, it, xc, None)
                    }
                    Err(e) => Err(e),
                }
            }
            _ => {
                let mut r: Result<usize> = Ok(0);
                if ap.stat1 && self.session_seek_to_row(it, ap)?.is_some() {
                    r = Err(Error::Constraint(String::from("constraint failed")));
                }
                if r.is_ok() {
                    let mut p = Vec::new();
                    for i in 0..ncol {
                        bind(&mut p, i + 1, need(it.new_value(i))?);
                    }
                    r = self.session_run_dml(&ap.sql_insert.clone(), p);
                }
                match r {
                    Err(e) if e.is_constraint() => {
                        self.session_conflict(ConflictType::Conflict, ap, it, xc, pb_replace)
                    }
                    Err(e) => Err(e),
                    Ok(_) => Ok(()),
                }
            }
        }
    }

    /// `sessionSeekToRow`: the row with the change's primary key, if any
    /// (with the no-op test column last under IGNORENOOP).
    fn session_seek_to_row(
        &self,
        it: &ChangesetIter<'_>,
        ap: &ApplyCtx,
    ) -> Result<Option<Vec<Value>>> {
        let ncol = ap.ncol;
        let op = it.op;
        let mut p = Vec::new();
        for i in 0..ncol {
            if ap.is_pk(i) {
                let v = if op == OP_INSERT {
                    it.new_value(i)
                } else {
                    it.old_value(i)
                };
                bind(&mut p, i + 1, need(v)?);
            }
        }
        if op != OP_DELETE && ap.ignore_noop {
            for i in 0..ncol {
                if !ap.is_pk(i) {
                    let v = it.new_value(i)?;
                    bind(&mut p, i + 1 + ncol, Value::Integer(i64::from(v.is_none())));
                    if let Some(v) = v {
                        bind(&mut p, i + 1, v);
                    }
                }
            }
        }
        let need_len = if ap.stat1 {
            if ap.ignore_noop { 6 } else { 2 }
        } else if ap.ignore_noop {
            2 * ncol
        } else {
            ncol
        };
        if p.len() < need_len {
            p.resize(need_len, Value::Null);
        }
        let res = self.query_params(&ap.sql_select, &params(p))?;
        Ok(res.rows.into_iter().next())
    }

    /// `sessionConflictHandler`.
    fn session_conflict(
        &mut self,
        etype: ConflictType,
        ap: &mut ApplyCtx,
        it: &mut ChangesetIter<'_>,
        xc: &mut ConflictFn<'_>,
        pb: Option<&mut bool>,
    ) -> Result<()> {
        if ap.defer_constraints && etype == ConflictType::Conflict {
            ap.constraints.extend_from_slice(it.current_change());
            return Ok(());
        }
        let found = if pb.is_some() {
            self.session_seek_to_row(it, ap)?
        } else {
            None
        };
        let mut res = ConflictAction::Omit;
        if let Some(row) = found {
            let noop = ap.ignore_noop && matches!(row.last(), Some(Value::Integer(i)) if *i != 0);
            if !noop {
                let mut row = row;
                row.truncate(ap.ncol);
                it.conflict = Some(row);
                res = xc(etype, it);
                it.conflict = None;
            }
        } else if !ap.ignore_noop || it.op != OP_DELETE || etype == ConflictType::Conflict {
            let next = if etype == ConflictType::Data {
                ConflictType::NotFound
            } else {
                ConflictType::Constraint
            };
            res = xc(next, it);
            if res == ConflictAction::Replace {
                return Err(crate::session::misuse_err());
            }
        }
        match res {
            ConflictAction::Replace => {
                if let Some(pb) = pb {
                    *pb = true;
                }
            }
            ConflictAction::Omit => {}
            ConflictAction::Abort => return Err(abort_err()),
        }
        ap.rebase_add(res, it);
        Ok(())
    }

    /// `sessionApplyRetryBuffer`.
    fn session_apply_retry_buffer(
        &mut self,
        buf: &[u8],
        iskip: i64,
        patchset: bool,
        ap: &mut ApplyCtx,
        xc: &mut ConflictFn<'_>,
    ) -> Result<()> {
        let tab = ap.tab.clone();
        let abpk = ap.abpk.clone();
        let mut it = ChangesetIter::retry(
            buf,
            patchset,
            ap.invert_constraints,
            tab.as_bytes(),
            ap.ncol,
            &abpk,
        );
        let mut ii = 0i64;
        let mut res = Ok(());
        while res.is_ok() {
            let mut b_new = false;
            match it.next_inner(false, &mut b_new) {
                Ok(crate::session::Step::Row(_)) => {}
                _ => break,
            }
            if ii != iskip {
                res = self.session_apply_one_with_retry(&mut it, ap, xc);
            }
            ii += 1;
        }
        if res.is_ok()
            && let Some(e) = it.rc.take()
        {
            res = Err(e);
        }
        res
    }

    /// `sessionUniqueColumns`.
    fn session_unique_columns(&self, ap: &ApplyCtx) -> Result<Vec<bool>> {
        let mut out = alloc::vec![false; ap.ncol];
        let list = self.query_params(
            &alloc::format!("PRAGMA main.index_list({})", quote_lit(&ap.tab)),
            &Params::default(),
        )?;
        let int = |v: &Value| match v {
            Value::Integer(i) => *i,
            _ => 0,
        };
        for r in &list.rows {
            if int(&r[2]) == 0 {
                continue;
            }
            let partial = int(&r[4]) != 0;
            let Value::Text(idx) = &r[1] else { continue };
            let info = self.query_params(
                &alloc::format!("PRAGMA main.index_xinfo({})", quote_lit(idx.as_str())),
                &Params::default(),
            )?;
            for x in &info.rows {
                if int(&x[5]) == 0 {
                    continue;
                }
                let cid = int(&x[1]);
                let name = match &x[2] {
                    Value::Text(t) => Some(t.as_str()),
                    _ => None,
                };
                for (ii, slot) in out.iter_mut().enumerate() {
                    if partial
                        || cid == -2
                        || name.is_some_and(|n| n.eq_ignore_ascii_case(&ap.cols[ii]))
                    {
                        *slot = true;
                    }
                }
            }
        }
        Ok(out)
    }

    /// `sessionUpdateToUpdate`: set the UNIQUE columns an UPDATE writes to
    /// random values, and return the UPDATE that sets them for real.
    fn session_update_to_update(
        &mut self,
        ap: &ApplyCtx,
        up: &ChangesetIter<'_>,
    ) -> Result<(String, Params)> {
        let unique = self.session_unique_columns(ap)?;
        let mut wheres = Vec::new();
        let mut randset = Vec::new();
        let mut upset = Vec::new();
        for ii in 0..ap.ncol {
            let qc = quote_ident(&ap.cols[ii]);
            if ap.is_pk(ii) {
                wheres.push(alloc::format!("{qc} IS ?{}", ii + 1));
            } else if let Some(n) = up.new_value(ii)? {
                if unique[ii] {
                    let rand = match n {
                        Value::Null => "NULL",
                        Value::Text(_) => "CAST(random() AS TEXT)",
                        Value::Blob(_) => "unhex(hex(random()))",
                        _ => "random()",
                    };
                    randset.push(alloc::format!("{qc} = {rand}"));
                }
                upset.push(alloc::format!("{qc} = ?{}", ii + 1));
            }
        }
        if randset.is_empty() {
            return Err(Error::Constraint(String::from("constraint failed")));
        }
        let qt = quote_ident(&ap.tab);
        let rand_sql = alloc::format!(
            "UPDATE main.{qt} SET {} WHERE {}",
            randset.join(", "),
            wheres.join(" AND ")
        );
        let ret_sql = alloc::format!(
            "UPDATE main.{qt} SET {} WHERE {}",
            upset.join(", "),
            wheres.join(" AND ")
        );
        let mut pk = Vec::new();
        for ii in 0..ap.ncol {
            if ap.is_pk(ii) {
                bind(&mut pk, ii + 1, need(up.old_value(ii))?);
            }
        }
        let mut ret = pk.clone();
        for ii in 0..ap.ncol {
            if !ap.is_pk(ii)
                && let Some(n) = up.new_value(ii)?
            {
                bind(&mut ret, ii + 1, n);
            }
        }
        let mut rp = pk;
        rp.resize(rp.len().max(ap.ncol), Value::Null);
        self.session_run_dml(&rand_sql, rp)?;
        ret.resize(ret.len().max(ap.ncol), Value::Null);
        Ok((ret_sql, params(ret)))
    }

    /// `sessionRetryConstraints`.
    fn session_retry_constraints(
        &mut self,
        patchset: bool,
        ap: &mut ApplyCtx,
        xc: &mut ConflictFn<'_>,
    ) -> Result<()> {
        // Step 1: retry until no progress.
        while !ap.constraints.is_empty() {
            let cons = core::mem::take(&mut ap.constraints);
            self.session_apply_retry_buffer(&cons, -1, patchset, ap, xc)?;
            if ap.constraints.len() >= cons.len() {
                break;
            }
        }
        // Step 2: unstick UPDATEs through random values.
        let mut iupdate = 0i64;
        while !ap.constraints.is_empty() && !ap.no_update_loop {
            let mut iskip = 0i64;
            let mut bconstraint = false;
            let mut pupdate: Option<(String, Params)> = None;
            let snapshot = ap.constraints.clone();
            let ithis;
            {
                let tab = ap.tab.clone();
                let mut up = ChangesetIter::retry(
                    &snapshot,
                    patchset,
                    ap.invert_constraints,
                    tab.as_bytes(),
                    ap.ncol,
                    &ap.abpk,
                );
                let mut t = -1i64;
                loop {
                    let mut b_new = false;
                    match up.next_inner(false, &mut b_new) {
                        Ok(crate::session::Step::Row(_)) => {}
                        _ => break,
                    }
                    if up.op == OP_UPDATE {
                        t += 1;
                    }
                    if t == iupdate {
                        break;
                    }
                    iskip += 1;
                }
                ithis = t;
                if ithis == iupdate {
                    self.session_exec("SAVEPOINT update_op")?;
                    match self.session_update_to_update(ap, &up) {
                        Ok(u) => pupdate = Some(u),
                        Err(e) if e.is_constraint() => bconstraint = true,
                        Err(e) => return Err(e),
                    }
                }
            }
            if ithis != iupdate {
                break;
            }
            let cons = ap.constraints.clone();
            if bconstraint {
                ap.constraints.clear();
            }
            while !ap.constraints.is_empty() {
                let app = core::mem::take(&mut ap.constraints);
                self.session_apply_retry_buffer(&app, iskip, patchset, ap, xc)?;
                if ap.constraints.len() >= app.len() {
                    break;
                }
                iskip = -1;
            }
            iupdate += 1;
            if !bconstraint && let Some((sql, p)) = pupdate.take() {
                match self.execute_params(&sql, &p) {
                    Ok(_) => {}
                    Err(e) if e.is_constraint() => bconstraint = true,
                    Err(e) => return Err(e),
                }
            }
            if bconstraint {
                self.session_exec("ROLLBACK TO update_op")?;
                ap.constraints = cons;
            } else {
                iupdate = 0;
            }
            self.session_exec("RELEASE update_op")?;
        }
        // Step 3: a last try, with conflicts reported.
        if !ap.constraints.is_empty() {
            let cons = core::mem::take(&mut ap.constraints);
            ap.defer_constraints = false;
            self.session_apply_retry_buffer(&cons, -1, patchset, ap, xc)?;
        }
        Ok(())
    }
}

/// The conflict handler of [`Connection::changeset_apply`]: omit a missing
/// or changed row, abort on anything else.
pub(crate) fn default_conflict(t: ConflictType) -> ConflictAction {
    match t {
        ConflictType::Data | ConflictType::NotFound => ConflictAction::Omit,
        _ => ConflictAction::Abort,
    }
}

impl Connection {
    /// Apply a changeset or patchset to `main` (`sqlite3changeset_apply_v2`).
    ///
    /// * `filter` is called with each table's name before its first change;
    ///   returning `false` skips the table (SQLite's `xFilter`).
    /// * `conflict` resolves each conflict (`xConflict`): it gets the
    ///   [`ConflictType`] and the iterator, on the change, where
    ///   [`ChangesetIter::conflict`] reads the database's conflicting row (for
    ///   `Data` and `Conflict`) and [`ChangesetIter::fk_conflicts`] the count
    ///   of foreign-key violations (for `ForeignKey`).
    /// * `flags` combines the `CHANGESETAPPLY_*` constants of
    ///   [`session`](crate::session).
    ///
    /// Returns the rebase blob for a [`Rebaser`](crate::Rebaser) (empty for a
    /// patchset). The changes are applied as SQLite applies them: row by row
    /// through `INSERT`/`UPDATE`/`DELETE` statements, a change that hits a
    /// constraint retried after the rest of its table, foreign keys checked
    /// at the end, all inside a savepoint.
    ///
    /// # Errors
    /// [`Error::Corrupt`] for a malformed changeset; `SQLITE_ABORT` when the
    /// handler aborts; `SQLITE_MISUSE` when it answers `Replace` to a
    /// `NotFound` or `Constraint` conflict; `SQLITE_CONSTRAINT` when a
    /// foreign-key conflict is not omitted. Everything is rolled back then.
    pub fn changeset_apply_v2(
        &mut self,
        changeset: &[u8],
        mut filter: impl FnMut(&str) -> bool,
        mut conflict: impl FnMut(ConflictType, &ChangesetIter<'_>) -> ConflictAction,
        flags: i32,
    ) -> Result<Vec<u8>> {
        let it = ChangesetIter::blob(changeset, flags & CHANGESETAPPLY_INVERT != 0, true);
        self.session_apply(it, Filter::Table(&mut filter), &mut conflict, true, flags)
    }

    /// [`changeset_apply_v2`](Self::changeset_apply_v2) of a changeset read
    /// through `input` (`sqlite3changeset_apply_v2_strm`), which fills the
    /// slice it is given (of the [streaming chunk
    /// size](crate::session::config_strm_size)) with up to that many bytes and
    /// returns the count, 0 at the end. The input is read as the apply goes,
    /// interleaved with the callbacks as in SQLite.
    ///
    /// # Errors
    /// As [`changeset_apply_v2`](Self::changeset_apply_v2), and any error
    /// `input` returns.
    pub fn changeset_apply_v2_strm(
        &mut self,
        input: impl FnMut(&mut [u8]) -> Result<usize>,
        mut filter: impl FnMut(&str) -> bool,
        mut conflict: impl FnMut(ConflictType, &ChangesetIter<'_>) -> ConflictAction,
        flags: i32,
    ) -> Result<Vec<u8>> {
        let it = ChangesetIter::strm(input, flags & CHANGESETAPPLY_INVERT != 0, true);
        self.session_apply(it, Filter::Table(&mut filter), &mut conflict, true, flags)
    }

    /// [`changeset_apply_v2`](Self::changeset_apply_v2) with a filter that
    /// sees each change (`sqlite3changeset_apply_v3`): `filter` is called
    /// with the iterator on every change and returning `false` skips that
    /// change.
    ///
    /// # Errors
    /// As [`changeset_apply_v2`](Self::changeset_apply_v2).
    pub fn changeset_apply_v3(
        &mut self,
        changeset: &[u8],
        mut filter: impl FnMut(&ChangesetIter<'_>) -> bool,
        mut conflict: impl FnMut(ConflictType, &ChangesetIter<'_>) -> ConflictAction,
        flags: i32,
    ) -> Result<Vec<u8>> {
        let it = ChangesetIter::blob(changeset, flags & CHANGESETAPPLY_INVERT != 0, true);
        self.session_apply(it, Filter::Change(&mut filter), &mut conflict, true, flags)
    }

    /// [`changeset_apply_v3`](Self::changeset_apply_v3) of a changeset read
    /// through `input` (`sqlite3changeset_apply_v3_strm`), as
    /// [`changeset_apply_v2_strm`](Self::changeset_apply_v2_strm).
    ///
    /// # Errors
    /// As [`changeset_apply_v2_strm`](Self::changeset_apply_v2_strm).
    pub fn changeset_apply_v3_strm(
        &mut self,
        input: impl FnMut(&mut [u8]) -> Result<usize>,
        mut filter: impl FnMut(&ChangesetIter<'_>) -> bool,
        mut conflict: impl FnMut(ConflictType, &ChangesetIter<'_>) -> ConflictAction,
        flags: i32,
    ) -> Result<Vec<u8>> {
        let it = ChangesetIter::strm(input, flags & CHANGESETAPPLY_INVERT != 0, true);
        self.session_apply(it, Filter::Change(&mut filter), &mut conflict, true, flags)
    }
}

// ---------------------------------------------------------------------------
// Recording (`xPreUpdate`), the changeset-time row reads, and
// `sqlite3session_diff`.
// ---------------------------------------------------------------------------

use super::{ColumnInfo, TableMeta};
use crate::schema::Schema;
use crate::session::{ChangeOp, Session, SessionState, TableLayout};

impl Connection {
    /// The recorder's view of `table`: visible columns and PK flags.
    fn session_layout(&self, schema: &Schema, table: &str, meta: &TableMeta) -> TableLayout {
        if table.eq_ignore_ascii_case("sqlite_stat1") {
            // `sessionTableInfo` pretends (tbl, idx) is the primary key.
            return TableLayout {
                ncol: 3,
                pk_flags: Some(alloc::vec![1, 2, 0]),
            };
        }
        let ncol = meta.columns.iter().filter(|c| !c.hidden).count();
        let pk_flags = self
            .session_pk_layout(schema, table, meta)
            .ok()
            .flatten()
            .map(|(f, _)| f);
        TableLayout { ncol, pk_flags }
    }

    /// A decoded row reduced to its visible columns, with an INTEGER
    /// PRIMARY KEY slot that is not an integer replaced by the rowid.
    fn session_visible_row(table: &str, meta: &TableMeta, key: i64, row: &[Value]) -> Vec<Value> {
        let mut out: Vec<Value> = if row.len() == meta.columns.len() {
            meta.columns
                .iter()
                .zip(row)
                .filter(|(c, _)| !c.hidden)
                .map(|(_, v)| v.clone())
                .collect()
        } else {
            let n = meta.columns.iter().filter(|c| !c.hidden).count();
            row.iter().take(n).cloned().collect()
        };
        if let Some(p) = meta.ipk
            && let Some(slot) = out.get_mut(p)
            && !matches!(slot, Value::Integer(_))
        {
            *slot = Value::Integer(key);
        }
        // `sessionStat1Old`/`New`: a NULL `sqlite_stat1.idx` reads as a
        // zero-length blob.
        if table.eq_ignore_ascii_case("sqlite_stat1")
            && let Some(slot) = out.get_mut(1)
            && matches!(slot, Value::Null)
        {
            *slot = Value::Blob(Vec::new());
        }
        out
    }

    /// `xPreUpdate`: hand one row operation to every live, enabled session
    /// (`sessionFindTable` + `sessionPreupdateOneChange`, and for an UPDATE
    /// the INSERT of the new key) recording database `db`. `keys` are the
    /// rowids before and after.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn session_record_row(
        &self,
        db: &str,
        schema: &Schema,
        table: &str,
        meta: &TableMeta,
        op: ChangeOp,
        keys: (i64, i64),
        old_row: Option<&[Value]>,
        new_row: Option<&[Value]>,
        indirect: bool,
    ) {
        let sessions = self.session.borrow().live();
        if sessions.is_empty() {
            return;
        }
        let old = old_row.map(|r| Self::session_visible_row(table, meta, keys.0, r));
        let new = new_row.map(|r| {
            let k = if op == ChangeOp::Update {
                keys.1
            } else {
                keys.0
            };
            Self::session_visible_row(table, meta, k, r)
        });
        let mut layout: Option<TableLayout> = None;
        for st in sessions {
            let Ok(mut st) = st.try_borrow_mut() else {
                continue;
            };
            if !st.is_enabled() || !st.db().eq_ignore_ascii_case(db) {
                continue;
            }
            let Some(ti) = st.find_table(table) else {
                continue;
            };
            if st.needs_init(ti) {
                let l = layout.get_or_insert_with(|| self.session_layout(schema, table, meta));
                st.init_table(ti, l);
            }
            st.preupdate_one(ti, op, keys.0, old.as_deref(), new.as_deref(), indirect);
            if op == ChangeOp::Update {
                st.preupdate_one(
                    ti,
                    ChangeOp::Insert,
                    keys.1,
                    old.as_deref(),
                    new.as_deref(),
                    indirect,
                );
            }
        }
    }

    /// The current row of `table` with primary key `pk` (its values in
    /// column order; the rowid for an implicit-rowid table), as
    /// `sessionSelectStmt` reads it when a changeset is made: the key must
    /// match exactly (same type, same bytes).
    pub(crate) fn session_read_row(
        &self,
        db: &str,
        table: &str,
        rowid: bool,
        pk: &[Value],
    ) -> Result<Option<Vec<Value>>> {
        let qdb = quote_ident(db);
        if table.eq_ignore_ascii_case("sqlite_stat1") && !rowid {
            let res = self.query_params(
                &alloc::format!(
                    "SELECT tbl, ?2, stat FROM {qdb}.sqlite_stat1 WHERE tbl IS ?1 AND \
                     idx IS (CASE WHEN ?2=X'' THEN NULL ELSE ?2 END)"
                ),
                &params(pk.to_vec()),
            )?;
            return Ok(res.rows.into_iter().next());
        }
        let Some(schema) = self.session_schema(db) else {
            return Err(Error::Error(alloc::format!("no such table: {db}.{table}")));
        };
        let meta = if db.eq_ignore_ascii_case("main") {
            self.table_meta(table)?
        } else {
            self.table_meta_in(schema, table)?
        };
        let visible: Vec<&ColumnInfo> = meta.columns.iter().filter(|c| !c.hidden).collect();
        let mut cols: Vec<String> = Vec::new();
        let mut pk_cols: Vec<String> = Vec::new();
        if rowid {
            cols.push(String::from(SESSIONS_ROWID));
            pk_cols.push(String::from(SESSIONS_ROWID));
        } else {
            let Some((_, pos)) = self.session_pk_layout(schema, table, &meta)? else {
                return Ok(None);
            };
            for p in pos {
                let Some(c) = visible.get(p) else {
                    return Ok(None);
                };
                pk_cols.push(quote_ident(&c.name));
            }
        }
        cols.extend(visible.iter().map(|c| quote_ident(&c.name)));
        if pk_cols.len() != pk.len() {
            return Ok(None);
        }
        let mut wheres = Vec::new();
        for (i, c) in pk_cols.iter().enumerate() {
            let n = i + 1;
            wheres.push(alloc::format!(
                "{c} IS ?{n} AND typeof({c})=typeof(?{n}) AND {c}=?{n} COLLATE BINARY"
            ));
        }
        let sql = alloc::format!(
            "SELECT {} FROM {qdb}.{} WHERE {}",
            cols.join(","),
            quote_ident(table),
            wheres.join(" AND ")
        );
        let res = self.query_params(&sql, &params(pk.to_vec()))?;
        Ok(res.rows.into_iter().next())
    }

    /// Record in `session` the differences between table `table` of the
    /// attached database `from_db` and the same table in `main`
    /// (`sqlite3session_diff`): as if `from_db`'s table had been turned into
    /// `main`'s by INSERTs, UPDATEs and DELETEs. The table is attached to
    /// the session if need be (through the session's table filter, if
    /// any).
    ///
    /// # Errors
    /// `SQLITE_SCHEMA` with "no such table: …" when `from_db` lacks the
    /// table (or is not attached), or "table schemas do not match" when the
    /// two tables differ in columns or primary key.
    pub fn session_diff(&self, session: &Session, from_db: &str, table: &str) -> Result<()> {
        let schema_err = |m: String| Error::Error(m);
        let ti = {
            let mut st = session.state.borrow_mut();
            st.find_table_attaching(table)
        };
        let Some(ti) = ti else { return Ok(()) };
        {
            let mut st = session.state.borrow_mut();
            if st.needs_init(ti) {
                let to_db = String::from(st.db());
                let layout = match self.session_meta(&to_db, table) {
                    Some((schema, meta)) => self.session_layout(schema, table, &meta),
                    None => TableLayout {
                        ncol: 0,
                        pk_flags: None,
                    },
                };
                st.init_table(ti, &layout);
            }
        }
        let (ncol_to, abpk_to, rowid, has_pk) = {
            let st = session.state.borrow();
            let (n, f, r, h) = st.table_shape(ti);
            (n, f.to_vec(), r, h)
        };
        if !has_pk {
            return Ok(());
        }
        let implicit = session.state.borrow().implicit_pk();
        let exists = self
            .query_params(
                &alloc::format!("SELECT * FROM {}.sqlite_schema", quote_lit(from_db)),
                &Params::default(),
            )
            .is_ok();
        let from = if exists {
            self.session_table_info(from_db, table, implicit)?
        } else {
            TableInfo::default()
        };
        let to_db = String::from(session.state.borrow().db());
        let to = self.session_table_info(&to_db, table, implicit)?;
        let mut mismatch = false;
        let mut has_key = false;
        if from.cols.len() != ncol_to {
            if from.cols.is_empty() {
                return Err(schema_err(alloc::format!(
                    "no such table: {from_db}.{table}"
                )));
            }
            mismatch = true;
        } else {
            for i in 0..ncol_to {
                if abpk_to[i] != from.abpk[i] {
                    mismatch = true;
                }
                if !to
                    .cols
                    .get(i)
                    .is_some_and(|c| c.eq_ignore_ascii_case(&from.cols[i]))
                {
                    mismatch = true;
                }
                if from.abpk[i] != 0 {
                    has_key = true;
                }
            }
        }
        if mismatch {
            return Err(schema_err(String::from("table schemas do not match")));
        }
        if !has_key {
            return Ok(());
        }
        let qmain = quote_ident(&to_db);
        let qfrom = quote_ident(from_db);
        let qt = quote_ident(table);
        let col = |db: &str, i: usize| alloc::format!("{db}.{qt}.{}", quote_ident(&to.cols[i]));
        let expr: Vec<String> = (0..ncol_to)
            .filter(|i| abpk_to[*i] != 0)
            .map(|i| alloc::format!("{}={}", col(&qmain, i), col(&qfrom, i)))
            .collect();
        let expr = expr.join(" AND ");
        let r0 = usize::from(rowid);
        let sel = if rowid { "_rowid_, *" } else { "*" };
        let find_new = |db1: &str, db2: &str| {
            alloc::format!(
                "SELECT {sel} FROM {db1}.{qt} WHERE NOT EXISTS (SELECT 1 FROM {db2}.{qt} WHERE {expr})"
            )
        };
        let key_of = |row: &[Value]| match (rowid, row.first()) {
            (true, Some(Value::Integer(i))) => *i,
            _ => 0,
        };
        // New rows, then old rows, then modified rows.
        let rows = self
            .query_params(&find_new(&qmain, &qfrom), &Params::default())?
            .rows;
        for row in &rows {
            let vals = &row[r0..];
            session.state.borrow_mut().diff_one(
                ti,
                ChangeOp::Insert,
                key_of(row),
                None,
                Some(vals),
            );
        }
        let rows = self
            .query_params(&find_new(&qfrom, &qmain), &Params::default())?
            .rows;
        for row in &rows {
            let vals = &row[r0..];
            session.state.borrow_mut().diff_one(
                ti,
                ChangeOp::Delete,
                key_of(row),
                Some(vals),
                None,
            );
        }
        let other: Vec<String> = (0..ncol_to)
            .filter(|i| abpk_to[*i] == 0)
            .map(|i| alloc::format!("{} IS NOT {}", col(&qmain, i), col(&qfrom, i)))
            .collect();
        let other = if other.is_empty() {
            String::from("0")
        } else {
            other.join(" OR ")
        };
        let z1: Vec<String> = (0..ncol_to).map(|i| col(&qmain, i)).collect();
        let z2: Vec<String> = (0..ncol_to).map(|i| col(&qfrom, i)).collect();
        let sql = alloc::format!(
            "SELECT {},{} FROM {qmain}.{qt}, {qfrom}.{qt} WHERE {expr} AND ({other})",
            z1.join(", "),
            z2.join(", ")
        );
        let rows = self.query_params(&sql, &Params::default())?.rows;
        for row in &rows {
            let new = &row[r0..ncol_to];
            let old = &row[ncol_to + r0..];
            session.state.borrow_mut().diff_one(
                ti,
                ChangeOp::Update,
                key_of(row),
                Some(old),
                Some(new),
            );
        }
        Ok(())
    }
}

impl Connection {
    /// The catalog of database `db` and the shape of its table `table`, for
    /// the session recorder.
    pub(super) fn session_meta(
        &self,
        db: &str,
        table: &str,
    ) -> Option<(&Schema, alloc::rc::Rc<TableMeta>)> {
        let schema = self.session_schema(db)?;
        let meta = if db.eq_ignore_ascii_case("main") {
            self.table_meta(table).ok()?
        } else {
            self.table_meta_in(schema, table).ok()?
        };
        Some((schema, meta))
    }
}

impl SessionState {
    /// `sessionFindTable` with `bAutoAttach` raised, as `sqlite3session_diff`
    /// looks its table up.
    pub(crate) fn find_table_attaching(&mut self, name: &str) -> Option<usize> {
        self.with_auto_attach(|s| s.find_table(name))
    }
}
