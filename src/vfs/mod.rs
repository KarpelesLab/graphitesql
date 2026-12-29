//! The OS abstraction layer: graphitesql's only I/O boundary.
//!
//! Everything the engine does to durable storage goes through the [`Vfs`] and
//! [`File`] traits, exactly as SQLite routes all I/O through its `sqlite3_vfs`.
//! This is what lets the same engine run against in-memory storage, real files,
//! or a host-provided WebAssembly backend without changing a line above this
//! layer.
//!
//! Two implementations ship in the crate:
//!
//! * [`memory::MemoryVfs`] — `Vec<u8>`-backed, always available (incl. `no_std`
//!   and wasm). Backs `:memory:` and is the default for tests.
//! * [`std_file::StdVfs`] — real files via `std::fs` (feature `std`).
//!
//! Positioned reads/writes (`*_at`) are used throughout rather than a stateful
//! cursor, mirroring `pread`/`pwrite`; this keeps the pager's intent explicit
//! and avoids a shared seek offset.

use crate::error::{Error, Result};
use alloc::boxed::Box;

pub mod memory;
pub mod uri;

#[cfg(feature = "std")]
#[cfg_attr(docsrs, doc(cfg(feature = "std")))]
pub mod std_file;

#[cfg(all(feature = "std", any(unix, windows, target_os = "fullrust")))]
mod range_lock;

/// How a database file should be opened.
///
/// SQLite's VFS has a richer flag set; graphitesql starts with the three modes
/// the engine actually needs and will extend this as journal/WAL files arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenFlags {
    /// Whether writes are permitted.
    pub write: bool,
    /// Whether the file should be created if it does not exist.
    pub create: bool,
}

impl OpenFlags {
    /// Open an existing file for reading only.
    pub const READ_ONLY: OpenFlags = OpenFlags {
        write: false,
        create: false,
    };
    /// Open an existing file for reading and writing.
    pub const READ_WRITE: OpenFlags = OpenFlags {
        write: true,
        create: false,
    };
    /// Open for reading and writing, creating the file if absent.
    pub const READ_WRITE_CREATE: OpenFlags = OpenFlags {
        write: true,
        create: true,
    };
}

/// File lock levels, matching SQLite's locking model. Ordered from weakest to
/// strongest; [`LockState`] enforces the compatibility rules between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockLevel {
    /// No lock held.
    Unlocked,
    /// A shared (read) lock; multiple readers may hold it.
    Shared,
    /// Intent-to-write lock; at most one, coexists with readers.
    Reserved,
    /// Transitional lock taken while waiting to go exclusive.
    Pending,
    /// Exclusive (write) lock.
    Exclusive,
}

/// The aggregate lock state of a single file, shared by every open handle to it.
///
/// This encodes SQLite's lock-compatibility rules (`os.c` / `pager.c`): many
/// `SHARED` readers may coexist; a single `RESERVED` write-intent lock coexists
/// with readers; `PENDING` stops *new* readers while a writer drains the
/// existing ones; and `EXCLUSIVE` excludes everything else. A VFS shares one
/// `LockState` per path among its handles so concurrent connections in the same
/// process serialize exactly as separate SQLite connections would.
#[derive(Debug, Default)]
pub struct LockState {
    /// Number of handles currently holding a `SHARED` (read) lock.
    shared: usize,
    /// A `RESERVED` (write-intent) lock is held.
    reserved: bool,
    /// A `PENDING` lock is held (a writer is waiting to go `EXCLUSIVE`).
    pending: bool,
    /// An `EXCLUSIVE` (write) lock is held.
    exclusive: bool,
}

impl LockState {
    /// Move a handle from lock level `from` up to `to`, mutating the shared
    /// state. Returns [`Error::Busy`] if another handle holds an incompatible
    /// lock. A request at or below the current level is a no-op success.
    pub fn acquire(&mut self, from: LockLevel, to: LockLevel) -> Result<()> {
        if to <= from {
            return Ok(());
        }
        match to {
            LockLevel::Unlocked => {}
            LockLevel::Shared => {
                // No new readers while a writer is pending or exclusive.
                if self.pending || self.exclusive {
                    return Err(Error::Busy);
                }
                self.shared += 1;
            }
            LockLevel::Reserved => {
                // At most one writer-intent lock; incompatible with EXCLUSIVE.
                if self.reserved || self.exclusive {
                    return Err(Error::Busy);
                }
                self.reserved = true;
            }
            LockLevel::Pending => {
                if self.pending || self.exclusive {
                    return Err(Error::Busy);
                }
                self.pending = true;
            }
            LockLevel::Exclusive => {
                if self.exclusive {
                    return Err(Error::Busy);
                }
                // Every other reader must have drained; this handle's own SHARED
                // lock (if held) does not block its upgrade.
                let own_shared = usize::from(from >= LockLevel::Shared);
                if self.shared > own_shared {
                    return Err(Error::Busy);
                }
                self.pending = true;
                self.exclusive = true;
            }
        }
        Ok(())
    }

    /// Whether any write-intent lock (`RESERVED`/`PENDING`/`EXCLUSIVE`) is held by
    /// some handle in this process (`unixCheckReservedLock`'s in-process half).
    pub fn has_write_intent(&self) -> bool {
        self.reserved || self.pending || self.exclusive
    }

    /// Whether some handle holds `RESERVED`.
    #[cfg(all(feature = "std", any(unix, windows, target_os = "fullrust")))]
    pub(crate) fn has_reserved(&self) -> bool {
        self.reserved
    }

    /// Whether some handle holds `PENDING` (or `EXCLUSIVE`, which implies it).
    #[cfg(all(feature = "std", any(unix, windows, target_os = "fullrust")))]
    pub(crate) fn has_pending(&self) -> bool {
        self.pending
    }

    /// Whether some handle holds `EXCLUSIVE`.
    #[cfg(all(feature = "std", any(unix, windows, target_os = "fullrust")))]
    pub(crate) fn has_exclusive(&self) -> bool {
        self.exclusive
    }

    /// Number of `SHARED` (read) locks currently held across all handles.
    pub fn reader_count(&self) -> usize {
        self.shared
    }

    /// Release a handle from `from` down to `to`, clearing whatever it held above
    /// `to`. Never fails.
    pub fn release(&mut self, from: LockLevel, to: LockLevel) {
        if from >= LockLevel::Exclusive && to < LockLevel::Exclusive {
            self.exclusive = false;
        }
        if from >= LockLevel::Pending && to < LockLevel::Pending {
            self.pending = false;
        }
        if from >= LockLevel::Reserved && to < LockLevel::Reserved {
            self.reserved = false;
        }
        if from >= LockLevel::Shared && to < LockLevel::Shared {
            self.shared = self.shared.saturating_sub(1);
        }
    }
}

/// An open file: positioned reads/writes plus durability and locking.
///
/// Reads take `&self` so multiple logical reads can be issued without exclusive
/// access; mutating operations take `&mut self`. Implementations that need
/// interior mutability for reads (e.g. seek-based std files) handle that
/// internally.
pub trait File {
    /// Fill `buf` from the file starting at byte `offset`.
    ///
    /// Must read exactly `buf.len()` bytes or return [`crate::Error::Io`] (a
    /// short read past EOF is an error, matching SQLite's expectation that the
    /// pager only reads bytes it knows exist).
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<()>;

    /// Write all of `buf` to the file starting at byte `offset`, extending the
    /// file if necessary.
    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> Result<()>;

    /// Truncate or extend the file to exactly `size` bytes.
    fn truncate(&mut self, size: u64) -> Result<()>;

    /// Flush buffered writes to durable storage.
    fn sync(&mut self) -> Result<()>;

    /// The current size of the file in bytes.
    fn size(&self) -> Result<u64>;

    /// Delete this file from its file system while keeping the handle usable:
    /// the rollback journal of `journal_mode=DELETE` (SQLite deletes the
    /// journal at commit and creates it again on the next write transaction).
    ///
    /// After a successful delete the next write re-creates the file (and the
    /// sync after it also syncs the containing directory, like SQLite's
    /// `UNIXFILE_DIRSYNC`), while reads and [`size`](File::size) reflect the
    /// path's current state (empty, or a file another connection created).
    /// Returns `Ok(false)` when the file cannot delete itself (the default);
    /// the caller then truncates it to zero bytes instead.
    fn delete_self(&mut self) -> Result<bool> {
        Ok(false)
    }

    /// Announce this handle as one that keeps the file open, for as long as it
    /// has it open, so that [`sole_opener`](File::sole_opener) on any other
    /// handle — in this process or another — sees it. The pager calls it on
    /// its `-wal` handle: SQLite deletes the log when the last connection
    /// closes, and only then. The default does nothing.
    fn hold_presence(&self) -> Result<()> {
        Ok(())
    }

    /// Whether this handle (marked with [`hold_presence`](File::hold_presence))
    /// is the only one with the file open, anywhere. On `true` the handle now
    /// holds the file exclusively until it is dropped or deleted, so no other
    /// handle starts using it meanwhile: SQLite's last-connection test at
    /// close. `false` — the default — when another handle has it open or the
    /// VFS cannot tell.
    fn sole_opener(&self) -> Result<bool> {
        Ok(false)
    }

    /// Whether this handle is the only one this process has open on its
    /// path (other processes are not counted). `false` — the default — when
    /// the VFS cannot tell.
    fn sole_handle_in_process(&self) -> bool {
        false
    }

    /// Make the handle follow its **path**: if another connection deleted the
    /// file this handle has open (and perhaps created a new one under the same
    /// name), the next access must see the path's current file — or none — not
    /// the orphaned one.
    ///
    /// SQLite opens the rollback journal afresh for every transaction; graphite
    /// keeps one journal handle per connection, so the pager calls this at the
    /// start of each transaction (with the database locked) before looking for
    /// a hot journal. Without it a handle still holding a journal that another
    /// process already committed and unlinked would mistake those leftover
    /// bytes for a hot journal and roll a committed transaction back. The
    /// default is a no-op (files that cannot be deleted behind the handle's
    /// back).
    fn refresh_path(&self) -> Result<()> {
        Ok(())
    }

    /// Acquire (or upgrade to) the given lock level, returning
    /// [`Error::Busy`] if an incompatible lock is held.
    ///
    /// Takes `&self` so the pager's `&self` read path can lazily take the
    /// persistent `SHARED` lock of an open read transaction (ROADMAP C9a); the
    /// per-handle lock level is tracked with interior mutability. The built-in
    /// VFSs enforce the [`LockState`] rules across all handles to a path within
    /// the process; the default here is a no-op success for trivial or
    /// host-provided files that do their own coordination.
    fn lock(&self, _level: LockLevel) -> Result<()> {
        Ok(())
    }

    /// Like [`lock`](File::lock), but the caller has a busy handler and wants
    /// its place **queued** while another process holds a conflicting lock,
    /// rather than polling for it: a poller only gets in if it happens to try
    /// in the instant between two transactions of a writer that commits back
    /// to back, so it can starve indefinitely.
    ///
    /// The pager asks for this only for `SHARED` taken from no lock. Each call
    /// still returns within a short while — with
    /// [`Busy`](crate::Error::Busy) if the lock has not come up, keeping the
    /// place in the queue for the busy handler's next call — so the busy
    /// timeout is honored. Contention *within* the process reports `Busy` at
    /// once.
    ///
    /// A request for a write lock (`RESERVED`) from no lock at all passes
    /// through `SHARED` (and on failure leaves the handle unlocked). The
    /// default does exactly that with [`lock`](File::lock), without queuing.
    /// (The pager itself queues for `RESERVED` with
    /// [`wait_for_lock`](File::wait_for_lock) instead, holding no lock, so
    /// that it can check for a hot journal under `SHARED` first, as SQLite
    /// does.)
    fn lock_wait(&self, level: LockLevel) -> Result<()> {
        if level > LockLevel::Shared {
            self.lock(LockLevel::Shared)?;
            if let Err(e) = self.lock(level) {
                let _ = self.unlock(LockLevel::Unlocked);
                return Err(e);
            }
            return Ok(());
        }
        self.lock(level)
    }

    /// Holding no lock, wait a short while — a busy-handler slice at most —
    /// for `level` to come free in other processes, after an attempt to take
    /// it was refused: the pager's busy handler calls this before trying
    /// again, so a writer waiting for another one's write lock gets it the
    /// moment it is released. Returns whether it came free (the caller then
    /// tries again at once, rather than after its busy handler's sleep). The
    /// default returns `false` at once (the busy handler then just sleeps).
    fn wait_for_lock(&self, _level: LockLevel) -> bool {
        false
    }

    /// Release down to the given lock level. Never fails for the built-in VFSs.
    /// Takes `&self` for the same reason as [`lock`](File::lock).
    fn unlock(&self, _level: LockLevel) -> Result<()> {
        Ok(())
    }

    /// Whether *any* handle to this file currently holds a `RESERVED`-or-stronger
    /// (write-intent) lock — SQLite's `xCheckReservedLock`.
    ///
    /// The pager's hot-journal detection (`pager.c` `hasHotJournal`) uses this:
    /// a rollback journal accompanied by a live `RESERVED` holder belongs to an
    /// in-progress transaction and must **not** be played back by a second
    /// connection opening the file. The built-in VFSs answer from the shared
    /// per-path [`LockState`] (the std VFS also asks the OS whether another
    /// process holds the `RESERVED` byte); the default (for trivial or host-provided files
    /// that do their own coordination) reports no holder, which preserves the
    /// pre-interlock behaviour of always trusting the journal's own header.
    fn check_reserved_lock(&self) -> Result<bool> {
        Ok(false)
    }

    /// A counter that changes every time this process takes a lock on the file
    /// while holding none, i.e. whenever **another process** may have modified
    /// the file since this process last held a lock on it.
    ///
    /// The pager uses it to know when its process-shared state (the wal-index)
    /// must be re-checked against the disk: as long as the value is unchanged,
    /// some handle in this process has held a lock throughout, so no other
    /// process can have written. `None` (the default) means no other process can
    /// modify the file behind this one's back (a process-local file, or a host
    /// VFS that coordinates on its own).
    fn foreign_epoch(&self) -> Option<u64> {
        None
    }

    /// The shared **wal-index** for this file's path, if the VFS provides one
    /// (ROADMAP C9c).
    ///
    /// In WAL mode the newest committed version of a page may live in the `-wal`
    /// file; a coherent page→latest-frame map lets *multiple* in-process
    /// `Connection`s reading the same file each resolve the correct latest
    /// committed frame, and lets a reader hold a stable snapshot across a
    /// concurrent writer's commits. The built-in VFSs return a per-path handle
    /// (shared by every open handle to the same path, exactly like the
    /// [`LockState`] registry); a host-provided file that does its own WAL
    /// coordination — or any non-`-wal` file — returns `None` (the default), in
    /// which case the pager falls back to a private per-connection index.
    ///
    /// This is called on the `-wal` companion file handle, which is the natural
    /// per-path carrier for the index.
    fn wal_index(&self) -> Option<crate::pager::SharedWalIndex> {
        None
    }
}

/// A virtual file system: opens, deletes, and probes files by name.
pub trait Vfs {
    /// Open the file at `path` with the given `flags`.
    fn open(&self, path: &str, flags: OpenFlags) -> Result<Box<dyn File>>;

    /// Delete the file at `path`. Deleting a missing file is not an error.
    fn delete(&self, path: &str) -> Result<()>;

    /// Whether a file exists at `path`.
    fn exists(&self, path: &str) -> Result<bool>;

    /// Open a database's companion file (its `-journal` or `-wal`) for
    /// reading and writing **without creating it yet**: when absent, it reads
    /// as empty and is created by the first write — so a database that never
    /// writes a journal or a log leaves none behind, as SQLite creates them
    /// only when needed. The default opens with
    /// [`OpenFlags::READ_WRITE_CREATE`].
    fn open_companion(&self, path: &str) -> Result<Box<dyn File>> {
        self.open(path, OpenFlags::READ_WRITE_CREATE)
    }

    /// Open a database file the way SQLite's `unixOpen` does: when `flags`
    /// ask for write access and the file cannot be opened for writing (its
    /// permissions, a read-only file system), it is opened read-only
    /// instead. The `bool` says whether that happened: the database is then
    /// read-only (`sqlite3_db_readonly`, and writes fail with
    /// `SQLITE_READONLY`). When the read-only open fails too, the first
    /// error is returned.
    fn open_or_readonly(&self, path: &str, flags: OpenFlags) -> Result<(Box<dyn File>, bool)> {
        match self.open(path, flags) {
            Ok(f) => Ok((f, false)),
            Err(e) if flags.write => match self.open(path, OpenFlags::READ_ONLY) {
                Ok(f) => Ok((f, true)),
                Err(_) => Err(e),
            },
            Err(e) => Err(e),
        }
    }
}

/// A [`File`] that takes no locks (the URI parameter `nolock=1`, or
/// `immutable=1`): every lock request succeeds and no other handle is ever
/// seen holding one.
pub(crate) struct NoLockFile(pub(crate) Box<dyn File>);

impl File for NoLockFile {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        self.0.read_exact_at(buf, offset)
    }
    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> Result<()> {
        self.0.write_all_at(buf, offset)
    }
    fn truncate(&mut self, size: u64) -> Result<()> {
        self.0.truncate(size)
    }
    fn sync(&mut self) -> Result<()> {
        self.0.sync()
    }
    fn size(&self) -> Result<u64> {
        self.0.size()
    }
    fn delete_self(&mut self) -> Result<bool> {
        self.0.delete_self()
    }
    fn refresh_path(&self) -> Result<()> {
        self.0.refresh_path()
    }
    fn wal_index(&self) -> Option<crate::pager::SharedWalIndex> {
        self.0.wal_index()
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[test]
    fn many_readers_coexist() {
        let mut s = LockState::default();
        s.acquire(LockLevel::Unlocked, LockLevel::Shared).unwrap();
        s.acquire(LockLevel::Unlocked, LockLevel::Shared).unwrap();
        assert_eq!(s.shared, 2);
    }

    #[test]
    fn reserved_coexists_with_readers_but_is_exclusive_among_writers() {
        let mut s = LockState::default();
        // Two readers and one of them takes RESERVED.
        s.acquire(LockLevel::Unlocked, LockLevel::Shared).unwrap();
        s.acquire(LockLevel::Unlocked, LockLevel::Shared).unwrap();
        s.acquire(LockLevel::Shared, LockLevel::Reserved).unwrap();
        // A new reader is still allowed under RESERVED.
        s.acquire(LockLevel::Unlocked, LockLevel::Shared).unwrap();
        // A second RESERVED is refused.
        assert!(matches!(
            s.acquire(LockLevel::Shared, LockLevel::Reserved),
            Err(Error::Busy)
        ));
    }

    #[test]
    fn exclusive_requires_other_readers_to_drain() {
        let mut s = LockState::default();
        s.acquire(LockLevel::Unlocked, LockLevel::Shared).unwrap(); // writer's own
        s.acquire(LockLevel::Unlocked, LockLevel::Shared).unwrap(); // a second reader
        s.acquire(LockLevel::Shared, LockLevel::Reserved).unwrap();
        // Cannot go EXCLUSIVE while the other reader holds SHARED.
        assert!(matches!(
            s.acquire(LockLevel::Reserved, LockLevel::Exclusive),
            Err(Error::Busy)
        ));
        // Other reader drops; now the upgrade succeeds.
        s.release(LockLevel::Shared, LockLevel::Unlocked);
        s.acquire(LockLevel::Reserved, LockLevel::Exclusive)
            .unwrap();
        assert!(s.exclusive);
    }

    #[test]
    fn pending_blocks_new_readers() {
        let mut s = LockState::default();
        s.acquire(LockLevel::Unlocked, LockLevel::Shared).unwrap();
        s.acquire(LockLevel::Shared, LockLevel::Pending).unwrap();
        assert!(matches!(
            s.acquire(LockLevel::Unlocked, LockLevel::Shared),
            Err(Error::Busy)
        ));
    }

    #[test]
    fn release_clears_all_held_levels() {
        let mut s = LockState::default();
        s.acquire(LockLevel::Unlocked, LockLevel::Shared).unwrap();
        s.acquire(LockLevel::Shared, LockLevel::Reserved).unwrap();
        s.acquire(LockLevel::Reserved, LockLevel::Exclusive)
            .unwrap();
        s.release(LockLevel::Exclusive, LockLevel::Unlocked);
        assert_eq!(s.shared, 0);
        assert!(!s.reserved && !s.pending && !s.exclusive);
        // The file is fully unlocked again: a fresh writer can take everything.
        s.acquire(LockLevel::Unlocked, LockLevel::Shared).unwrap();
        s.acquire(LockLevel::Shared, LockLevel::Exclusive).unwrap();
        assert!(s.exclusive);
    }
}
