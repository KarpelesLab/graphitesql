//! Byte-slice SQL entry points (`execute_bytes`, `query_bytes`, …).
//!
//! SQLite's SQL text is a byte string: arbitrary (non-UTF-8) bytes are accepted
//! inside string literals — the resulting text value keeps them verbatim — as
//! well as inside quoted identifiers and comments. The `&str` API cannot carry
//! such SQL, so these entry points accept `&[u8]`.
//!
//! Valid UTF-8 input simply delegates to the `&str` method. Otherwise the SQL is
//! parsed with [`sql::parse_bytes`](crate::sql::parse_bytes) and the resulting
//! statement is *staged* in the connection's parsed-statement cache under the
//! text's same-length UTF-8 shadow ([`utf8_shadow`]), then the ordinary `&str`
//! path runs that shadow — its parse is a cache hit returning the byte-exact
//! statement. The staged entry is removed afterwards so an unrelated statement
//! whose text happens to equal the shadow can never pick it up.

use super::{Connection, QueryResult, Statement, eval::Params, split_sql_script};
use crate::error::{Error, Result};
use crate::sql::token::utf8_shadow;
use alloc::string::String;

/// The parsed-statement cache entry staged for one non-UTF-8 statement.
struct Staged {
    shadow: String,
}

impl Connection {
    /// Parse non-UTF-8 `sql` (exactly one statement) and stage it under its
    /// shadow text. Returns `None` for valid UTF-8 (nothing to stage).
    fn stage_raw(&self, sql: &[u8]) -> Result<Option<Staged>> {
        if core::str::from_utf8(sql).is_ok() {
            return Ok(None);
        }
        let stmt = crate::sql::parse_one_bytes(sql)?;
        // Schema objects keep their `CREATE` text as a Rust `String` (and re-parse
        // it), so a statement whose text is stored verbatim cannot carry
        // non-UTF-8 bytes faithfully. Refuse rather than silently alter it.
        if matches!(
            stmt,
            Statement::CreateTable(_)
                | Statement::CreateIndex(_)
                | Statement::CreateView(_)
                | Statement::CreateTrigger(_)
                | Statement::CreateVirtualTable(_)
                | Statement::Alter(_)
        ) {
            return Err(Error::Error(
                "graphitesql: non-UTF-8 SQL text is not supported in schema statements".into(),
            ));
        }
        let shadow = utf8_shadow(sql);
        self.stmt_cache
            .borrow_mut()
            .insert(0, (shadow.clone(), stmt));
        Ok(Some(Staged { shadow }))
    }

    fn unstage_raw(&self, staged: Option<Staged>) {
        if let Some(s) = staged {
            self.stmt_cache.borrow_mut().retain(|(k, _)| *k != s.shadow);
        }
    }

    /// Run `f` over `sql` as a `&str`: the text itself when it is valid UTF-8,
    /// else its staged shadow (see the module docs).
    fn with_raw_sql<R>(
        &mut self,
        sql: &[u8],
        f: impl FnOnce(&mut Connection, &str) -> Result<R>,
    ) -> Result<R> {
        if let Ok(s) = core::str::from_utf8(sql) {
            return f(self, s);
        }
        let staged = self.stage_raw(sql)?;
        let shadow = staged
            .as_ref()
            .map(|s| s.shadow.clone())
            .unwrap_or_default();
        let r = f(self, &shadow);
        self.unstage_raw(staged);
        r
    }

    /// [`execute`](Self::execute) for SQL given as bytes that need not be valid
    /// UTF-8. Like SQLite, arbitrary bytes are accepted inside string literals
    /// (and the stored text keeps them verbatim), quoted identifiers and
    /// comments. Valid UTF-8 behaves exactly like [`execute`](Self::execute).
    ///
    /// Schema statements (`CREATE …`, `ALTER TABLE`) whose text is not valid
    /// UTF-8 are rejected, since graphitesql stores schema SQL as UTF-8 text.
    pub fn execute_bytes(&mut self, sql: &[u8]) -> Result<usize> {
        self.execute_params_bytes(sql, &Params::default())
    }

    /// [`execute_params`](Self::execute_params) for byte SQL (see
    /// [`execute_bytes`](Self::execute_bytes)).
    pub fn execute_params_bytes(&mut self, sql: &[u8], params: &Params) -> Result<usize> {
        self.with_raw_sql(sql, |c, s| c.execute_params(s, params))
    }

    /// [`execute_returning`](Self::execute_returning) for byte SQL (see
    /// [`execute_bytes`](Self::execute_bytes)).
    pub fn execute_returning_bytes(&mut self, sql: &[u8], params: &Params) -> Result<QueryResult> {
        self.with_raw_sql(sql, |c, s| c.execute_returning(s, params))
    }

    /// [`query`](Self::query) for byte SQL (see
    /// [`execute_bytes`](Self::execute_bytes)): e.g. `SELECT hex('\xff\xfe')`
    /// returns `FFFE`, as SQLite does.
    pub fn query_bytes(&self, sql: &[u8]) -> Result<QueryResult> {
        self.query_params_bytes(sql, &Params::default())
    }

    /// [`query_params`](Self::query_params) for byte SQL (see
    /// [`execute_bytes`](Self::execute_bytes)).
    pub fn query_params_bytes(&self, sql: &[u8], params: &Params) -> Result<QueryResult> {
        if let Ok(s) = core::str::from_utf8(sql) {
            return self.query_params(s, params);
        }
        let staged = self.stage_raw(sql)?;
        let shadow = staged
            .as_ref()
            .map(|s| s.shadow.clone())
            .unwrap_or_default();
        let r = self.query_params(&shadow, params);
        self.unstage_raw(staged);
        r
    }

    /// [`execute_batch`](Self::execute_batch) for byte SQL (see
    /// [`execute_bytes`](Self::execute_bytes)).
    pub fn execute_batch_bytes(&mut self, sql: &[u8]) -> Result<()> {
        if let Ok(s) = core::str::from_utf8(sql) {
            return self.execute_batch(s);
        }
        // Split on the shadow (same byte offsets), then run each piece's raw bytes.
        let shadow = utf8_shadow(sql);
        let base = shadow.as_ptr() as usize;
        let pieces: alloc::vec::Vec<(usize, usize)> = split_sql_script(&shadow)
            .into_iter()
            .map(|p| {
                let start = p.as_ptr() as usize - base;
                (start, start + p.len())
            })
            .collect();
        for (a, b) in pieces {
            let piece = &sql[a..b];
            if matches!(crate::sql::parse_one_bytes(piece), Ok(Statement::Select(_))) {
                self.query_bytes(piece)?;
            } else {
                self.execute_bytes(piece)?;
            }
        }
        Ok(())
    }
}
