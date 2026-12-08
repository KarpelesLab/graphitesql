//! `.recover`: a port of SQLite's recovery extension (`ext/recover`) in its
//! SQL-callback mode, as `recoverDatabaseCmd` drives it.
//!
//! The database is read page by page, the way the `sqlite_dbptr` and
//! `sqlite_dbdata` virtual tables read it: the schema is salvaged from every
//! b-tree page reachable from page 1, each table's rows from the pages
//! reachable from its root (breadth-first, right child first, exactly as the
//! recursive CTEs of `recoverWriteDataInit` order them), and every page that
//! no salvaged tree reaches is decoded into a `lost_and_found` table. Nothing
//! goes through the b-tree layer, so a corrupt page loses only the rows on it.
//!
//! The extension's scratch output database is a graphitesql in-memory
//! connection: each salvaged `CREATE` statement is run there to decide whether
//! it is emitted, and the table layouts come from its `table_xinfo`.

use super::cmds::{first_int, first_text};
use super::ext::{str_glob, str_like};
use super::*;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

/// A value decoded from a record (`dbdataValue`). Text keeps its raw bytes.
#[derive(Clone, Debug)]
enum RVal {
    Null,
    Int(i64),
    Real(f64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}

impl RVal {
    /// `sqlite3_column_text`: `None` for NULL.
    fn text(&self) -> Option<String> {
        match self {
            RVal::Null => None,
            RVal::Int(i) => Some(i.to_string()),
            RVal::Real(r) => Some(graphitesql::exec::eval::format_real(*r)),
            RVal::Text(b) | RVal::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
        }
    }

    /// `sqlite3_column_int64`.
    fn int(&self) -> i64 {
        match self {
            RVal::Null => 0,
            RVal::Int(i) => *i,
            RVal::Real(r) => *r as i64,
            RVal::Text(b) | RVal::Blob(b) => leading_int(&String::from_utf8_lossy(b)).unwrap_or(0),
        }
    }

    /// `= 'lit'` under BINARY collation, no affinity.
    fn is_text(&self, lit: &str) -> bool {
        matches!(self, RVal::Text(b) if b == lit.as_bytes())
    }

    /// `quote(X)`.
    fn quote(&self) -> Vec<u8> {
        match self {
            RVal::Null => b"NULL".to_vec(),
            RVal::Int(i) => i.to_string().into_bytes(),
            RVal::Real(r) if !r.is_finite() => {
                (if *r < 0.0 { "-9.0e+999" } else { "9.0e+999" }).into()
            }
            RVal::Real(r) => graphitesql::util::fpdecode::quote_real(*r).into_bytes(),
            RVal::Text(b) => {
                // Read as a C string: an embedded NUL ends it.
                let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
                let mut out = vec![b'\''];
                for &c in &b[..end] {
                    out.push(c);
                    if c == b'\'' {
                        out.push(b'\'');
                    }
                }
                out.push(b'\'');
                out
            }
            RVal::Blob(b) => {
                let mut out = b"X'".to_vec();
                for c in b {
                    out.extend_from_slice(format!("{c:02X}").as_bytes());
                }
                out.push(b'\'');
                out
            }
        }
    }
}

/// `recoverUnusedString`.
fn unused_string(z: &[u8], a: &str, b: &str) -> String {
    let has = |n: &str| z.windows(n.len()).any(|w| w == n.as_bytes());
    if !has(a) {
        return a.to_string();
    }
    if !has(b) {
        return b.to_string();
    }
    let mut i = 0u32;
    loop {
        let s = format!("({a}{i})");
        if !has(&s) {
            return s;
        }
        i += 1;
    }
}

/// `escape_crlf(quote(X))`.
fn escape_crlf(q: Vec<u8>) -> Vec<u8> {
    if q.first() != Some(&b'\'') {
        return q;
    }
    let text = &q[..q.iter().position(|&c| c == 0).unwrap_or(q.len())];
    let nl = text
        .contains(&b'\n')
        .then(|| unused_string(text, "\\n", "\\012"));
    let cr = text
        .contains(&b'\r')
        .then(|| unused_string(text, "\\r", "\\015"));
    if nl.is_none() && cr.is_none() {
        return q;
    }
    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(if nl.is_some() && cr.is_some() {
        b"replace(replace("
    } else {
        b"replace("
    });
    for &c in text {
        match (c, &nl, &cr) {
            (b'\n', Some(n), _) => out.extend_from_slice(n.as_bytes()),
            (b'\r', _, Some(r)) => out.extend_from_slice(r.as_bytes()),
            _ => out.push(c),
        }
    }
    if let Some(n) = &nl {
        out.extend_from_slice(format!(",'{n}', char(10))").as_bytes());
    }
    if let Some(r) = &cr {
        out.extend_from_slice(format!(",'{r}', char(13))").as_bytes());
    }
    out
}

/// `%Q`.
fn q(z: Option<&str>) -> String {
    match z {
        None => String::from("NULL"),
        Some(s) => format!("'{}'", s.replace('\'', "''")),
    }
}

/// The input database as `getpage()` serves it.
struct Pages {
    data: Vec<u8>,
    pgsz: usize,
    usable: usize,
    npg: i64,
    enc: u32,
}

/// Bytes of zero padding after each loaded page (`DBDATA_PADDING_BYTES`).
const PADDING: usize = 100;

impl Pages {
    fn new(data: Vec<u8>) -> Option<Pages> {
        if data.len() < 100 {
            return None;
        }
        let raw = u16::from_be_bytes([data[16], data[17]]) as usize;
        let pgsz = if raw == 1 { 65536 } else { raw };
        if !(512..=65536).contains(&pgsz) || !pgsz.is_power_of_two() {
            return None;
        }
        let usable = pgsz.saturating_sub(data[20] as usize);
        let npg = (data.len() / pgsz) as i64;
        let enc = u32::from_be_bytes([data[56], data[57], data[58], data[59]]);
        Some(Pages {
            data,
            pgsz,
            usable,
            npg,
            enc,
        })
    }

    /// `dbdataLoadPage`: the usable bytes of page `pgno` plus zero padding,
    /// and the usable size; `None` when there is no such page.
    fn load(&self, pgno: i64) -> Option<(Vec<u8>, usize)> {
        if pgno < 1 || pgno > self.npg {
            return None;
        }
        let off = (pgno as usize - 1) * self.pgsz;
        let mut v = self.data[off..off + self.usable].to_vec();
        v.resize(self.usable + PADDING, 0);
        Some((v, self.usable))
    }
}

fn u16_at(a: &[u8], i: usize) -> usize {
    match a.get(i..i + 2) {
        Some(b) => ((b[0] as usize) << 8) | b[1] as usize,
        None => 0,
    }
}

fn u32_at(a: &[u8], i: usize) -> u32 {
    match a.get(i..i + 4) {
        Some(b) => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
        None => 0,
    }
}

/// `dbdataGetVarint`.
fn varint(a: &[u8], i: usize) -> (i64, usize) {
    let at = |k: usize| a.get(i + k).copied().unwrap_or(0);
    let mut u: u64 = 0;
    for k in 0..8 {
        let c = at(k);
        u = (u << 7) + (c & 0x7f) as u64;
        if c & 0x80 == 0 {
            return (u as i64, k + 1);
        }
    }
    u = (u << 8) + at(8) as u64;
    (u as i64, 9)
}

/// `dbdataGetVarintU32`.
fn varint32(a: &[u8], i: usize) -> (i64, usize) {
    let (v, n) = varint(a, i);
    (if (0..=0xFFFF_FFFF).contains(&v) { v } else { 0 }, n)
}

/// `dbdataValueBytes`.
fn value_bytes(t: i32) -> usize {
    match t {
        0 | 8 | 9 | 10 | 11 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        5 => 6,
        6 | 7 => 8,
        t if t > 0 => ((t - 12) / 2) as usize,
        _ => 0,
    }
}

/// `dbdataValue`.
fn decode_value(enc: u32, t: i32, d: &[u8]) -> RVal {
    if t < 0 {
        return RVal::Null;
    }
    if value_bytes(t) > d.len() {
        return match t {
            7 => RVal::Real(0.0),
            t if t < 7 => RVal::Int(0),
            t if t % 2 == 1 => RVal::Text(Vec::new()),
            _ => RVal::Blob(Vec::new()),
        };
    }
    match t {
        0 | 10 | 11 => RVal::Null,
        8 => RVal::Int(0),
        9 => RVal::Int(1),
        1..=7 => {
            let n = value_bytes(t);
            let mut v: u64 = d[0] as i8 as i64 as u64;
            for &c in &d[1..n] {
                v = (v << 8) + c as u64;
            }
            if t == 7 {
                let r = f64::from_bits(v);
                if r.is_nan() {
                    RVal::Null
                } else {
                    RVal::Real(r)
                }
            } else {
                RVal::Int(v as i64)
            }
        }
        _ => {
            let n = value_bytes(t);
            let b = &d[..n];
            if t % 2 == 0 {
                return RVal::Blob(b.to_vec());
            }
            match enc {
                2 | 3 => {
                    let units: Vec<u16> = b
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|&c| {
                            if enc == 3 {
                                u16::from_be_bytes(c)
                            } else {
                                u16::from_le_bytes(c)
                            }
                        })
                        .collect();
                    RVal::Text(String::from_utf16_lossy(&units).into_bytes())
                }
                _ => RVal::Text(b.to_vec()),
            }
        }
    }
}

/// `DBDATA_MX_FIELD`.
const MX_FIELD: i64 = 32676;

/// One `sqlite_dbdata` row: `(cell, field, value)`.
type DataRow = (i64, i64, RVal);

impl Pages {
    /// `sqlite_dbptr` rows for page `pgno`: the children of an interior page,
    /// right child first.
    fn dbptr(&self, pgno: i64) -> Vec<i64> {
        let Some((a, n)) = self.load(pgno) else {
            return Vec::new();
        };
        if n < 256 {
            return Vec::new();
        }
        let base = if pgno == 1 { 100 } else { 0 };
        if a[base] != 0x02 && a[base] != 0x05 {
            return Vec::new();
        }
        let ncell = u16_at(&a, base + 3).min((n - 8) / 6);
        let mut out = vec![u32_at(&a, base + 8) as i64];
        for i in 0..ncell {
            let p = base + 12 + i * 2;
            if p > n {
                continue;
            }
            let off = u16_at(&a, p);
            if off <= n {
                out.push(u32_at(&a, off) as i64);
            }
        }
        out
    }

    /// `sqlite_dbdata` rows for page `pgno` (`dbdataNext`).
    fn dbdata(&self, pgno: i64) -> Vec<DataRow> {
        let mut rows = Vec::new();
        let Some((a, n)) = self.load(pgno) else {
            return rows;
        };
        if n < 256 {
            return rows;
        }
        let base = if pgno == 1 { 100 } else { 0 };
        let (has_rowid, nptr) = match a[base] {
            0x02 => (false, 4),
            0x0a => (false, 0),
            0x0d => (true, 0),
            _ => return rows,
        };
        let ncell = u16_at(&a, base + 3).min((n - 8) / 6);
        let u = n as i64;
        for cell in 0..ncell {
            let cell_ptr = base + 8 + nptr + cell * 2;
            if cell_ptr > n {
                break;
            }
            let mut off = u16_at(&a, cell_ptr) + nptr;
            if off > n || off <= cell_ptr {
                break;
            }
            let (mut npayload, k) = varint32(&a, off);
            off += k;
            if npayload > 0x7fff_ff00 {
                npayload &= 0x3fff;
            }
            if npayload == 0 {
                npayload = 1;
            }
            let mut intkey = 0;
            if has_rowid && off < n {
                let (v, k) = varint(&a, off);
                intkey = v;
                off += k;
            }
            let x = if has_rowid {
                u - 35
            } else {
                ((u - 12) * 64 / 255) - 23
            };
            let nlocal = if npayload <= x {
                npayload
            } else {
                let m = ((u - 12) * 32 / 255) - 23;
                let kk = m + ((npayload - m) % (u - 4));
                if kk <= x { kk } else { m }
            };
            if nlocal < 0 || nlocal as usize + off > n {
                break;
            }
            let nlocal = nlocal as usize;
            let mut rec: Vec<u8> = a[off..off + nlocal].to_vec();
            off += nlocal;
            let mut nrec = npayload;
            if npayload > nlocal as i64 {
                let mut rem = npayload - nlocal as i64;
                let mut ovfl = u32_at(&a, off) as i64;
                while rem > 0 {
                    let Some((o, _)) = self.load(ovfl) else {
                        break;
                    };
                    let ncopy = (u - 4).min(rem) as usize;
                    rec.extend_from_slice(&o[4..4 + ncopy]);
                    rem -= ncopy as i64;
                    ovfl = u32_at(&o, 0) as i64;
                }
                nrec -= rem;
            }
            let nrec = nrec as usize;
            rec.resize(nrec + PADDING, 0);
            let (mut nhdr, ihdr) = varint32(&rec, 0);
            if nhdr as usize > nrec {
                nhdr = 0;
            }
            let nhdr = nhdr as usize;
            let mut hdr = ihdr;
            let mut ptr = nhdr;
            let mut field: i64 = if has_rowid { -1 } else { 0 };
            let mut next_page = false;
            loop {
                if field > 0 {
                    if hdr >= nrec || field >= MX_FIELD {
                        next_page = true;
                        break;
                    }
                    let (t, k) = varint32(&rec, hdr);
                    hdr += k;
                    let sz = value_bytes(t as i32);
                    if nrec - ptr.min(nrec) < sz {
                        ptr = nrec;
                    } else {
                        ptr += sz;
                    }
                }
                if field < 0 {
                    rows.push((cell as i64, -1, RVal::Int(intkey)));
                } else if hdr < nhdr {
                    let v = if nrec >= ptr {
                        let (t, _) = varint32(&rec, hdr);
                        decode_value(self.enc, t as i32, &rec[ptr..nrec])
                    } else {
                        RVal::Null
                    };
                    rows.push((cell as i64, field, v));
                } else {
                    break;
                }
                field += 1;
            }
            if next_page {
                break;
            }
        }
        rows
    }

    /// The pages of the tree rooted at `root`, in the order the recursive
    /// `pages(page)` CTE yields them (a FIFO queue, duplicates dropped).
    fn tree(&self, root: i64) -> Vec<i64> {
        let mut seen: HashSet<i64> = HashSet::from([root]);
        let mut queue: VecDeque<i64> = VecDeque::from([root]);
        let mut out = Vec::new();
        while let Some(p) = queue.pop_front() {
            out.push(p);
            for c in self.dbptr(p) {
                if seen.insert(c) {
                    queue.push_back(c);
                }
            }
        }
        out
    }
}

/// A row of `recovery.schema`.
struct SchemaRow {
    ty: RVal,
    name: RVal,
    tbl_name: RVal,
    rootpage: RVal,
    sql: RVal,
}

/// `RecoverColumn`.
struct RCol {
    name: String,
    field: i64,
    bind: usize,
    ipk: bool,
}

/// `RecoverTable`.
struct RTable {
    /// The name in the output (`zTab`).
    name: String,
    root: i64,
    cols: Vec<RCol>,
    nfield: i64,
    rowid: Option<&'static str>,
}

/// The recovery state: the input pages, the scratch output database and the
/// SQL produced so far.
struct Recover<'a> {
    pages: Pages,
    out_db: Connection,
    sql: Vec<u8>,
    /// Scratch names standing in for reserved `sqlite_*` table names.
    alias: HashMap<String, String>,
    /// `sqlite_schema` names the scratch database lacks (virtual tables).
    extra_names: Vec<String>,
    tables: Vec<RTable>,
    lost_and_found: &'a str,
    rowids: bool,
    freelist_corrupt: bool,
}

impl Recover<'_> {
    /// `recoverSqlCallback` + `recoverSqlCb`.
    fn emit(&mut self, z: &[u8]) {
        let s = String::from_utf8_lossy(z).into_owned();
        let mut out = s.clone();
        append_completion(&mut out, &s, 0);
        // Keep the original bytes (the completion is plain ASCII).
        self.sql.extend_from_slice(z);
        self.sql.extend_from_slice(&out.as_bytes()[s.len()..]);
        self.sql.extend_from_slice(b";\n");
    }

    /// Run `sql` (its first statement) on the scratch output database, as
    /// `recoverOneStmt` does; on success return the text to report (trimmed
    /// of anything after the first statement).
    fn run_out(&mut self, sql: &str, name: Option<&str>) -> Option<String> {
        let (n, complete) = first_statement_len(sql);
        let stmt = &sql[..n];
        let ok = match self.out_db.execute(stmt) {
            Ok(_) => true,
            Err(e) => {
                // SQLite lets a writable_schema connection create the reserved
                // sqlite_* tables; graphitesql does not, so create a stand-in.
                let msg = e.to_string();
                match name {
                    Some(nm) if msg.contains("reserved for internal use") => {
                        let alias = format!("recover_alias_{}", self.alias.len());
                        match replace_name(stmt, nm, &alias) {
                            Some(s2) if self.out_db.execute(&s2).is_ok() => {
                                self.alias.insert(alias, nm.to_string());
                                true
                            }
                            _ => false,
                        }
                    }
                    _ => false,
                }
            }
        };
        if !ok {
            return None;
        }
        if complete && n < sql.len() {
            let t = sql[..n].trim_end_matches(|c: char| c == ';' || c <= ' ');
            Some(t.to_string())
        } else {
            Some(sql.to_string())
        }
    }

    fn out_name(&self, scratch: &str) -> String {
        self.alias
            .get(scratch)
            .cloned()
            .unwrap_or_else(|| scratch.to_string())
    }

    /// `recoverCacheSchema`.
    fn read_schema(&self) -> Vec<SchemaRow> {
        let pages: BTreeSet<i64> = self.pages.tree(1).into_iter().collect();
        let mut out = Vec::new();
        for pg in pages {
            let mut cur: Option<(i64, [RVal; 5])> = None;
            let flush = |cur: &mut Option<(i64, [RVal; 5])>, out: &mut Vec<SchemaRow>| {
                if let Some((_, [ty, name, tbl_name, rootpage, sql])) = cur.take() {
                    out.push(SchemaRow {
                        ty,
                        name,
                        tbl_name,
                        rootpage,
                        sql,
                    });
                }
            };
            for (cell, field, v) in self.pages.dbdata(pg) {
                if cur.as_ref().is_none_or(|(c, _)| *c != cell) {
                    flush(&mut cur, &mut out);
                    cur = Some((
                        cell,
                        [RVal::Null, RVal::Null, RVal::Null, RVal::Null, RVal::Null],
                    ));
                }
                if (0..5).contains(&field)
                    && let Some((_, vals)) = cur.as_mut()
                {
                    vals[field as usize] = v;
                }
            }
            flush(&mut cur, &mut out);
        }
        out
    }

    /// `recoverAddTable`.
    fn add_table(&mut self, scratch: &str, root: i64) {
        let Ok(info) = self
            .out_db
            .query(&format!("PRAGMA main.table_xinfo({})", q(Some(scratch))))
        else {
            return;
        };
        let mut ipk: i64 = -1;
        let mut bind = 1;
        let mut field = 0;
        let mut cols = Vec::new();
        for (i, r) in info.rows.iter().enumerate() {
            let pkf = int_of(r.get(5));
            let name = text_of(r.get(1));
            let ty = text_of(r.get(2));
            let hidden = int_of(r.get(6));
            if ipk == -1 && pkf == 1 && ty.eq_ignore_ascii_case("integer") {
                ipk = i as i64;
            }
            if pkf > 1 {
                ipk = -2;
            }
            let f = if hidden == 2 {
                -1
            } else {
                field += 1;
                field - 1
            };
            let b = if hidden != 2 && hidden != 3 {
                bind += 1;
                bind - 1
            } else {
                0
            };
            cols.push(RCol {
                name,
                field: f,
                bind: b,
                ipk: false,
            });
        }
        let mut nfield = field;
        let mut intkey = true;
        // A WITHOUT ROWID table's fields follow its primary-key index.
        let wr = first_int(
            &self.out_db,
            &format!(
                "SELECT count(*) FROM pragma_table_list WHERE schema='main' AND wr AND name={}",
                q(Some(scratch))
            ),
        ) > 0;
        if wr {
            let pk_index = first_text(
                &self.out_db,
                &format!(
                    "SELECT name FROM pragma_index_list({}) WHERE origin='pk'",
                    q(Some(scratch))
                ),
            );
            if let Some(ix) = pk_index
                && let Ok(x) = self
                    .out_db
                    .query(&format!("PRAGMA main.index_xinfo({})", q(Some(&ix))))
            {
                for r in &x.rows {
                    let f = int_of(r.first());
                    let c = int_of(r.get(1));
                    if intkey {
                        for col in cols.iter_mut() {
                            col.field = -1;
                        }
                        intkey = false;
                    }
                    if let Some(col) = cols.get_mut(c as usize)
                        && col.field < 0
                    {
                        col.field = f;
                    }
                    nfield = f + 1;
                    ipk = -2;
                }
            }
        }
        if ipk >= 0
            && first_int(
                &self.out_db,
                &format!(
                    "SELECT count(*) FROM pragma_index_list({}, 'main') WHERE origin='pk'",
                    q(Some(scratch))
                ),
            ) > 0
        {
            ipk = -1;
        }
        let mut rowid = None;
        if ipk >= 0 {
            cols[ipk as usize].ipk = true;
        } else if intkey {
            rowid = ["_rowid_", "rowid", "oid"]
                .into_iter()
                .find(|r| !cols.iter().any(|c| c.name.eq_ignore_ascii_case(r)));
        }
        self.tables.push(RTable {
            name: self.out_name(scratch),
            root,
            cols,
            nfield,
            rowid,
        });
    }

    /// The last table created in the scratch database.
    fn last_table(&self) -> Option<String> {
        // With a stand-in for sqlite_sequence, an AUTOINCREMENT table makes
        // graphitesql create the real one too; SQLite would have reused the
        // existing table.
        let seq_aliased = self
            .alias
            .values()
            .any(|v| v.eq_ignore_ascii_case("sqlite_sequence"));
        first_text(
            &self.out_db,
            if seq_aliased {
                "SELECT name FROM sqlite_schema WHERE type='table' AND name<>'sqlite_sequence' \
                 ORDER BY rowid DESC LIMIT 1"
            } else {
                "SELECT name FROM sqlite_schema WHERE type='table' ORDER BY rowid DESC LIMIT 1"
            },
        )
    }

    /// `recoverWriteSchema1`: tables (sqlite_sequence first) and UNIQUE
    /// indexes.
    fn write_schema1(&mut self, schema: &[SchemaRow]) {
        let mut sel: Vec<(bool, bool, &SchemaRow)> = Vec::new();
        for r in schema {
            let sql = r.sql.text();
            let tbl = r.ty.is_text("table");
            let is_virtual = sql
                .as_deref()
                .is_some_and(|s| str_like("create virtual%", s));
            let is_index =
                r.ty.is_text("index") && sql.as_deref().is_some_and(|s| str_like("%unique%", s));
            if (tbl || is_index) && sql.as_deref().is_some_and(|s| str_glob("CREATE *", s)) {
                sel.push((tbl, is_virtual, r));
            }
        }
        sel.sort_by_key(|(tbl, _, r)| (!*tbl, !r.name.is_text("sqlite_sequence")));
        for (tbl, is_virtual, r) in sel {
            let root = r.rootpage.int();
            let name = r.name.text();
            let mut sql = r.sql.text().unwrap_or_default();
            let res = if is_virtual {
                sql = format!(
                    "INSERT INTO sqlite_schema VALUES('table', {0}, {0}, 0, {1})",
                    q(name.as_deref()),
                    q(Some(&sql))
                );
                // Written straight into sqlite_schema (not run).
                if let Some(n) = &name {
                    self.extra_names.push(n.clone());
                }
                Some(sql.clone())
            } else {
                self.run_out(&sql, name.as_deref())
            };
            if let Some(text) = res {
                self.emit(text.as_bytes());
                if tbl
                    && !is_virtual
                    && let Some(t) = self.last_table()
                {
                    self.add_table(&t, root);
                }
            }
        }
    }

    /// `recoverWriteSchema2`: views, triggers and the other indexes.
    fn write_schema2(&mut self, schema: &[SchemaRow]) {
        for r in schema {
            let Some(sql) = r.sql.text() else { continue };
            let ty_ok = !r.ty.is_text("table") && !matches!(r.ty, RVal::Null);
            let not_unique_index = !r.ty.is_text("index") || !str_like("%unique%", &sql);
            if ty_ok
                && not_unique_index
                && str_glob("CREATE *", &sql)
                && let Some(text) = self.run_out(&sql, r.name.text().as_deref())
            {
                self.emit(text.as_bytes());
            }
        }
    }

    /// `recoverWriteDataStep` for every table.
    fn write_data(&mut self, schema: &[SchemaRow]) {
        let mut roots: Vec<(bool, i64)> = schema
            .iter()
            .filter(|r| {
                r.ty.is_text("table")
                    && r.sql
                        .text()
                        .is_some_and(|s| !str_like("create virtual%", &s))
            })
            .map(|r| (r.tbl_name.is_text("sqlite_sequence"), r.rootpage.int()))
            .collect();
        roots.sort_by_key(|(seq, _)| *seq);
        let mut rowid: i64 = 0;
        for (_, root) in roots {
            // `recoverFindTable`: the most recently added table on that root.
            let Some(ti) = self.tables.iter().rposition(|t| t.root == root) else {
                continue;
            };
            if self.tables[ti].name.eq_ignore_ascii_case("sqlite_sequence") {
                self.emit(b"DELETE FROM sqlite_sequence");
            }
            let nfield_tab = self.tables[ti].nfield;
            let mut vals: Vec<RVal> = Vec::new();
            let mut nval: i64 = 0;
            let mut have_rowid = false;
            let mut prev: (i64, i64) = (-1, -1);
            let mut rows: Vec<(i64, i64, i64, RVal)> = Vec::new();
            for pg in self.pages.tree(root) {
                for (cell, field, v) in self.pages.dbdata(pg) {
                    rows.push((pg, cell, field, v));
                }
            }
            rows.push((0, 0, 0, RVal::Int(0)));
            for (page, cell, field, v) in rows {
                if prev != (page, cell) {
                    if nval > 0 {
                        let line =
                            self.insert_line(ti, &vals, nval, have_rowid.then_some(rowid), rowid);
                        self.emit(&line);
                    }
                    vals.clear();
                    nval = -1;
                    have_rowid = false;
                }
                if page != 0 {
                    if field < 0 {
                        rowid = v.int();
                        nval = 0;
                        have_rowid = true;
                    } else if field < nfield_tab {
                        vals.resize(field as usize, RVal::Null);
                        vals.push(v);
                        nval = field + 1;
                    } else if nfield_tab == 0 {
                        nval = 0;
                    }
                    prev = (page, cell);
                }
            }
        }
    }

    /// The `INSERT OR IGNORE` statement for one recovered row
    /// (`recoverInsertStmt` in SQL mode, evaluated).
    fn insert_line(
        &self,
        ti: usize,
        vals: &[RVal],
        nval: i64,
        rowid: Option<i64>,
        last_rowid: i64,
    ) -> Vec<u8> {
        let t = &self.tables[ti];
        let mut cols = format!("INSERT OR IGNORE INTO {}(", q(Some(&t.name)));
        let mut binds: Vec<Vec<u8>> = Vec::new();
        let mut sep = "";
        if let Some(r) = t.rowid {
            cols.push_str(r);
            let v = match rowid {
                Some(id) if self.rowids => RVal::Int(id),
                _ => RVal::Null,
            };
            binds.push(v.quote());
            sep = ", ";
        }
        for c in &t.cols {
            if c.bind > 0 && (c.field < nval || c.ipk) {
                cols.push_str(sep);
                cols.push_str(&q(Some(&c.name)));
                let v = if c.ipk {
                    RVal::Int(last_rowid)
                } else {
                    vals.get(c.field as usize).cloned().unwrap_or(RVal::Null)
                };
                binds.push(escape_crlf(v.quote()));
                sep = ", ";
            }
        }
        let mut out = cols.into_bytes();
        out.extend_from_slice(b") VALUES (");
        out.extend_from_slice(&binds.join(&b", "[..]));
        out.push(b')');
        out
    }

    /// The pages reachable from page 1 and every schema root, plus (unless
    /// the freelist is presumed corrupt) the freelist (`recoverLostAndFound1`).
    fn used_pages(&self, schema: &[SchemaRow]) -> HashSet<i64> {
        let mut roots = vec![1i64];
        for r in schema {
            let rp = match &r.rootpage {
                RVal::Null => continue,
                v => v.int(),
            };
            if rp > 0 {
                roots.push(rp);
            }
        }
        let mut used: HashSet<i64> = HashSet::new();
        let mut queue: VecDeque<i64> = VecDeque::new();
        for r in roots {
            if used.insert(r) {
                queue.push_back(r);
            }
        }
        while let Some(p) = queue.pop_front() {
            for c in self.pages.dbptr(p) {
                if used.insert(c) {
                    queue.push_back(c);
                }
            }
        }
        if !self.freelist_corrupt {
            let get = |pg: i64| self.pages.load(pg).map(|(a, n)| a[..n].to_vec());
            let read_i32 = |d: &[u8], i: i64| -> Option<i64> {
                let i = (i & 0xFFFF) as usize;
                d.get(i * 4..i * 4 + 4)
                    .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as i64)
            };
            let mut trunks: Vec<i64> = Vec::new();
            let mut seen = HashSet::new();
            let mut next = get(1).and_then(|d| read_i32(&d, 8));
            while let Some(t) = next.filter(|&x| x > 0) {
                if !seen.insert(t) {
                    break;
                }
                trunks.push(t);
                next = get(t).and_then(|d| read_i32(&d, 0));
            }
            for t in trunks {
                let Some(d) = get(t) else { continue };
                used.insert(t);
                let n = read_i32(&d, 1).map(|c| (c - 1).min(16384)).unwrap_or(-1);
                let mut k = n;
                while k >= 0 {
                    if let Some(p) = read_i32(&d, 2 + k) {
                        used.insert(p);
                    }
                    k -= 1;
                }
            }
        }
        used
    }

    /// `recoverLostAndFound[123]`.
    fn lost_and_found(&mut self, schema: &[SchemaRow]) {
        let npg = self.pages.npg;
        let used_set = self.used_pages(schema);
        // `recoverBitmapQuery`: a page out of range counts as used.
        let used = |pg: i64| pg < 1 || pg > npg || used_set.contains(&pg);
        let mut map: HashMap<i64, Option<i64>> = HashMap::new();
        let mut max_field: i64 = 0;
        let max_of = |pages: &Pages, pg: i64| -> i64 {
            pages
                .dbdata(pg)
                .iter()
                .map(|(_, f, _)| *f + 1)
                .max()
                .unwrap_or(0)
        };
        for pg in 1..=npg {
            for child in self.pages.dbptr(pg) {
                let child = child as i32 as i64;
                if !used(child) {
                    map.entry(child).or_insert(Some(pg));
                    max_field = max_field.max(max_of(&self.pages, child));
                }
            }
        }
        for pg in 1..=npg {
            if !used(pg) {
                map.entry(pg).or_insert(None);
                max_field = max_field.max(max_of(&self.pages, pg));
            }
        }
        if max_field <= 0 {
            return;
        }
        // The table name: the configured one, else NAME_0, NAME_1, ...
        let taken = |me: &Self, n: &str| {
            first_int(
                &me.out_db,
                &format!(
                    "SELECT count(*) FROM sqlite_schema WHERE name={}",
                    q(Some(n))
                ),
            ) > 0
                || me.extra_names.iter().any(|x| x == n)
        };
        let mut tab = None;
        for ii in -1..1000 {
            let n = if ii < 0 {
                self.lost_and_found.to_string()
            } else {
                format!("{}_{ii}", self.lost_and_found)
            };
            if !taken(self, &n) {
                tab = Some(n);
                break;
            }
        }
        let Some(tab) = tab else {
            eprintln!(
                "sql error: failed to create {} output table (1)",
                self.lost_and_found
            );
            return;
        };
        let mut create = format!("CREATE TABLE {tab}(");
        let mut sep = "rootpgno INTEGER, pgno INTEGER, nfield INTEGER, id INTEGER, ";
        for i in 0..max_field {
            create.push_str(&format!("{sep}c{i}"));
            sep = ", ";
        }
        create.push(')');
        let _ = self.out_db.execute(&create);
        self.emit(create.as_bytes());
        for pg in 1..=npg {
            if used(pg) {
                continue;
            }
            // Follow the parent links to the page with no parent.
            let mut root = pg;
            let mut seen = HashSet::from([pg]);
            let mut cur = pg;
            loop {
                match map.get(&cur) {
                    Some(None) => {
                        root = cur;
                        break;
                    }
                    Some(Some(p)) if seen.insert(*p) => cur = *p,
                    _ => break,
                }
            }
            let mut vals: Vec<RVal> = Vec::new();
            let mut nval: i64 = -1;
            let mut id: Option<i64> = None;
            let mut prev_cell = 0;
            let mut rows = self.pages.dbdata(pg);
            rows.push((-1, -1, RVal::Int(-1)));
            for (cell, field, v) in rows {
                if prev_cell != cell && nval >= 0 {
                    let mut line =
                        format!("INSERT INTO {tab} VALUES({root}, {pg}, {nval}, ").into_bytes();
                    line.extend_from_slice(&id.map_or(RVal::Null, RVal::Int).quote());
                    for i in 0..max_field {
                        line.extend_from_slice(b", ");
                        let v = if i < nval {
                            vals.get(i as usize).cloned().unwrap_or(RVal::Null)
                        } else {
                            RVal::Null
                        };
                        line.extend_from_slice(&v.quote());
                    }
                    line.push(b')');
                    self.emit(&line);
                    vals.clear();
                    id = None;
                    nval = -1;
                }
                if cell < 0 {
                    break;
                }
                if field < 0 {
                    id = Some(v.int());
                    nval = 0;
                } else if field < max_field {
                    vals.resize(field as usize, RVal::Null);
                    vals.push(v);
                    nval = field + 1;
                }
                prev_cell = cell;
            }
        }
    }
}

/// Replace the first occurrence of object name `name` (bare or quoted) in a
/// `CREATE` statement with `alias`.
fn replace_name(sql: &str, name: &str, alias: &str) -> Option<String> {
    let lower = sql.to_ascii_lowercase();
    let pos = lower.find(&name.to_ascii_lowercase())?;
    let (mut start, mut end) = (pos, pos + name.len());
    let b = sql.as_bytes();
    if start > 0 && end < b.len() && matches!(b[start - 1], b'"' | b'`' | b'[' | b'\'') {
        start -= 1;
        end += 1;
    }
    Some(format!("{}\"{alias}\"{}", &sql[..start], &sql[end..]))
}

fn int_of(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Integer(i)) => *i,
        Some(Value::Real(r)) => *r as i64,
        Some(Value::Text(t)) => leading_int(t.as_str()).unwrap_or(0),
        _ => 0,
    }
}

impl Shell {
    /// `.recover ?OPTIONS?` (`recoverDatabaseCmd`).
    pub(crate) fn dot_cmd_recover(&mut self, conn: &mut Connection, args: &[String]) -> i32 {
        let mut laf = String::from("lost_and_found");
        let mut freelist = true;
        let mut rowids = true;
        let mut unsafe_ = false;
        let mut i = 1;
        while i < args.len() {
            let z = args[i].as_str();
            if option_match(z, "ignore-freelist") {
                freelist = false;
            } else if option_match(z, "recovery-db") || option_match(z, "lost-and-found") {
                if i + 1 >= args.len() {
                    self.dot_cmd_error(Some(i), Some("missing argument"), None);
                    return 1;
                }
                i += 1;
                if option_match(z, "lost-and-found") {
                    laf = args[i].clone();
                }
            } else if option_match(z, "no-rowids") {
                rowids = false;
            } else if option_match(z, "unsafe") {
                unsafe_ = true;
            } else {
                self.dot_cmd_error(
                    Some(i),
                    Some("unknown mode"),
                    Some("Use \".help .recover\" for more info"),
                );
                return 1;
            }
            i += 1;
        }
        let mut head = String::from(".dbconfig defensive off\n");
        if !unsafe_ {
            head.push_str(".safe\n");
        }
        let _ = self.out.write_all(head.as_bytes());
        let bytes = match conn.serialize() {
            Ok(b) if !b.is_empty() => Some(b),
            _ => std::fs::read(&self.filename).ok(),
        };
        let Some(pages) = bytes.and_then(Pages::new) else {
            eprintln!("sql error: file is not a database (26)");
            return 1;
        };
        let Ok(out_db) = Connection::open_memory() else {
            return 1;
        };
        let mut r = Recover {
            pages,
            out_db,
            sql: Vec::new(),
            alias: HashMap::new(),
            extra_names: Vec::new(),
            tables: Vec::new(),
            lost_and_found: &laf,
            rowids,
            freelist_corrupt: freelist,
        };
        r.emit(b"BEGIN");
        r.emit(b"PRAGMA writable_schema = on");
        r.emit(b"PRAGMA foreign_keys = off");
        // recoverTransferSettings: from the database header.
        let d = &r.pages.data;
        let be32 = |i: usize| u32::from_be_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
        let enc = match be32(56) {
            2 => "UTF-16le",
            3 => "UTF-16be",
            _ => "UTF-8",
        };
        let auto_vacuum = if be32(52) == 0 {
            0
        } else if be32(64) != 0 {
            2
        } else {
            1
        };
        let settings = [
            format!("PRAGMA encoding = '{enc}'"),
            format!("PRAGMA page_size = '{}'", r.pages.pgsz),
            format!("PRAGMA auto_vacuum = '{auto_vacuum}'"),
            format!("PRAGMA user_version = '{}'", be32(60) as i32),
            format!("PRAGMA application_id = '{}'", be32(68) as i32),
        ];
        for s in settings {
            r.emit(s.as_bytes());
        }
        let schema = r.read_schema();
        r.write_schema1(&schema);
        r.write_data(&schema);
        r.lost_and_found(&schema);
        r.write_schema2(&schema);
        r.emit(b"PRAGMA writable_schema = off");
        r.emit(b"COMMIT");
        let _ = self.out.write_all(&r.sql);
        0
    }
}
