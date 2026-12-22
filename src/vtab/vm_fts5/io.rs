//! The shadow-table access of the FTS5 port.
//!
//! In SQLite, fts5_index.c / fts5_storage.c / fts5_config.c reach their
//! shadow tables (`%_data`, `%_idx`, `%_config`, `%_content`, `%_docsize`)
//! through prepared SQL statements and an incremental-blob handle. In the
//! port each of those statements is one method of [`Fts5Io`], named after
//! the statement it replaces; the VM implementation (`VtabIo`, in
//! `super::table`) runs them directly on the b-trees of the table's
//! database, and [`MemIo`] keeps them in memory for unit tests.

use crate::error::{Error, Result};
use crate::value::Value;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

/// The statements the FTS5 index (fts5_index.c) runs on its shadow tables,
/// and the `%_config` writes / reads (fts5_storage.c, fts5_config.c).
pub(crate) trait Fts5Io {
    // ---- %_data -------------------------------------------------------
    /// `fts5DataRead`'s blob read (`sqlite3_blob_open` / `_reopen` on
    /// `%_data.block`): the block of row `id`, `None` when there is no such
    /// row.
    fn data_read(&mut self, id: i64) -> Result<Option<Vec<u8>>>;
    /// `fts5DataWrite`: `REPLACE INTO '%q'.'%q_data'(id, block) VALUES(?,?)`.
    fn data_write(&mut self, id: i64, block: &[u8]) -> Result<()>;
    /// `fts5DataDelete`: `DELETE FROM '%q'.'%q_data' WHERE id>=? AND id<=?`.
    fn data_delete_range(&mut self, lo: i64, hi: i64) -> Result<()>;

    // ---- %_idx --------------------------------------------------------
    /// `fts5WriteFlushBtree` (`pIdxWriter`):
    /// `INSERT INTO '%q'.'%q_idx'(segid,term,pgno) VALUES(?,?,?)`.
    fn idx_insert(&mut self, segid: i32, term: &[u8], pgno: i64) -> Result<()>;
    /// `fts5DataRemoveSegment` (`pIdxDeleter`):
    /// `DELETE FROM '%q'.'%q_idx' WHERE segid=?`.
    fn idx_delete_segment(&mut self, segid: i32) -> Result<()>;
    /// `fts5IdxSelectStmt`: `SELECT pgno FROM '%q'.'%q_idx' WHERE segid=?
    /// AND term<=? ORDER BY term DESC LIMIT 1`.
    fn idx_select(&mut self, segid: i32, term: &[u8]) -> Result<Option<i64>>;
    /// `fts5IdxNextStmt`: `SELECT pgno FROM '%q'.'%q_idx' WHERE segid=?
    /// AND term>? ORDER BY term ASC LIMIT 1`.
    fn idx_next_select(&mut self, segid: i32, term: &[u8]) -> Result<Option<i64>>;
    /// `pDeleteFromIdx`: `DELETE FROM '%q'.'%q_idx' WHERE (segid, (pgno/2))
    /// = (?1, ?2)`.
    fn idx_delete_page(&mut self, segid: i32, pgno_half: i64) -> Result<()>;
    /// `pIdxKeyUpdate`: `UPDATE OR FAIL '%q'.'%q_idx' SET term=?1 WHERE
    /// (segid, (pgno/2)) = (?2, ?3)` (a UNIQUE violation is an error).
    fn idx_key_update(&mut self, term: &[u8], segid: i32, pgno_half: i64) -> Result<()>;
    /// `pIdxClearDlidx`: `UPDATE '%q'.'%q_idx' SET pgno=(pgno & ~1) WHERE
    /// (segid, (pgno/2)) = (?1, ?2)`.
    fn idx_clear_dlidx(&mut self, segid: i32, pgno_half: i64) -> Result<()>;
    /// `fts5IndexIntegrityCheckSegment`: `SELECT segid, term, (pgno>>1),
    /// (pgno&1) FROM %Q.'%q_idx' WHERE segid=%d ORDER BY 1, 2` — the
    /// `(term, pgno>>1, pgno&1)` of each row.
    fn idx_segment_rows(&mut self, segid: i32) -> Result<Vec<(Vec<u8>, i64, i64)>>;

    // ---- misc ---------------------------------------------------------
    /// `fts5IndexDataVersion`: `PRAGMA %Q.data_version`.
    fn data_version(&mut self) -> Result<i64>;
    /// `REPLACE INTO %Q.'%q_config' VALUES(?,?)`.
    fn config_write(&mut self, key: &str, v: &Value) -> Result<()>;
    /// `fts5FlushSecureDelete`'s run-once `REPLACE INTO %Q.'%q_config'
    /// VALUES ('version', %d)`: like [`config_write`](Self::config_write),
    /// through a statement of its own.
    fn config_write_version(&mut self, v: &Value) -> Result<()> {
        self.config_write("version", v)
    }
    /// `sqlite3Fts5ConfigLoad` prepares `SELECT k, v FROM %Q.'%q_config'`
    /// (for the authorizer; [`config_rows`](Self::config_rows) reads them).
    fn config_load_auth(&mut self) -> Result<()> {
        Ok(())
    }
    /// `sqlite3Fts5ConfigLoad`'s `SELECT k, v FROM %Q.'%q_config'`.
    fn config_rows(&mut self) -> Result<Vec<(Value, Value)>>;
    /// `sqlite3Fts5CreateTable`: `CREATE TABLE %Q.'%q_%q'(%s)%s` for
    /// shadow table `suffix` (`data`, `idx`, …), WITHOUT ROWID if asked.
    /// The error is the message of `"fts5: error creating shadow table …"`.
    fn create_shadow_table(&mut self, suffix: &str, defn: &str, without_rowid: bool) -> Result<()>;
}

/// An in-memory [`Fts5Io`] for unit tests: `%_data`, `%_idx` and
/// `%_config` as ordered maps.
#[derive(Debug, Default, Clone)]
pub(crate) struct MemIo {
    /// `%_data`: id → block.
    pub data: BTreeMap<i64, Vec<u8>>,
    /// `%_idx`: (segid, term) → pgno.
    pub idx: BTreeMap<(i32, Vec<u8>), i64>,
    /// `%_config`: k → v (keys compared as text).
    pub config: BTreeMap<String, Value>,
    /// `PRAGMA data_version` (constant: no other connection).
    pub version: i64,
    /// The shadow tables created.
    pub tables: Vec<String>,
}

impl Fts5Io for MemIo {
    fn data_read(&mut self, id: i64) -> Result<Option<Vec<u8>>> {
        Ok(self.data.get(&id).cloned())
    }
    fn data_write(&mut self, id: i64, block: &[u8]) -> Result<()> {
        self.data.insert(id, block.to_vec());
        Ok(())
    }
    fn data_delete_range(&mut self, lo: i64, hi: i64) -> Result<()> {
        if lo <= hi {
            let ks: Vec<i64> = self.data.range(lo..=hi).map(|(k, _)| *k).collect();
            for k in ks {
                self.data.remove(&k);
            }
        }
        Ok(())
    }
    fn idx_insert(&mut self, segid: i32, term: &[u8], pgno: i64) -> Result<()> {
        let k = (segid, term.to_vec());
        if self.idx.contains_key(&k) {
            return Err(Error::Constraint(String::from(
                "UNIQUE constraint failed: idx.segid, idx.term",
            )));
        }
        self.idx.insert(k, pgno);
        Ok(())
    }
    fn idx_delete_segment(&mut self, segid: i32) -> Result<()> {
        self.idx.retain(|(s, _), _| *s != segid);
        Ok(())
    }
    fn idx_select(&mut self, segid: i32, term: &[u8]) -> Result<Option<i64>> {
        Ok(self
            .idx
            .iter()
            .rfind(|((s, t), _)| *s == segid && t.as_slice() <= term)
            .map(|(_, p)| *p))
    }
    fn idx_next_select(&mut self, segid: i32, term: &[u8]) -> Result<Option<i64>> {
        Ok(self
            .idx
            .iter()
            .find(|((s, t), _)| *s == segid && t.as_slice() > term)
            .map(|(_, p)| *p))
    }
    fn idx_delete_page(&mut self, segid: i32, pgno_half: i64) -> Result<()> {
        self.idx
            .retain(|(s, _), p| !(*s == segid && *p / 2 == pgno_half));
        Ok(())
    }
    fn idx_key_update(&mut self, term: &[u8], segid: i32, pgno_half: i64) -> Result<()> {
        let hits: Vec<(i32, Vec<u8>)> = self
            .idx
            .iter()
            .filter(|((s, _), p)| *s == segid && **p / 2 == pgno_half)
            .map(|(k, _)| k.clone())
            .collect();
        for k in hits {
            let p = self.idx.remove(&k).expect("row");
            let nk = (segid, term.to_vec());
            if self.idx.contains_key(&nk) {
                self.idx.insert(k, p);
                return Err(Error::Constraint(String::from(
                    "UNIQUE constraint failed: idx.segid, idx.term",
                )));
            }
            self.idx.insert(nk, p);
        }
        Ok(())
    }
    fn idx_clear_dlidx(&mut self, segid: i32, pgno_half: i64) -> Result<()> {
        for ((s, _), p) in self.idx.iter_mut() {
            if *s == segid && *p / 2 == pgno_half {
                *p &= !1;
            }
        }
        Ok(())
    }
    fn idx_segment_rows(&mut self, segid: i32) -> Result<Vec<(Vec<u8>, i64, i64)>> {
        Ok(self
            .idx
            .iter()
            .filter(|((s, _), _)| *s == segid)
            .map(|((_, t), p)| (t.clone(), *p >> 1, *p & 1))
            .collect())
    }
    fn data_version(&mut self) -> Result<i64> {
        Ok(self.version)
    }
    fn config_write(&mut self, key: &str, v: &Value) -> Result<()> {
        self.config.insert(String::from(key), v.clone());
        Ok(())
    }
    fn config_rows(&mut self) -> Result<Vec<(Value, Value)>> {
        Ok(self
            .config
            .iter()
            .map(|(k, v)| {
                (
                    Value::Text(crate::value::Text::from_bytes(k.as_bytes().to_vec())),
                    v.clone(),
                )
            })
            .collect())
    }
    fn create_shadow_table(
        &mut self,
        suffix: &str,
        _defn: &str,
        _without_rowid: bool,
    ) -> Result<()> {
        self.tables.push(String::from(suffix));
        Ok(())
    }
}
