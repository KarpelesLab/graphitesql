//! `zipfile` (ext/misc/zipfile.c): the virtual table reading and writing ZIP
//! archives — `SELECT * FROM zipfile('x.zip')` (or of a blob), and
//! `CREATE VIRTUAL TABLE t USING zipfile('x.zip')` with INSERT / UPDATE /
//! DELETE. Needs `std` (the filesystem); registered on a connection by
//! [`Connection::register_shell_modules`](crate::Connection::register_shell_modules)
//! with filesystem access, like the `sqlite3` shell (not under `--safe`).
//!
//! A port of the C module: the same records (`crate::util::zip`), the same
//! zlib-identical deflate (`crate::util::deflate`), the same write
//! transaction (new entries are appended to the archive as they are
//! written; the central directory is rewritten at commit — and, as in C, at
//! rollback) and the same error messages. `zipfile_cds(z)` is its
//! `xFindFunction` overload.

use crate::error::{Error, Result};
use crate::util::deflate;
use crate::util::zip::{self, Cds, Eocd};
use crate::value::Value;
use crate::vm::codegen::vtab::*;
use crate::vm::schema::{OE_IGNORE, OE_REPLACE};
use crate::vm::vdbe::mem::Mem;
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::{Rc, Weak};
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

/// `ZIPFILE_SCHEMA`.
const ZIPFILE_SCHEMA: &str =
    "CREATE TABLE y(name PRIMARY KEY,mode,mtime,sz,rawdata,data,method,z HIDDEN) WITHOUT ROWID;";
/// `ZIPFILE_F_COLUMN_IDX`.
const ZIPFILE_F_COLUMN_IDX: i32 = 7;

/// The module (`zipfileModule`): `CREATE VIRTUAL TABLE … USING zipfile`.
pub(crate) const ZIPFILE_MODULE: VtabModuleDef = VtabModuleDef {
    name: "zipfile",
    x_connect: zipfile_connect,
    b_constraint: false,
    e_vtab_risk: SQLITE_VTABRISK_HIGH,
};

/// `zipfileDequote`.
fn dequote(z: &str) -> String {
    let b = z.as_bytes();
    let Some(&q0) = b.first() else {
        return String::new();
    };
    if !matches!(q0, b'"' | b'\'' | b'`' | b'[') {
        return String::from(z);
    }
    let q = if q0 == b'[' { b']' } else { q0 };
    let mut out = Vec::new();
    let mut i = 1;
    while i < b.len() {
        let c = b[i];
        i += 1;
        if c == q {
            if b.get(i) != Some(&q) {
                break;
            }
            i += 1;
        }
        out.push(c);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `zipfileConnect` (also `xCreate`).
pub(crate) fn zipfile_connect(a: &VtabArgs<'_>) -> Result<VtabConnect> {
    let argc = 3 + a.args.len();
    if (!a.z_tab.eq_ignore_ascii_case("zipfile") && argc < 4) || argc > 4 {
        return Err(Error::Error(String::from(
            "zipfile constructor requires one argument",
        )));
    }
    let z_file = a.args.first().map(|s| dequote(s.trim()));
    Ok(VtabConnect::new(
        String::from(ZIPFILE_SCHEMA),
        Box::new(ZipfileVtab {
            tab: Rc::new(RefCell::new({
                let mut t = Tab::default();
                t.z_file = z_file;
                t
            })),
        }),
    ))
}

/// The eponymous `zipfile` (`SELECT * FROM zipfile(...)`).
pub(crate) fn zipfile_connect_eponymous() -> VtabConnect {
    VtabConnect::new(
        String::from(ZIPFILE_SCHEMA),
        Box::new(ZipfileVtab {
            tab: Rc::new(RefCell::new(Tab::default())),
        }),
    )
}

/// `ZipfileEntry`.
#[derive(Debug)]
struct Entry {
    /// `cds`.
    cds: Cds,
    /// `mUnixTime`.
    m_unix_time: u32,
    /// `aExtra`: the extra field and comment of an entry read from an
    /// archive (`None` for a new one).
    a_extra: Option<Vec<u8>>,
    /// `iDataOff`.
    i_data_off: i64,
    /// `aData`: the compressed data of an entry of an in-memory archive.
    a_data: Option<Vec<u8>>,
    /// `pNext`.
    next: RefCell<Option<ERef>>,
}

type ERef = Rc<Entry>;

/// Free a list without recursing through `next` (`zipfileEntryFree` loop).
fn free_list(mut head: Option<ERef>) {
    while let Some(e) = head {
        head = e.next.borrow_mut().take();
    }
}

/// `ZipfileTab` (the parts other than the module glue).
#[derive(Debug, Default)]
struct Tab {
    /// `zFile`.
    z_file: Option<String>,
    /// `pCsrList`, newest first.
    csrs: Vec<Weak<RefCell<Csr>>>,
    /// `iNextCsrid`.
    i_next_csrid: i64,
    /// `pFirstEntry`.
    first: Option<ERef>,
    /// `pLastEntry`.
    last: Option<ERef>,
    /// `pWriteFd`.
    write_fd: Option<File>,
    /// `szCurrent`.
    sz_current: i64,
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.last = None;
        free_list(self.first.take());
    }
}

/// `ZipfileCsr`.
#[derive(Debug, Default)]
struct Csr {
    /// `iId`.
    id: i64,
    /// `bEof`.
    b_eof: bool,
    /// `bNoop`.
    b_noop: bool,
    /// `pFile`.
    file: Option<File>,
    /// `iNextOff`.
    i_next_off: i64,
    /// `eocd`.
    eocd: Eocd,
    /// `pFreeEntry`.
    free_entry: Option<ERef>,
    /// `pCurrent`.
    current: Option<ERef>,
}

impl Drop for Csr {
    fn drop(&mut self) {
        self.current = None;
        free_list(self.free_entry.take());
    }
}

/// An error left in `pVtab->zErrMsg` with `SQLITE_ERROR`.
fn err(m: impl Into<String>) -> Error {
    Error::Error(m.into())
}

/// `zipfileCorrupt`.
fn corrupt() -> Error {
    Error::Corrupt(String::from("zip archive is corrupt"))
}

/// `zipfileReadData`.
fn read_data(f: &mut File, n: usize, off: i64) -> Result<Vec<u8>> {
    let mut buf = alloc::vec![0u8; n];
    let ok = f.seek(SeekFrom::Start(off.max(0) as u64)).is_ok() && f.read_exact(&mut buf).is_ok();
    if !ok {
        return Err(err("error in fread()"));
    }
    Ok(buf)
}

/// Where the records come from: an in-memory archive or a file.
enum Src<'a> {
    Blob(&'a [u8]),
    File(&'a mut File),
}

/// `zipfileReadEOCD`.
fn read_eocd(src: &mut Src<'_>) -> Result<Eocd> {
    let tail: Vec<u8>;
    let a: &[u8] = match src {
        Src::File(f) => {
            let sz = match f.seek(SeekFrom::End(0)) {
                Ok(s) => s as i64,
                Err(_) => return Err(err("cannot determine the size of the archive")),
            };
            if sz == 0 {
                return Ok(Eocd::default());
            }
            let n = (sz as usize).min(zip::BUFFER_SIZE);
            tail = read_data(f, n, sz - n as i64)?;
            &tail
        }
        Src::Blob(b) => {
            let n = b.len().min(zip::BUFFER_SIZE);
            &b[b.len() - n..]
        }
    };
    zip::find_eocd(a).ok_or_else(|| err("cannot find end of central directory record"))
}

/// `zipfileGetEntry`: the entry whose central directory record is at
/// `i_off`.
fn get_entry(src: &mut Src<'_>, i_off: i64) -> Result<ERef> {
    let fixed: Vec<u8> = match src {
        Src::File(f) => read_data(f, zip::CDS_FIXED_SZ, i_off)?,
        Src::Blob(b) => {
            if i_off + zip::CDS_FIXED_SZ as i64 > b.len() as i64 {
                return Err(corrupt());
            }
            b[i_off as usize..i_off as usize + zip::CDS_FIXED_SZ].to_vec()
        }
    };
    let n_file = zip::get_u16(&fixed[zip::CDS_NFILE_OFF..]) as usize;
    let n_extra = zip::get_u16(&fixed[zip::CDS_NFILE_OFF + 2..]) as usize
        + zip::get_u16(&fixed[zip::CDS_NFILE_OFF + 4..]) as usize;
    let Some(mut cds) = zip::read_cds(&fixed) else {
        return Err(err(format!("failed to read CDS at offset {i_off}")));
    };
    let var: Vec<u8> = match src {
        Src::File(f) => read_data(f, n_extra + n_file, i_off + zip::CDS_FIXED_SZ as i64)?,
        Src::Blob(b) => {
            let s = i_off as usize + zip::CDS_FIXED_SZ;
            if s + n_file + n_extra > b.len() {
                return Err(corrupt());
            }
            b[s..s + n_file + n_extra].to_vec()
        }
    };
    cds.file = var[..n_file].to_vec();
    let a_extra = var[n_file..].to_vec();
    let m_unix_time = zip::scan_extra(&var[n_file..n_file + (cds.n_extra as usize).min(n_extra)])
        .unwrap_or_else(|| zip::dos_to_unix(&cds));
    // The local file header, for the data offset.
    let lfh_err = |e: Error, off: u32| -> Error {
        let m = format!("failed to read LFH at offset {}", off as i32);
        match e {
            e if e.is_corrupt() => Error::Corrupt(m),
            _ => Error::Error(m),
        }
    };
    let off = cds.offset;
    let lfh: Result<Vec<u8>> = match src {
        Src::File(f) => read_data(f, zip::LFH_FIXED_SZ, off as i64),
        Src::Blob(b) => {
            if off as usize + zip::LFH_FIXED_SZ > b.len() {
                Err(corrupt())
            } else {
                Ok(b[off as usize..off as usize + zip::LFH_FIXED_SZ].to_vec())
            }
        }
    };
    let lfh = lfh.map_err(|e| lfh_err(e, off))?;
    let Some((l_file, l_extra)) = zip::read_lfh(&lfh) else {
        return Err(lfh_err(err(""), off));
    };
    let i_data_off = off as i64 + zip::LFH_FIXED_SZ as i64 + l_file as i64 + l_extra as i64;
    let mut a_data = None;
    if let Src::Blob(b) = src
        && cds.sz_compressed != 0
    {
        let end = i_data_off + cds.sz_compressed as i64;
        if end > b.len() as i64 {
            return Err(corrupt());
        }
        a_data = Some(b[i_data_off as usize..end as usize].to_vec());
    }
    Ok(Rc::new(Entry {
        cds,
        m_unix_time,
        a_extra: Some(a_extra),
        i_data_off,
        a_data,
        next: RefCell::new(None),
    }))
}

impl Tab {
    /// `zipfileAddEntry`: append `new`, or insert it before `before`.
    fn add_entry(&mut self, before: Option<&ERef>, new: ERef) {
        match before {
            None => {
                match &self.last {
                    None => self.first = Some(Rc::clone(&new)),
                    Some(l) => *l.next.borrow_mut() = Some(Rc::clone(&new)),
                }
                self.last = Some(new);
            }
            Some(b) => {
                *new.next.borrow_mut() = Some(Rc::clone(b));
                if self.first.as_ref().is_some_and(|f| Rc::ptr_eq(f, b)) {
                    self.first = Some(new);
                    return;
                }
                let mut p = self.first.clone();
                while let Some(e) = p {
                    let nx = e.next.borrow().clone();
                    if nx.as_ref().is_some_and(|n| Rc::ptr_eq(n, b)) {
                        *e.next.borrow_mut() = Some(new);
                        return;
                    }
                    p = nx;
                }
            }
        }
    }

    /// `zipfileRemoveEntryFromList`.
    fn remove_entry(&mut self, old: &ERef) {
        if self.first.as_ref().is_some_and(|f| Rc::ptr_eq(f, old)) {
            self.first = old.next.borrow().clone();
            if self.last.as_ref().is_some_and(|l| Rc::ptr_eq(l, old)) {
                self.last = None;
            }
        } else {
            let mut p = self.first.clone();
            while let Some(e) = p {
                let nx = e.next.borrow().clone();
                if nx.as_ref().is_some_and(|n| Rc::ptr_eq(n, old)) {
                    *e.next.borrow_mut() = old.next.borrow().clone();
                    if self.last.as_ref().is_some_and(|l| Rc::ptr_eq(l, old)) {
                        self.last = Some(e);
                    }
                    break;
                }
                p = nx;
            }
        }
        *old.next.borrow_mut() = None;
    }

    /// `zipfileLoadDirectory` (from the write file, or from a blob).
    fn load_directory(&mut self, blob: Option<&[u8]>) -> Result<()> {
        let mut fd = self.write_fd.take();
        let r = (|| {
            let mut src = match (blob, fd.as_mut()) {
                (Some(b), _) => Src::Blob(b),
                (None, Some(f)) => Src::File(f),
                (None, None) => return Ok(()),
            };
            let eocd = read_eocd(&mut src)?;
            let mut i_off = eocd.offset as i64;
            for _ in 0..eocd.n_entry {
                let e = get_entry(&mut src, i_off)?;
                i_off += zip::CDS_FIXED_SZ as i64
                    + e.cds.n_extra as i64
                    + e.cds.n_file as i64
                    + e.cds.n_comment as i64;
                self.add_entry(None, e);
            }
            Ok(())
        })();
        self.write_fd = fd;
        r
    }

    /// `zipfileCleanupTransaction`.
    fn cleanup_transaction(&mut self) {
        for c in self.csrs.iter().filter_map(Weak::upgrade) {
            let mut c = c.borrow_mut();
            if c.file.is_none() && c.free_entry.is_none() {
                c.current = None;
                c.b_eof = true;
            }
        }
        self.write_fd = None;
        self.last = None;
        free_list(self.first.take());
        self.sz_current = 0;
    }

    /// `zipfileAppendData`.
    fn append_data(&mut self, a: &[u8]) -> Result<()> {
        if a.is_empty() {
            return Ok(());
        }
        let Some(f) = self.write_fd.as_mut() else {
            return Err(err("error in fwrite()"));
        };
        if f.write_all(a).is_err() {
            return Err(err("error in fwrite()"));
        }
        self.sz_current += a.len() as i64;
        Ok(())
    }

    /// `zipfileBegin`.
    fn begin(&mut self) -> Result<()> {
        let z = match &self.z_file {
            Some(z) if !z.is_empty() => z.clone(),
            _ => return Err(err("zipfile: missing filename")),
        };
        let f = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&z);
        let r = match f {
            Err(_) => Err(err(format!("zipfile: failed to open file {z} for writing"))),
            Ok(mut f) => {
                self.sz_current = f.seek(SeekFrom::End(0)).map_or(0, |s| s as i64);
                self.write_fd = Some(f);
                self.load_directory(None)
            }
        };
        if r.is_err() {
            self.cleanup_transaction();
        }
        r
    }

    /// `zipfileCommit` (and `zipfileRollback`).
    fn commit(&mut self) -> Result<()> {
        if self.write_fd.is_none() {
            return Ok(());
        }
        let i_offset = self.sz_current;
        let mut n_entry = 0u16;
        let mut rc = Ok(());
        let mut p = self.first.clone();
        while let Some(e) = p {
            if rc.is_err() {
                break;
            }
            let mut buf = Vec::new();
            zip::serialize_cds(&e.cds, e.a_extra.as_deref(), e.m_unix_time, &mut buf);
            rc = self.append_data(&buf);
            n_entry = n_entry.wrapping_add(1);
            p = e.next.borrow().clone();
        }
        let eocd = Eocd {
            disk: 0,
            first_disk: 0,
            n_entry,
            n_entry_total: n_entry,
            n_size: (self.sz_current - i_offset) as u32,
            offset: i_offset as u32,
        };
        let mut buf = Vec::new();
        zip::serialize_eocd(&eocd, &mut buf);
        let rc2 = self.append_data(&buf);
        self.cleanup_transaction();
        rc.and(rc2)
    }
}

/// `sqlite3_value_text` / `sqlite3_value_blob` of a `Mem` (`None` for NULL).
fn mem_bytes(m: &Mem) -> Option<Vec<u8>> {
    match m.to_value() {
        Value::Null => None,
        Value::Text(t) => Some(t.as_bytes().to_vec()),
        Value::Blob(b) => Some(b.to_vec()),
        v => Some(crate::exec::eval::to_text(&v).into_bytes()),
    }
}

/// Up to the first NUL (`strlen`).
fn c_str(z: &[u8]) -> &[u8] {
    z.iter().position(|&c| c == 0).map_or(z, |n| &z[..n])
}

/// `zipfileTime`: the current time as a 32-bit UNIX time.
fn zipfile_time() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as u32)
}

/// `zipfileGetTime`.
fn get_time(m: &Mem) -> u32 {
    if m.value_type() == 5 {
        return zipfile_time();
    }
    m.int_value() as u32
}

/// A connected `zipfile` table.
#[derive(Debug)]
struct ZipfileVtab {
    tab: Rc<RefCell<Tab>>,
}

impl VtabModule for ZipfileVtab {
    /// `zipfileBestIndex`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut idx = None;
        let mut unusable = false;
        for (i, c) in info.a_constraint.iter().enumerate() {
            if c.i_column != ZIPFILE_F_COLUMN_IDX {
                continue;
            }
            if !c.usable {
                unusable = true;
            } else if c.op == SQLITE_INDEX_CONSTRAINT_EQ {
                idx = Some(i);
            }
        }
        info.estimated_cost = 1000.0;
        if let Some(i) = idx {
            info.a_constraint_usage[i].argv_index = 1;
            info.a_constraint_usage[i].omit = true;
            info.idx_num = 1;
        } else if unusable {
            return Ok(BEST_INDEX_CONSTRAINT);
        }
        Ok(BEST_INDEX_OK)
    }

    /// `zipfileOpen`.
    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        let mut t = self.tab.borrow_mut();
        t.i_next_csrid += 1;
        let st = Rc::new(RefCell::new({
            let mut c = Csr::default();
            c.id = t.i_next_csrid;
            c
        }));
        t.csrs.retain(|w| w.strong_count() > 0);
        t.csrs.insert(0, Rc::downgrade(&st));
        Ok(Box::new(ZipfileCursor {
            st,
            tab: Rc::clone(&self.tab),
        }))
    }

    fn has_update(&self) -> bool {
        true
    }

    /// `zipfileUpdate`.
    fn update(&self, ctx: &mut VtabCtx<'_, '_>, argv: &mut [Mem]) -> Result<i64> {
        let mut tab = self.tab.borrow_mut();
        if tab.write_fd.is_none() {
            tab.begin()?;
        }
        let n_val = argv.len();
        let mut p_old: Option<ERef> = None;
        let mut b_update = false;
        if let Some(z_delete) = mem_bytes(&argv[0]) {
            let z_delete = c_str(&z_delete).to_vec();
            if n_val > 1
                && let Some(z_update) = mem_bytes(&argv[1])
                && !zip::same_path(&z_update, &z_delete)
            {
                b_update = true;
            }
            let mut p = tab.first.clone();
            loop {
                let Some(e) = p else {
                    return Ok(0);
                };
                if zip::same_path(&e.cds.file, &z_delete) {
                    p_old = Some(e);
                    break;
                }
                p = e.next.borrow().clone();
            }
        }

        let mut p_old2: Option<ERef> = None;
        if n_val > 1 {
            let mut rc: Option<Error> = None;
            if argv[5].value_type() != 5 {
                rc = Some(Error::Constraint(String::from("sz must be NULL")));
            }
            if argv[6].value_type() != 5 {
                rc = Some(Error::Constraint(String::from("rawdata must be NULL")));
            }
            if let Some(e) = rc {
                return Err(e);
            }
            let mut b_is_dir = false;
            let mut i_method = 0i32;
            let mut sz = 0i64;
            let mut data: Vec<u8> = Vec::new();
            let mut i_crc32 = 0u32;
            if argv[7].value_type() == 5 {
                b_is_dir = true;
            } else {
                let a_in = mem_bytes(&argv[7]).unwrap_or_default();
                let b_auto = argv[8].value_type() == 5;
                i_method = argv[8].int_value() as i32;
                sz = a_in.len() as i64;
                if i_method != 0 && i_method != 8 {
                    return Err(Error::Constraint(format!(
                        "unknown compression method: {i_method}"
                    )));
                }
                data = a_in;
                if b_auto || i_method != 0 {
                    let cmp = deflate::deflate_raw(&data, 9);
                    if i_method != 0 || cmp.len() < data.len() {
                        i_method = 8;
                        i_crc32 = deflate::crc32(0, &data);
                        data = cmp;
                    } else {
                        i_crc32 = deflate::crc32(0, &data);
                    }
                } else {
                    i_crc32 = deflate::crc32(0, &data);
                }
            }
            let mode_text = mem_bytes(&argv[3]);
            let mode = zip::get_mode(mode_text.as_deref(), argv[3].int_value() as i32, b_is_dir)
                .map_err(|e| match e {
                    zip::ModeError::Mismatch => Error::Constraint(e.message()),
                    zip::ModeError::Parse(_) => Error::Error(e.message()),
                })?;
            let mut z_path = mem_bytes(&argv[2])
                .map(|z| c_str(&z).to_vec())
                .unwrap_or_default();
            if z_path.len() > zip::MX_NAME {
                return Err(Error::Constraint(format!(
                    "filename too long; max: {} bytes",
                    zip::MX_NAME
                )));
            }
            let m_time = get_time(&argv[4]);
            if b_is_dir && z_path.last() != Some(&b'/') {
                z_path.push(b'/');
            }
            if p_old.is_none() || b_update {
                let mut n_entry = 0usize;
                let mut found = false;
                let mut p = tab.first.clone();
                while let Some(e) = p {
                    n_entry += 1;
                    if zip::same_path(&e.cds.file, &z_path) {
                        found = true;
                        match ctx.on_conflict {
                            OE_IGNORE => return Ok(0),
                            OE_REPLACE => p_old2 = Some(Rc::clone(&e)),
                            _ => {
                                return Err(Error::Constraint(format!(
                                    "duplicate name: \"{}\"",
                                    String::from_utf8_lossy(&z_path)
                                )));
                            }
                        }
                        break;
                    }
                    p = e.next.borrow().clone();
                }
                if !found && p_old.is_none() && n_entry >= zip::MX_ENTRY {
                    return Err(Error::Constraint(format!(
                        "too many entries; max: {}",
                        zip::MX_ENTRY
                    )));
                }
            }
            // Create the new CDS record and append the entry.
            let mut cds = zip::new_cds(
                &z_path,
                i_method as u16,
                m_time,
                i_crc32,
                data.len() as u32,
                sz as u32,
                mode,
                tab.sz_current as u32,
            );
            let mut lfh = Vec::new();
            zip::serialize_lfh(&mut cds, m_time, &mut lfh);
            let mut rc = tab.append_data(&lfh);
            let i_data_off = tab.sz_current;
            if rc.is_ok() {
                rc = tab.append_data(&data);
            }
            let new = Rc::new(Entry {
                cds,
                m_unix_time: m_time,
                a_extra: None,
                i_data_off,
                a_data: None,
                next: RefCell::new(None),
            });
            tab.add_entry(p_old.as_ref(), new);
            rc?;
        }

        if p_old.is_some() || p_old2.is_some() {
            let is_old = |e: &ERef| {
                p_old.as_ref().is_some_and(|o| Rc::ptr_eq(o, e))
                    || p_old2.as_ref().is_some_and(|o| Rc::ptr_eq(o, e))
            };
            for c in tab.csrs.iter().filter_map(Weak::upgrade) {
                let mut c = c.borrow_mut();
                while let Some(cur) = c.current.clone()
                    && is_old(&cur)
                {
                    c.current = cur.next.borrow().clone();
                    c.b_noop = true;
                }
            }
            if let Some(o) = &p_old {
                tab.remove_entry(o);
            }
            if let Some(o) = &p_old2 {
                tab.remove_entry(o);
            }
        }
        Ok(0)
    }

    /// `zipfileBegin` (a no-op for a table already in the transaction).
    fn begin(&self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let mut t = self.tab.borrow_mut();
        if t.write_fd.is_some() {
            return Ok(());
        }
        t.begin()
    }

    fn in_transaction(&self) -> bool {
        self.tab.borrow().write_fd.is_some()
    }

    /// `zipfileCommit`.
    fn commit(&self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.tab.borrow_mut().commit()
    }

    /// `zipfileRollback` (which is `zipfileCommit`).
    fn rollback(&self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.tab.borrow_mut().commit()
    }

    /// `zipfileFindFunction`: `zipfile_cds()`.
    fn find_function(&self, _n_arg: i32, z_name: &str) -> Option<VtabFunction> {
        if !z_name.eq_ignore_ascii_case("zipfile_cds") {
            return None;
        }
        let tab = Rc::downgrade(&self.tab);
        let f: VtabFuncImpl = Rc::new(move |_ctx, argv: &[Mem], out: &mut Mem| {
            // zipfileFunctionCds
            let Some(tab) = tab.upgrade() else {
                return Ok(());
            };
            let id = argv.first().map_or(0, Mem::int_value);
            let t = tab.borrow();
            let csr = t
                .csrs
                .iter()
                .filter_map(Weak::upgrade)
                .find(|c| c.borrow().id == id);
            if let Some(c) = csr
                && let Some(e) = &c.borrow().current
            {
                out.set_str(zip::cds_json(&e.cds).as_bytes());
            }
            Ok(())
        });
        Some(VtabFunction { x_func: f, rc: 1 })
    }
}

/// A `zipfile` cursor: its state is shared with the table (which moves it
/// off entries an UPDATE / DELETE removes, and finds it for
/// `zipfile_cds()`).
struct ZipfileCursor {
    st: Rc<RefCell<Csr>>,
    tab: Rc<RefCell<Tab>>,
}

impl Drop for ZipfileCursor {
    /// `zipfileClose`.
    fn drop(&mut self) {
        if let Ok(mut t) = self.tab.try_borrow_mut() {
            let me = Rc::downgrade(&self.st);
            t.csrs
                .retain(|w| w.strong_count() > 0 && !Weak::ptr_eq(w, &me));
        }
    }
}

impl ZipfileCursor {
    /// `zipfileNext`.
    fn next_inner(&mut self) -> Result<()> {
        let mut c = self.st.borrow_mut();
        let mut rc = Ok(());
        if c.file.is_some() {
            let i_eof = c.eocd.offset as i64 + c.eocd.n_size as i64;
            c.current = None;
            if c.i_next_off >= i_eof {
                c.b_eof = true;
            } else {
                let off = c.i_next_off;
                let f = c.file.as_mut().expect("file");
                match get_entry(&mut Src::File(f), off) {
                    Ok(e) => {
                        c.i_next_off += zip::CDS_FIXED_SZ as i64
                            + e.cds.n_extra as i64
                            + e.cds.n_file as i64
                            + e.cds.n_comment as i64;
                        c.current = Some(e);
                    }
                    Err(e) => rc = Err(e),
                }
            }
        } else {
            if !c.b_noop && !c.b_eof {
                let nx = c.current.as_ref().and_then(|e| e.next.borrow().clone());
                c.current = nx;
            }
            if c.current.is_none() {
                c.b_eof = true;
            }
        }
        c.b_noop = false;
        rc
    }
}

impl VtabCursor for ZipfileCursor {
    /// `zipfileFilter`.
    fn filter(
        &mut self,
        _ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        {
            // zipfileResetCursor
            let mut c = self.st.borrow_mut();
            c.b_eof = false;
            c.file = None;
            c.current = None;
            free_list(c.free_entry.take());
        }
        let z_tab_file = self.tab.borrow().z_file.clone();
        let mut z_file: Option<Vec<u8>> = None;
        let mut b_in_memory = false;
        if let Some(z) = z_tab_file {
            z_file = Some(z.into_bytes());
        } else if idx_num == 0 {
            return Err(err("zipfile() function requires an argument"));
        } else if argv[0].value_type() == 4 {
            let blob = mem_bytes(&argv[0]).unwrap_or_default();
            let mut t = self.tab.borrow_mut();
            let r = t.load_directory(Some(&blob));
            let head = t.first.take();
            t.last = None;
            drop(t);
            self.st.borrow_mut().free_entry = head;
            r?;
            b_in_memory = true;
        } else {
            z_file = mem_bytes(&argv[0]).map(|z| c_str(&z).to_vec());
        }

        let in_write = self.tab.borrow().write_fd.is_some();
        if !in_write && !b_in_memory {
            let zs = z_file
                .as_deref()
                .map(|z| String::from_utf8_lossy(z).into_owned())
                .unwrap_or_default();
            let f = z_file.as_ref().and_then(|_| File::open(&zs).ok());
            let Some(mut f) = f else {
                return Err(err(format!("cannot open file: {zs}")));
            };
            let eocd = read_eocd(&mut Src::File(&mut f))?;
            let mut c = self.st.borrow_mut();
            c.file = Some(f);
            c.eocd = eocd;
            if eocd.n_entry == 0 {
                c.b_eof = true;
                return Ok(());
            }
            c.i_next_off = eocd.offset as i64;
            drop(c);
            self.next_inner()
        } else {
            let first = self.tab.borrow().first.clone();
            let mut c = self.st.borrow_mut();
            c.b_noop = true;
            c.current = c.free_entry.clone().or(first);
            drop(c);
            self.next_inner()
        }
    }

    fn next(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.next_inner()
    }

    fn eof(&self) -> bool {
        self.st.borrow().b_eof
    }

    /// `zipfileColumn`.
    fn column(&mut self, ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        let mut c = self.st.borrow_mut();
        let Some(e) = c.current.clone() else {
            return Ok(());
        };
        let cds = &e.cds;
        match i {
            0 => out.set_str(c_str(&cds.file)),
            1 => out.set_int(i64::from((cds.external_attr >> 16) as i32)),
            2 => out.set_int(i64::from(e.m_unix_time)),
            3 => {
                if !ctx.nochange {
                    out.set_int(i64::from(cds.sz_uncompressed));
                }
            }
            4 | 5 => {
                if i == 4 && ctx.nochange {
                    return Ok(());
                }
                if i == 4 || cds.compression == 0 || cds.compression == 8 {
                    let sz = cds.sz_compressed as i32;
                    let sz_final = cds.sz_uncompressed as i32;
                    if sz_final > 0 {
                        let buf = match &e.a_data {
                            Some(d) => d.clone(),
                            None => {
                                let n = sz.max(0) as usize;
                                if let Some(f) = c.file.as_mut() {
                                    read_data(f, n, e.i_data_off)?
                                } else {
                                    let mut t = self.tab.borrow_mut();
                                    match t.write_fd.as_mut() {
                                        Some(f) => read_data(f, n, e.i_data_off)?,
                                        None => return Err(err("error in fread()")),
                                    }
                                }
                            }
                        };
                        if i == 5 && cds.compression != 0 {
                            match deflate::inflate_raw(&buf, sz_final as usize) {
                                Ok(d) => out.set_blob(&d),
                                Err(code) => {
                                    return Err(err(format!("inflate() failed ({code})")));
                                }
                            }
                        } else {
                            out.set_blob(&buf);
                        }
                    } else {
                        let mode = cds.external_attr >> 16;
                        if mode & zip::S_IFDIR == 0
                            && cds.n_file >= 1
                            && cds.file.get(cds.n_file as usize - 1) != Some(&b'/')
                        {
                            out.set_blob(&[]);
                        }
                    }
                }
            }
            6 => out.set_int(i64::from(cds.compression)),
            _ => out.set_int(c.id),
        }
        Ok(())
    }

    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(0)
    }
}
