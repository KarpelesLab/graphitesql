//! `fsdir` (ext/misc/fileio.c): the eponymous virtual table listing a file
//! or a directory tree — name, mode, mtime, content and depth of each entry.
//! Needs `std` (the filesystem); registered on a connection by
//! [`Connection::register_shell_modules`](crate::Connection::register_shell_modules).
//!
//! Entries are read in `readdir` order (`std::fs::read_dir`), like the C
//! module; `mode` and `mtime` are `lstat`'s on Unix.

use crate::error::{Error, Result};
use crate::vm::codegen::vtab::*;
use crate::vm::vdbe::mem::Mem;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// `FSDIR_COLUMN_*`.
const FSDIR_COLUMN_NAME: i32 = 0;
const FSDIR_COLUMN_MODE: i32 = 1;
const FSDIR_COLUMN_MTIME: i32 = 2;
const FSDIR_COLUMN_DATA: i32 = 3;
const FSDIR_COLUMN_LEVEL: i32 = 4;
const FSDIR_COLUMN_PATH: i32 = 5;
const FSDIR_COLUMN_DIR: i32 = 6;

/// `S_IFMT` / `S_IFDIR` / `S_IFLNK`.
const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFLNK: u32 = 0o120000;
#[cfg(not(any(unix, target_os = "fullrust")))]
const S_IFREG: u32 = 0o100000;

/// The `xConnect` of `fsdir`.
pub(crate) fn fsdir_connect() -> VtabConnect {
    VtabConnect {
        decl: String::from("CREATE TABLE x(name,mode,mtime,data,level,path HIDDEN,dir HIDDEN)"),
        module: Box::new(FsdirVtab),
        b_all_schemas: false,
    }
}

/// `fsdir_tab`.
#[derive(Debug)]
struct FsdirVtab;

/// `lstat()`: `(st_mode, st_mtime)`.
fn link_stat(path: &str) -> Option<(u32, i64)> {
    let md = std::fs::symlink_metadata(path).ok()?;
    #[cfg(any(unix, target_os = "fullrust"))]
    {
        use std::os::unix::fs::MetadataExt;
        Some((md.mode(), md.mtime()))
    }
    #[cfg(not(any(unix, target_os = "fullrust")))]
    {
        let ft = md.file_type();
        let kind = if ft.is_dir() {
            S_IFDIR | 0o755
        } else if ft.is_symlink() {
            S_IFLNK | 0o777
        } else if md.permissions().readonly() {
            S_IFREG | 0o444
        } else {
            S_IFREG | 0o644
        };
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64);
        Some((kind, mtime))
    }
}

/// `FsdirLevel`: a directory being read.
struct FsdirLevel {
    dir: String,
    entries: std::fs::ReadDir,
}

/// `fsdir_cursor`.
#[derive(Default)]
struct FsdirCursor {
    /// `mxLvl`.
    mx_lvl: i64,
    /// `aLvl[0..=iLvl]`.
    levels: Vec<FsdirLevel>,
    /// `nBase`: the length of the `dir` prefix of `path` (with its `/`).
    n_base: usize,
    /// `sStat`: mode and mtime of the current entry.
    stat: (u32, i64),
    /// `zPath` (`None` at EOF).
    path: Option<String>,
    /// `iRowid`.
    i_rowid: i64,
}

impl VtabModule for FsdirVtab {
    /// `fsdirBestIndex`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let (mut idx_path, mut idx_dir, mut idx_level) = (None, None, None);
        let mut idx_level_eq = 0;
        let (mut seen_path, mut seen_dir) = (false, false);
        for (i, c) in info.a_constraint.iter().enumerate() {
            if c.op == SQLITE_INDEX_CONSTRAINT_EQ {
                match c.i_column {
                    FSDIR_COLUMN_PATH => {
                        if c.usable {
                            idx_path = Some(i);
                            seen_path = false;
                        } else if idx_path.is_none() {
                            seen_path = true;
                        }
                    }
                    FSDIR_COLUMN_DIR => {
                        if c.usable {
                            idx_dir = Some(i);
                            seen_dir = false;
                        } else if idx_dir.is_none() {
                            seen_dir = true;
                        }
                    }
                    FSDIR_COLUMN_LEVEL if c.usable && idx_level.is_none() => {
                        idx_level = Some(i);
                        idx_level_eq = 0x08;
                    }
                    _ => {}
                }
            } else if c.i_column == FSDIR_COLUMN_LEVEL && c.usable && idx_level.is_none() {
                if c.op == SQLITE_INDEX_CONSTRAINT_LE {
                    idx_level = Some(i);
                    idx_level_eq = 0x08;
                } else if c.op == SQLITE_INDEX_CONSTRAINT_LT {
                    idx_level = Some(i);
                    idx_level_eq = 0x04;
                }
            }
        }
        if seen_path || seen_dir {
            return Ok(BEST_INDEX_CONSTRAINT);
        }
        match idx_path {
            None => {
                info.idx_num = 0;
                info.estimated_rows = 0x7fff_ffff;
            }
            Some(p) => {
                let u = &mut info.a_constraint_usage[p];
                u.omit = true;
                u.argv_index = 1;
                info.idx_num = 0x01;
                info.estimated_cost = 1.0e9;
                let mut i = 2;
                if let Some(d) = idx_dir {
                    let u = &mut info.a_constraint_usage[d];
                    u.omit = true;
                    u.argv_index = i;
                    i += 1;
                    info.idx_num |= 0x02;
                    info.estimated_cost /= 1.0e4;
                }
                if let Some(l) = idx_level {
                    info.a_constraint_usage[l].argv_index = i;
                    info.idx_num |= idx_level_eq;
                    info.estimated_cost /= 1.0e4;
                }
            }
        }
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(FsdirCursor::default()))
    }
}

/// `sqlite3_value_text` (`None` for NULL).
fn arg_text(m: &Mem) -> Option<String> {
    let z = match m.to_value() {
        crate::value::Value::Null => return None,
        crate::value::Value::Text(t) => t.as_bytes().to_vec(),
        crate::value::Value::Blob(b) => b.to_vec(),
        v => crate::func::ops::to_text(&v).into_bytes(),
    };
    let n = z.iter().position(|&c| c == 0).unwrap_or(z.len());
    Some(String::from_utf8_lossy(&z[..n]).into_owned())
}

impl VtabCursor for FsdirCursor {
    /// `fsdirFilter`.
    fn filter(
        &mut self,
        _ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        *self = FsdirCursor {
            i_rowid: 1,
            ..FsdirCursor::default()
        };
        if idx_num == 0 {
            return Err(Error::Error(String::from(
                "table function fsdir requires an argument",
            )));
        }
        let Some(dir) = argv.first().and_then(arg_text) else {
            return Err(Error::Error(String::from(
                "table function fsdir requires a non-NULL argument",
            )));
        };
        let mut i = 1;
        let mut base = None;
        if idx_num & 0x02 != 0 {
            base = argv.get(i).and_then(arg_text);
            i += 1;
        }
        self.mx_lvl = 1_000_000_000;
        if idx_num & 0x0c != 0
            && let Some(mx) = argv.get(i)
        {
            match mx.value_type() {
                5 => self.mx_lvl = 1,
                1 | 2 => {
                    let r = mx.real_value();
                    if r < 1.0 {
                        self.mx_lvl = 1;
                    } else if r < 1.0e9 {
                        let mut i_mx = r as i64;
                        if idx_num & 0x08 != 0 || (i_mx as f64) < r {
                            i_mx += 1;
                        }
                        self.mx_lvl = i_mx;
                    }
                }
                _ => {}
            }
        }
        let path = match &base {
            Some(b) => {
                self.n_base = b.len() + 1;
                format!("{b}/{dir}")
            }
            None => dir,
        };
        match link_stat(&path) {
            Some(st) => self.stat = st,
            None => return Err(Error::Error(format!("cannot stat file: {path}"))),
        }
        self.path = Some(path);
        Ok(())
    }
    /// `fsdirNext`.
    fn next(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.i_rowid += 1;
        let i_lvl = self.levels.len() as i64 - 1;
        if self.stat.0 & S_IFMT == S_IFDIR
            && i_lvl + 3 < self.mx_lvl
            && let Some(dir) = self.path.take()
        {
            match std::fs::read_dir(&dir) {
                Ok(entries) => self.levels.push(FsdirLevel { dir, entries }),
                Err(_) => return Err(Error::Error(format!("cannot read directory: {dir}"))),
            }
        }
        while let Some(lvl) = self.levels.last_mut() {
            match lvl.entries.next() {
                Some(Ok(e)) => {
                    let path = format!("{}/{}", lvl.dir, e.file_name().to_string_lossy());
                    match link_stat(&path) {
                        Some(st) => self.stat = st,
                        None => return Err(Error::Error(format!("cannot stat file: {path}"))),
                    }
                    self.path = Some(path);
                    return Ok(());
                }
                Some(Err(_)) => continue,
                None => {
                    self.levels.pop();
                }
            }
        }
        self.path = None;
        Ok(())
    }
    fn eof(&self) -> bool {
        self.path.is_none()
    }
    /// `fsdirColumn`.
    fn column(&mut self, _ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        match i {
            FSDIR_COLUMN_NAME => out.set_str(path.as_bytes().get(self.n_base..).unwrap_or(&[])),
            FSDIR_COLUMN_MODE => out.set_int(i64::from(self.stat.0)),
            FSDIR_COLUMN_MTIME => out.set_int(self.stat.1),
            FSDIR_COLUMN_DATA => {
                let m = self.stat.0 & S_IFMT;
                if m == S_IFDIR {
                    out.set_null();
                } else if m == S_IFLNK {
                    match std::fs::read_link(path) {
                        Ok(t) if !t.as_os_str().is_empty() => {
                            out.set_str(t.to_string_lossy().as_bytes());
                        }
                        _ => out.set_null(),
                    }
                } else {
                    // readFileContents: NULL when the file cannot be read.
                    match std::fs::read(path) {
                        Ok(b) => out.set_blob(&b),
                        Err(_) => out.set_null(),
                    }
                }
            }
            FSDIR_COLUMN_LEVEL => out.set_int(self.levels.len() as i64 + 1),
            _ => {}
        }
        Ok(())
    }
    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(self.i_rowid)
    }
}
