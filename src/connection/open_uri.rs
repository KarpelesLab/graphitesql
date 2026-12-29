//! Opening a database by a URI filename (`sqlite3_open_v2` with
//! `SQLITE_OPEN_URI`): see [`crate::vfs::uri`] for what the URI says.

use super::{Backend, Connection};
use crate::error::{Error, Result};
use crate::vfs::uri::{self, OPEN_CREATE, OPEN_READONLY, OPEN_READWRITE, OPEN_URI, ParsedUri};
use crate::vfs::{File, NoLockFile, OpenFlags, Vfs};
use alloc::boxed::Box;

/// The access a parsed name's flags ask for.
fn access(p: &ParsedUri) -> OpenFlags {
    if p.flags & OPEN_READONLY != 0 {
        OpenFlags::READ_ONLY
    } else if p.flags & OPEN_CREATE != 0 {
        OpenFlags::READ_WRITE_CREATE
    } else {
        OpenFlags::READ_WRITE
    }
}

/// The `SQLITE_OPEN_*` access bits of `flags`.
fn flag_bits(flags: OpenFlags) -> u32 {
    match (flags.write, flags.create) {
        (false, _) => OPEN_READONLY,
        (true, false) => OPEN_READWRITE,
        (true, true) => OPEN_READWRITE | OPEN_CREATE,
    }
}

/// Whether the parsed name asks for no file locks (`nolock=1`, or the
/// `unix-none` VFS).
fn nolock(p: &ParsedUri) -> bool {
    p.boolean("nolock", false) || p.vfs.as_deref() == Some("unix-none")
}

/// The backend of a database file named by `p` (an `ATTACH`): opened as its
/// flags say — read-only when asked or when the file cannot be written
/// (`Vfs::open_or_readonly`), with no locks for `nolock=1`, and as an
/// unchanging snapshot (no locks, journal or `-wal`) for `immutable=1`.
/// A read-only database refuses a hot journal (`SQLITE_READONLY_ROLLBACK`).
#[cfg(feature = "std")]
pub(super) fn open_file_backend(vfs: &dyn Vfs, p: &ParsedUri) -> Result<Backend> {
    use super::{deferred_file, journal_path, wal_path};
    use crate::pager::WritePager;
    let path = p.path.as_str();
    if p.boolean("immutable", false) {
        let main: Box<dyn File> = Box::new(NoLockFile(vfs.open(path, OpenFlags::READ_ONLY)?));
        let mut db = if main.size()? == 0 {
            let main = Box::new(deferred_file::DeferredFile::new(main));
            deferred_file::fresh_pager(WritePager::create_wal(main, None, None, 4096)?)?
        } else {
            WritePager::open_wal_readonly(main, None, None)?
        };
        db.set_readonly(true);
        return Ok(Backend::Write(Box::new(db)));
    }
    let flags = access(p);
    let (main, ro) = if flags.write {
        vfs.open_or_readonly(path, flags)?
    } else {
        (vfs.open(path, OpenFlags::READ_ONLY)?, true)
    };
    let main: Box<dyn File> = if nolock(p) {
        Box::new(NoLockFile(main))
    } else {
        main
    };
    let journal = vfs.open_companion(&journal_path(path))?;
    // The `-wal` companion too: an attached WAL-mode database must append
    // its commits to its log, never write the main file in rollback mode.
    let wal = vfs.open_companion(&wal_path(path))?;
    let mut db = if main.size()? == 0 {
        // (The file stays empty until a transaction writes it.)
        let main = Box::new(deferred_file::DeferredFile::new(main));
        deferred_file::fresh_pager(WritePager::create_wal(
            main,
            Some(journal),
            Some(wal),
            4096,
        )?)?
    } else if ro {
        WritePager::open_wal_readonly(main, Some(journal), Some(wal))?
    } else {
        WritePager::open_wal(main, Some(journal), Some(wal))?
    };
    db.set_readonly(ro);
    Ok(Backend::Write(Box::new(db)))
}

impl Connection {
    /// Open the database `name` through `vfs` with URI filenames on, as
    /// `sqlite3_open_v2(name, …, flags | SQLITE_OPEN_URI, NULL)` does. A
    /// name starting with `file:` is a URI ([`crate::vfs::uri`]): its
    /// percent-decoded path is opened as its parameters say —
    /// `mode=ro|rw|rwc|memory` (no more access than `flags` allow),
    /// `cache=shared` (an in-memory database shared by name, see
    /// [`open_shared_memory`](Self::open_shared_memory); a file gets a
    /// private cache), `immutable=1`, `nolock=1`, `vfs=`. Any other name is
    /// opened as [`open_with_flags_vfs`](Self::open_with_flags_vfs) opens it
    /// (`:memory:` and the empty name are in-memory databases). The
    /// connection's `ATTACH` reads URIs too.
    ///
    /// # Errors
    /// A malformed URI is an [`Error::Error`] with SQLite's message
    /// (`no such access mode: x`, `access mode not allowed: rwc`,
    /// `invalid uri authority: host`, `no such vfs: x`, …); a file that
    /// cannot be opened is [`Error::CantOpen`] (or [`Error::Io`]).
    pub fn open_uri_vfs(vfs: &dyn Vfs, name: &str, flags: OpenFlags) -> Result<Connection> {
        let p = uri::parse(name, flag_bits(flags) | OPEN_URI, None)
            .map_err(|e| Error::Error(e.message))?;
        Connection::open_parsed_vfs(vfs, &p, flags, true)
    }

    /// [`open_uri_vfs`](Self::open_uri_vfs) through the standard file VFS
    /// (requires `std`).
    #[cfg(feature = "std")]
    #[cfg_attr(docsrs, doc(cfg(feature = "std")))]
    pub fn open_uri(name: &str, flags: OpenFlags) -> Result<Connection> {
        Connection::open_uri_vfs(&crate::vfs::std_file::StdVfs::new(), name, flags)
    }

    /// Turn URI filenames on or off for the names this connection's `ATTACH`
    /// opens — what `sqlite3_config(SQLITE_CONFIG_URI, on)` does for the
    /// connections opened after it (the `sqlite3` shell turns it on).
    /// [`open_uri`](Self::open_uri) turns it on; other opens leave it off,
    /// as SQLite does by default.
    pub fn set_uri_filenames(&mut self, on: bool) {
        self.uri_names = on;
    }

    /// The open of a name `sqlite3ParseUri` read (`openDatabase`): `flags`
    /// are the caller's (`db->openFlags`, which `ATTACH` follows), `uri`
    /// whether URI filenames are on for the connection.
    pub(crate) fn open_parsed_vfs(
        vfs: &dyn Vfs,
        p: &ParsedUri,
        flags: OpenFlags,
        uri: bool,
    ) -> Result<Connection> {
        let path = p.path.as_str();
        let mut c = if path.is_empty() || p.is_memory() {
            let mut c = Connection::open_memory_parsed(p)?;
            if p.flags & 7 == OPEN_READONLY {
                c.main_readonly = true;
                if let Backend::Write(w) = &mut *c.backend {
                    w.set_readonly(true);
                }
            }
            c
        } else if p.boolean("immutable", false) {
            let main: Box<dyn File> = Box::new(NoLockFile(vfs.open(path, OpenFlags::READ_ONLY)?));
            let mut c = if main.size()? == 0 {
                Connection::open_main_file(vfs, path, main, true)?
            } else {
                // An unchanging snapshot: no journal, no `-wal`.
                Connection::open_vfs_lazy(path, main, None, None, true)?
            };
            c.main_readonly = true;
            c
        } else {
            let access = access(p);
            let (main, ro) = if access.write {
                vfs.open_or_readonly(path, access)?
            } else {
                (vfs.open(path, OpenFlags::READ_ONLY)?, true)
            };
            let main: Box<dyn File> = if nolock(p) {
                Box::new(NoLockFile(main))
            } else {
                main
            };
            Connection::open_main_file(vfs, path, main, ro)?
        };
        c.open_flags = flags;
        c.uri_names = uri;
        Ok(c)
    }

    /// The in-memory database a parsed name opens: shared by name for
    /// `cache=shared` (and the `memdb` VFS's `/name`), else private.
    fn open_memory_parsed(p: &ParsedUri) -> Result<Connection> {
        #[cfg(feature = "std")]
        {
            if !p.path.is_empty() && p.shared_cache() {
                return Connection::open_shared_memory(&p.path);
            }
            if p.vfs.as_deref() == Some("memdb") && p.path.starts_with('/') {
                return Connection::open_shared_memory(&alloc::format!("memdb:{}", p.path));
            }
        }
        let _ = p;
        Connection::open_memory()
    }
}
