//! A [`Vfs`] backed by real files via `std::fs` (feature `std`).
//!
//! Positioned I/O uses the safe `std::os::unix::fs::FileExt` (`pread`/`pwrite`)
//! on unix and falls back to `Seek` + `Read`/`Write` elsewhere, behind a
//! `Mutex` so reads can take `&self` — no `unsafe` either way.

use super::{File, LockLevel, LockState, OpenFlags, Vfs};
use crate::error::{Error, Result};
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::collections::HashMap;
use std::fs;

/// The current lock level of a [`StdFile`] handle, behind an atomic so `lock`/
/// `unlock` can update it through `&self` (see [`File::lock`]) while keeping the
/// public `StdFile` `Send + Sync + RefUnwindSafe` — a `Cell` here would silently
/// make `StdFile` neither (an observable, semver-breaking auto-trait regression).
struct AtomicLockLevel(AtomicU8);

impl AtomicLockLevel {
    fn new(level: LockLevel) -> Self {
        AtomicLockLevel(AtomicU8::new(level as u8))
    }

    fn get(&self) -> LockLevel {
        match self.0.load(Ordering::Relaxed) {
            0 => LockLevel::Unlocked,
            1 => LockLevel::Shared,
            2 => LockLevel::Reserved,
            3 => LockLevel::Pending,
            _ => LockLevel::Exclusive,
        }
    }

    fn set(&self, level: LockLevel) {
        self.0.store(level as u8, Ordering::Relaxed);
    }
}
#[cfg(not(unix))]
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex, OnceLock};

/// Per-path cross-process lock coordinator: the process-local aggregate
/// [`LockState`] plus **one** process-wide OS advisory lock (`std::fs::File`'s
/// 1.89 `lock`/`try_lock`/`unlock`), driven off the aggregate so all in-process
/// `Connection`s share a single OS lock (no intra-process self-conflict).
///
/// The mapping is **pessimistic**: the process holds an OS *exclusive* lock for
/// the whole duration of any write intent (`RESERVED` and up), and an OS *shared*
/// lock while only readers are active. This serialises cross-process writers
/// race-free (a single `try_lock`, never a release-then-reacquire that could drop
/// a writer's exclusivity), at the cost of blocking cross-process readers during a
/// write transaction — SQLite's byte-range `RESERVED` lock keeps readers during
/// writes, but std's whole-file locks cannot express that split (ROADMAP C9b). OS
/// locking is best-effort: a platform that errors (not `WouldBlock`) degrades to
/// the process-local behaviour; genuine contention surfaces as [`Error::Busy`].
struct CpLock {
    /// Process-local aggregate lock state (the source of truth within a process).
    state: LockState,
    /// The file path, for opening the OS-lock handle lazily.
    path: String,
    /// The process-wide OS-lock handle (opened on first lock).
    os: Option<fs::File>,
    /// The OS lock level the process currently holds (only `Unlocked`/`Shared`/
    /// `Exclusive` occur).
    os_level: LockLevel,
    /// Set once the platform reports the OS lock API is unusable — thereafter the
    /// coordinator is purely process-local.
    os_disabled: bool,
    /// Bumped whenever the process goes from holding no lock to holding one
    /// (see [`File::foreign_epoch`]).
    epoch: u64,
    /// The process's place in the OS queue for `SHARED` / `EXCLUSIVE` (see
    /// [`LockWaiter`]).
    waiter_sh: Option<Arc<LockWaiter>>,
    waiter_ex: Option<Arc<LockWaiter>>,
}

impl CpLock {
    fn new(path: &str) -> Self {
        CpLock {
            state: LockState::default(),
            path: String::from(path),
            os: None,
            os_level: LockLevel::Unlocked,
            os_disabled: false,
            epoch: next_epoch(),
            waiter_sh: None,
            waiter_ex: None,
        }
    }

    /// The OS lock the process should hold given the aggregate `state`.
    fn desired_os(&self) -> LockLevel {
        if self.state.has_write_intent() {
            LockLevel::Exclusive
        } else if self.state.reader_count() > 0 {
            LockLevel::Shared
        } else {
            LockLevel::Unlocked
        }
    }

    /// Reconcile the process-wide OS lock with [`desired_os`](Self::desired_os).
    /// Returns [`Error::Busy`] only on genuine cross-process contention (the OS
    /// reports `WouldBlock`); any other OS error disables OS locking and degrades
    /// to process-local coordination.
    fn reconcile(&mut self) -> Result<()> {
        self.reconcile_wait(false)
    }

    /// [`reconcile`](Self::reconcile), but when `wait` a `SHARED` acquisition
    /// blocks until a foreign writer's exclusive lock is released (see
    /// [`File::lock_wait`]) instead of reporting [`Error::Busy`].
    fn reconcile_wait(&mut self, wait: bool) -> Result<()> {
        if self.os_disabled {
            return Ok(());
        }
        let want = self.desired_os();
        if want == self.os_level {
            return Ok(());
        }
        if want != LockLevel::Unlocked && self.os.is_none() {
            // Open the data file purely for OS locking (it already exists — the
            // db is open). Fall back to a read-only handle for a read-only db.
            let opened = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.path)
                .or_else(|_| fs::OpenOptions::new().read(true).open(&self.path));
            match opened {
                Ok(f) => self.os = Some(f),
                Err(_) => {
                    self.os_disabled = true;
                    return Ok(());
                }
            }
        }
        // A queued waiter that already holds EXCLUSIVE for this process is
        // adopted by any acquisition from no lock (it was queued by a writer of
        // this process that is about to come back for it).
        if self.os_level == LockLevel::Unlocked
            && want != LockLevel::Unlocked
            && let Some(h) = take_acquired(&mut self.waiter_ex)
        {
            self.os = Some(h);
            self.os_level = LockLevel::Exclusive;
            if want == LockLevel::Exclusive {
                cancel(&mut self.waiter_sh);
            }
            return Ok(());
        }
        let Some(f) = self.os.as_ref() else {
            return Ok(());
        };
        // `Some(handle)`: the lock was obtained on a queued waiter's handle,
        // which replaces `self.os` (whose own lock, if any, was released).
        let mut adopt: Option<fs::File> = None;
        let res: core::result::Result<(), std::fs::TryLockError> = match want {
            LockLevel::Unlocked => {
                let _ = f.unlock();
                Ok(())
            }
            LockLevel::Shared if self.os_level == LockLevel::Exclusive => {
                // Downgrade EX → SH (blocking; there are no cross-process holders
                // to wait on since we hold exclusive).
                f.lock_shared().map_err(std::fs::TryLockError::Error)
            }
            LockLevel::Shared => match f.try_lock_shared() {
                Err(std::fs::TryLockError::WouldBlock) if wait => {
                    match queued(&mut self.waiter_sh, &self.path, false) {
                        Some(h) => {
                            adopt = Some(h);
                            Ok(())
                        }
                        None => Err(std::fs::TryLockError::WouldBlock),
                    }
                }
                r => r,
            },
            LockLevel::Exclusive if self.os_level == LockLevel::Shared => {
                // SH → EX. Whole-file locks cannot be upgraded atomically
                // (`flock(2)` drops the old lock before taking the new one, and
                // a refused non-blocking upgrade leaves *no* lock; elsewhere a
                // handle's own SH may conflict with its EX). So release, try EX
                // (queued, when waiting), and on refusal take SHARED back: this
                // process's readers must keep the lock they think they hold. A
                // foreign writer that slips into the gap is waited out (blocking
                // `lock_shared`) rather than leaving those readers unprotected.
                let _ = f.unlock();
                let r = match f.try_lock() {
                    Err(std::fs::TryLockError::WouldBlock) if wait => {
                        match queued(&mut self.waiter_ex, &self.path, true) {
                            Some(h) => {
                                adopt = Some(h);
                                Ok(())
                            }
                            None => Err(std::fs::TryLockError::WouldBlock),
                        }
                    }
                    r => r,
                };
                if r.is_err() && !matches!(f.try_lock_shared(), Ok(())) {
                    let _ = f.lock_shared();
                    // A foreign writer may have committed in the gap.
                    self.epoch = next_epoch();
                }
                r
            }
            LockLevel::Exclusive => match f.try_lock() {
                Err(std::fs::TryLockError::WouldBlock) if wait => {
                    match queued(&mut self.waiter_ex, &self.path, true) {
                        Some(h) => {
                            adopt = Some(h);
                            Ok(())
                        }
                        None => Err(std::fs::TryLockError::WouldBlock),
                    }
                }
                r => r,
            },
            _ => Ok(()),
        };
        match res {
            Ok(()) => {
                if let Some(h) = adopt {
                    self.os = Some(h);
                }
                self.os_level = want;
                // The process has the lock it queued for: a still-queued waiter
                // must let go of whatever it gets at once instead of holding it.
                match want {
                    LockLevel::Exclusive => {
                        cancel(&mut self.waiter_ex);
                        cancel(&mut self.waiter_sh);
                    }
                    LockLevel::Shared => cancel(&mut self.waiter_sh),
                    _ => {}
                }
                Ok(())
            }
            Err(std::fs::TryLockError::WouldBlock) => Err(Error::Busy),
            Err(std::fs::TryLockError::Error(_)) => {
                // The platform can't advisory-lock — degrade to process-local.
                self.os_disabled = true;
                self.os = None;
                self.os_level = LockLevel::Unlocked;
                Ok(())
            }
        }
    }
}

/// How long one [`File::lock_wait`] call waits for its queued lock before
/// reporting `Busy` (the caller's busy handler calls again; the place in the
/// queue is kept).
const QUEUE_SLICE: core::time::Duration = core::time::Duration::from_millis(100);

/// How long a waiter thread that got the lock holds it for the process to take
/// it over before giving it up (the process may be sleeping in its busy
/// handler between two attempts).
const QUEUE_HOLD: core::time::Duration = core::time::Duration::from_millis(250);

/// A thread **queued in the OS** for a lock on its own handle to the file, so
/// that a process waiting for a lock another process holds gets it when that
/// holder releases — instead of polling for the instant the file happens to
/// be free, which a writer committing back to back may never leave. Once the
/// thread has the lock it hands its handle over: the process adopts it as its
/// lock handle. A holder that never releases costs at most one parked thread
/// per file and lock kind.
#[derive(Default)]
struct LockWaiter {
    state: Mutex<WaiterState>,
    cv: std::sync::Condvar,
}

#[derive(Default)]
struct WaiterState {
    /// The thread's handle, holding the lock, until the process takes it.
    handle: Option<fs::File>,
    /// The process no longer wants this waiter's lock (it has its own).
    cancelled: bool,
    /// The thread has ended.
    exited: bool,
}

/// Wait up to [`QUEUE_SLICE`] for the lock `slot`'s waiter thread is queued
/// for (spawning one if none is live), and return its handle — holding the
/// lock — once it has it. `None`: not yet (the thread stays queued).
fn queued(slot: &mut Option<Arc<LockWaiter>>, path: &str, exclusive: bool) -> Option<fs::File> {
    let live = slot
        .as_ref()
        .is_some_and(|w| w.state.lock().is_ok_and(|s| !s.exited && !s.cancelled));
    if !live {
        let handle = fs::File::open(path).ok()?;
        let w = Arc::new(LockWaiter::default());
        let tw = Arc::clone(&w);
        std::thread::Builder::new()
            .name("graphitesql-lock-wait".into())
            .spawn(move || {
                let got = if exclusive {
                    handle.lock()
                } else {
                    handle.lock_shared()
                };
                let Ok(mut st) = tw.state.lock() else { return };
                if got.is_ok() && !st.cancelled {
                    st.handle = Some(handle);
                    tw.cv.notify_all();
                    let deadline = std::time::Instant::now() + QUEUE_HOLD;
                    while st.handle.is_some() && !st.cancelled {
                        let left = deadline.saturating_duration_since(std::time::Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        st = match tw.cv.wait_timeout(st, left) {
                            Ok((g, _)) => g,
                            Err(_) => return,
                        };
                    }
                    // Not taken in time: give the lock up.
                    st.handle = None;
                }
                st.exited = true;
                tw.cv.notify_all();
            })
            .ok()?;
        *slot = Some(w);
    }
    let taken = {
        let w = slot.as_ref()?;
        let st = w.state.lock().ok()?;
        let (mut st, _) =
            w.cv.wait_timeout_while(st, QUEUE_SLICE, |s| s.handle.is_none() && !s.exited)
                .ok()?;
        let h = st.handle.take();
        w.cv.notify_all();
        h
    };
    if taken.is_some() {
        *slot = None;
    }
    taken
}

/// The handle of `slot`'s waiter if it already holds its lock (no waiting).
fn take_acquired(slot: &mut Option<Arc<LockWaiter>>) -> Option<fs::File> {
    let h = {
        let w = slot.as_ref()?;
        let mut st = w.state.lock().ok()?;
        let h = st.handle.take();
        w.cv.notify_all();
        h
    };
    if h.is_some() {
        *slot = None;
    }
    h
}

/// Withdraw `slot`'s waiter: whatever it holds or later gets is released.
fn cancel(slot: &mut Option<Arc<LockWaiter>>) {
    if let Some(w) = slot.take()
        && let Ok(mut st) = w.state.lock()
    {
        st.cancelled = true;
        st.handle = None;
        w.cv.notify_all();
    }
}

/// A fresh [`File::foreign_epoch`] value — process-unique, so a coordinator
/// retired and re-created for the same path never repeats an epoch a
/// longer-lived wal-index has already seen.
fn next_epoch() -> u64 {
    static EPOCH: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
    EPOCH.fetch_add(1, Ordering::Relaxed)
}

/// Process-global registry of per-path [`CpLock`] coordinators. Real files are
/// process-global, so every `StdFile` handle to the same path shares one
/// coordinator (and thus one process-wide OS lock).
fn lock_registry() -> &'static Mutex<HashMap<String, Arc<Mutex<CpLock>>>> {
    static REG: OnceLock<Mutex<HashMap<String, Arc<Mutex<CpLock>>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The shared lock coordinator for `path`, creating it on first use.
fn locks_for(path: &str) -> Arc<Mutex<CpLock>> {
    let mut reg = lock_registry().lock().expect("lock registry poisoned");
    reg.entry(path.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(CpLock::new(path))))
        .clone()
}

/// Process-global registry of per-path wal-indexes (ROADMAP C9c). Real files are
/// process-global, so every `StdFile` handle to the same `-wal` path shares one
/// wal-index, letting multiple in-process `Connection`s read WAL frames
/// coherently. Like [`lock_registry`], this is process-local coordination (no
/// cross-process `-shm`); a host needing multi-process WAL supplies its own VFS.
fn wal_index_registry() -> &'static Mutex<HashMap<String, crate::pager::SharedWalIndex>> {
    static REG: OnceLock<Mutex<HashMap<String, crate::pager::SharedWalIndex>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The shared wal-index for `path`, creating it on first use.
fn wal_index_for(path: &str) -> crate::pager::SharedWalIndex {
    let mut reg = wal_index_registry()
        .lock()
        .expect("wal-index registry poisoned");
    reg.entry(path.to_string()).or_default().clone()
}

/// A virtual file system over the real local file system.
#[derive(Debug, Default, Clone, Copy)]
pub struct StdVfs;

impl StdVfs {
    /// Create a `StdVfs`.
    pub fn new() -> StdVfs {
        StdVfs
    }
}

fn io_err<E: core::fmt::Display>(e: E) -> Error {
    Error::Io(e.to_string())
}

impl Vfs for StdVfs {
    fn open(&self, path: &str, flags: OpenFlags) -> Result<Box<dyn File>> {
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        if flags.write {
            opts.write(true);
        }
        if flags.create {
            opts.create(true);
        }
        let file = opts.open(path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Error::CantOpen(String::from(path)),
            _ => io_err(e),
        })?;
        Ok(Box::new(StdFile {
            inner: Mutex::new(Some(file)),
            locks: locks_for(path),
            wal_index: wal_index_for(path),
            level: AtomicLockLevel::new(LockLevel::Unlocked),
            path: String::from(path),
            deleted: AtomicBool::new(false),
            dir_sync: AtomicBool::new(false),
            presence: AtomicBool::new(false),
            ident: Mutex::new(None),
        }))
    }

    fn open_companion(&self, path: &str) -> Result<Box<dyn File>> {
        match self.open(path, OpenFlags::READ_WRITE) {
            Err(Error::CantOpen(_)) => {}
            r => return r,
        }
        // Absent: a handle in the deleted state, which reads as empty (or as
        // whatever file someone else creates meanwhile) and creates the file
        // on its first write.
        Ok(Box::new(StdFile {
            inner: Mutex::new(None),
            locks: locks_for(path),
            wal_index: wal_index_for(path),
            level: AtomicLockLevel::new(LockLevel::Unlocked),
            path: String::from(path),
            deleted: AtomicBool::new(true),
            dir_sync: AtomicBool::new(false),
            presence: AtomicBool::new(false),
            ident: Mutex::new(None),
        }))
    }

    fn delete(&self, path: &str) -> Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_err(e)),
        }
    }

    fn exists(&self, path: &str) -> Result<bool> {
        Ok(fs::metadata(path).is_ok())
    }
}

/// A handle to one real file.
pub struct StdFile {
    /// The open file; `None` for a companion file not created yet (see
    /// [`Vfs::open_companion`]), which is then in the `deleted` state.
    inner: Mutex<Option<fs::File>>,
    /// The process-shared cross-process lock coordinator for this file's path.
    locks: Arc<Mutex<CpLock>>,
    /// The process-shared wal-index for this file's path (ROADMAP C9c).
    wal_index: crate::pager::SharedWalIndex,
    /// The lock level this handle currently holds. Atomic so `lock`/`unlock` can
    /// take `&self` (see [`File::lock`]) without making `StdFile` `!Sync`.
    level: AtomicLockLevel,
    /// (journal modes) The path this handle was opened with, so a
    /// [`File::delete_self`] can unlink it and a later write re-create it.
    path: String,
    /// (journal modes) Set after [`File::delete_self`]: the open descriptor
    /// refers to an unlinked file and must be replaced before it is used.
    deleted: AtomicBool,
    /// (journal modes) The file was re-created: the next sync also syncs its
    /// directory so the new directory entry is durable (`UNIXFILE_DIRSYNC`).
    dir_sync: AtomicBool,
    /// Set by [`File::hold_presence`]: while the handle has the file open it
    /// holds an OS *shared* lock on it (on its own descriptor, so every
    /// handle counts, in this process or another), which
    /// [`File::sole_opener`] probes for. Unix only: elsewhere whole-file
    /// locks are mandatory, and a shared lock would block other handles'
    /// writes.
    presence: AtomicBool,
    /// The `(device, inode)` of the open file, once [`File::refresh_path`]
    /// has looked it up: it cannot change while the descriptor is the same,
    /// so only the path needs a `stat` per transaction. Reset whenever the
    /// descriptor is replaced.
    ident: Mutex<Option<(u64, u64)>>,
}

impl StdFile {
    fn with<R>(&self, f: impl FnOnce(&mut fs::File) -> std::io::Result<R>) -> Result<R> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| Error::Io("poisoned file lock".into()))?;
        match guard.as_mut() {
            Some(file) => f(file).map_err(io_err),
            None => Err(Error::Io(String::from("file not created yet"))),
        }
    }

    /// After a [`File::delete_self`], point the handle at the path's current
    /// file again: re-create it when `create` (a write), else re-open it if
    /// someone else created it meanwhile. Returns whether a live file is open.
    fn revive(&self, create: bool) -> Result<bool> {
        if !self.deleted.load(Ordering::Acquire) {
            return Ok(true);
        }
        let mut opts = fs::OpenOptions::new();
        opts.read(true).write(true).create(create);
        match opts.open(&self.path) {
            Ok(f) => {
                if !self.announce(&f)? {
                    // The path's file is being deleted by its last other
                    // opener: it reads as gone.
                    return if create { Err(Error::Busy) } else { Ok(false) };
                }
                let mut guard = self
                    .inner
                    .lock()
                    .map_err(|_| Error::Io("poisoned file lock".into()))?;
                *guard = Some(f);
                if let Ok(mut id) = self.ident.lock() {
                    *id = None;
                }
                self.deleted.store(false, Ordering::Release);
                if create {
                    self.dir_sync.store(true, Ordering::Release);
                }
                Ok(true)
            }
            Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io_err(e)),
        }
    }

    /// Take the [presence](StdFile::presence) lock on `f`, just opened at
    /// this handle's path, when the handle holds one. `false`: the file is
    /// being deleted — another handle holds it exclusively (its last opener
    /// closing), or it was unlinked before the lock was had — so `f` must not
    /// be used.
    fn announce(&self, f: &fs::File) -> Result<bool> {
        if !self.presence.load(Ordering::Acquire) {
            return Ok(true);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            match f.try_lock_shared() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
                // No advisory locks here: nothing to announce, and
                // `sole_opener` cannot succeed either.
                Err(std::fs::TryLockError::Error(_)) => return Ok(true),
            }
            // A closer unlinks the file while it holds it exclusively, so a
            // file still at the path now is one it did not delete.
            let open = f.metadata().map_err(io_err)?;
            match fs::metadata(&self.path) {
                Ok(m) => Ok(m.dev() == open.dev() && m.ino() == open.ino()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(io_err(e)),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = f;
            Ok(true)
        }
    }

    /// [`File::lock`] (`wait` false) / [`File::lock_wait`] (`wait` true).
    fn lock_impl(&self, level: LockLevel, wait: bool) -> Result<()> {
        let from = self.level.get();
        let mut s = self
            .locks
            .lock()
            .map_err(|_| Error::Io("lock state poisoned".into()))?;
        // Process-local first (source of truth within the process), then reconcile
        // the process-wide OS lock; on cross-process contention roll the local
        // acquire back so the handle's state stays consistent.
        let was_idle = s.state.reader_count() == 0 && !s.state.has_write_intent();
        if from < LockLevel::Shared && level > LockLevel::Shared {
            // Straight from no lock to a write lock (`File::lock_wait`): the
            // local state passes through SHARED, the OS lock goes straight to
            // exclusive — one queued acquisition, no upgrade.
            s.state.acquire(from, LockLevel::Shared)?;
            if let Err(e) = s.state.acquire(LockLevel::Shared, level) {
                s.state.release(LockLevel::Shared, from);
                return Err(e);
            }
        } else {
            s.state.acquire(from, level)?;
        }
        if was_idle {
            // Nothing in this process held a lock: another process may have
            // written since. (Bumped even if the OS acquire below fails — a
            // spurious bump only costs the pager one re-check.)
            s.epoch = next_epoch();
        }
        if let Err(e) = s.reconcile_wait(wait) {
            s.state.release(level, from);
            let _ = s.reconcile();
            return Err(e);
        }
        drop(s);
        if level > from {
            self.level.set(level);
        }
        Ok(())
    }

    /// Sync the directory holding this file (SQLite's `unixSync` with
    /// `UNIXFILE_DIRSYNC`). Best effort, as in SQLite: a directory that
    /// cannot be opened (or synced) is not an error.
    fn sync_dir(&self) {
        let path = std::path::Path::new(&self.path);
        let dir = match path.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => std::path::Path::new("."),
        };
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
}

impl Drop for StdFile {
    fn drop(&mut self) {
        if let Ok(mut s) = self.locks.lock() {
            s.state.release(self.level.get(), LockLevel::Unlocked);
            let _ = s.reconcile();
        }
        // The last handle to the path: retire its coordinator, closing the
        // descriptor it keeps for OS locking (else every database ever opened
        // would hold one open for the rest of the process).
        if let Ok(mut reg) = lock_registry().lock()
            && Arc::strong_count(&self.locks) == 2
            && reg
                .get(&self.path)
                .is_some_and(|l| Arc::ptr_eq(l, &self.locks))
        {
            reg.remove(&self.path);
        }
    }
}

impl File for StdFile {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        if !self.revive(false)? {
            return Err(Error::Io(String::from("read past end of a deleted file")));
        }
        // One positioned `pread` on unix (what SQLite's `seekAndRead` issues)
        // instead of a `lseek` + `read` pair.
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.with(|f| f.read_exact_at(buf, offset))
        }
        #[cfg(not(unix))]
        self.with(|f| {
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(buf)
        })
    }

    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> Result<()> {
        self.revive(true)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.with(|f| f.write_all_at(buf, offset))
        }
        #[cfg(not(unix))]
        self.with(|f| {
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(buf)
        })
    }

    fn truncate(&mut self, size: u64) -> Result<()> {
        if !self.revive(size > 0)? {
            return Ok(()); // a deleted file is already empty
        }
        self.with(|f| f.set_len(size))
    }

    fn sync(&mut self) -> Result<()> {
        if self.deleted.load(Ordering::Acquire) {
            return Ok(()); // nothing written since the delete
        }
        self.with(|f| f.sync_all())?;
        if self.dir_sync.swap(false, Ordering::AcqRel) {
            self.sync_dir();
        }
        Ok(())
    }

    fn size(&self) -> Result<u64> {
        if !self.revive(false)? {
            return Ok(0);
        }
        self.with(|f| Ok(f.metadata()?.len()))
    }

    fn delete_self(&mut self) -> Result<bool> {
        if self.deleted.load(Ordering::Acquire) {
            return Ok(true);
        }
        match fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_err(e)),
        }
        self.deleted.store(true, Ordering::Release);
        self.dir_sync.store(false, Ordering::Release);
        if self.presence.load(Ordering::Acquire)
            && let Ok(mut g) = self.inner.lock()
        {
            // Let go of the unlinked file (and the lock on it) at once.
            *g = None;
        }
        Ok(true)
    }

    fn refresh_path(&self) -> Result<()> {
        if self.deleted.load(Ordering::Acquire) {
            return Ok(()); // already re-resolved by the next access
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // Under the descriptor's lock, so a concurrent `revive` cannot
            // pair the old identity with the new descriptor.
            let open = {
                let guard = self
                    .inner
                    .lock()
                    .map_err(|_| Error::Io("poisoned file lock".into()))?;
                let mut id = self
                    .ident
                    .lock()
                    .map_err(|_| Error::Io("poisoned file lock".into()))?;
                match *id {
                    Some(known) => known,
                    None => {
                        let f = guard
                            .as_ref()
                            .ok_or_else(|| Error::Io(String::from("file not created yet")))?;
                        let m = f.metadata().map_err(io_err)?;
                        *id = Some((m.dev(), m.ino()));
                        (m.dev(), m.ino())
                    }
                }
            };
            let replaced = match fs::metadata(&self.path) {
                Ok(m) => m.dev() != open.0 || m.ino() != open.1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                Err(e) => return Err(io_err(e)),
            };
            if replaced {
                // Same state as after our own `delete_self`: reads see the
                // path's current file (or nothing), a write re-creates it.
                self.deleted.store(true, Ordering::Release);
                self.dir_sync.store(false, Ordering::Release);
            }
        }
        Ok(())
    }

    fn hold_presence(&self) -> Result<()> {
        if !cfg!(unix) || self.presence.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if self.deleted.load(Ordering::Acquire) {
            return Ok(()); // announced when it is (re)opened
        }
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| Error::Io("poisoned file lock".into()))?;
        if let Some(f) = guard.as_ref()
            && !self.announce(f)?
        {
            // Being deleted under us: follow the path from now on.
            *guard = None;
            self.deleted.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn sole_opener(&self) -> Result<bool> {
        if !self.presence.load(Ordering::Acquire) || self.deleted.load(Ordering::Acquire) {
            return Ok(false);
        }
        let guard = self
            .inner
            .lock()
            .map_err(|_| Error::Io("poisoned file lock".into()))?;
        let Some(f) = guard.as_ref() else {
            return Ok(false);
        };
        // Converting this descriptor's shared lock: refused while any other
        // descriptor holds one.
        match f.try_lock() {
            Ok(()) => Ok(true),
            Err(_) => {
                // A refused conversion may have dropped the shared lock:
                // keep announcing.
                let _ = f.try_lock_shared();
                Ok(false)
            }
        }
    }

    fn sole_handle_in_process(&self) -> bool {
        // The registry holds one reference, every handle on the path another.
        Arc::strong_count(&self.locks) == 2
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        self.lock_impl(level, false)
    }

    fn lock_wait(&self, level: LockLevel) -> Result<()> {
        self.lock_impl(level, true)
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        let from = self.level.get();
        let mut s = self
            .locks
            .lock()
            .map_err(|_| Error::Io("lock state poisoned".into()))?;
        s.state.release(from, level);
        let _ = s.reconcile();
        drop(s);
        if level < from {
            self.level.set(level);
        }
        Ok(())
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        // In-process holders are tracked in the shared aggregate state. A
        // *cross-process* write intent is covered by the pessimistic CpLock
        // model: a foreign writer holds the OS-exclusive lock for its whole
        // transaction, so this connection's SHARED acquire already failed with
        // `Busy` before hot-journal detection could ask this question.
        let s = self
            .locks
            .lock()
            .map_err(|_| Error::Io("lock state poisoned".into()))?;
        Ok(s.state.has_write_intent())
    }

    fn wal_index(&self) -> Option<crate::pager::SharedWalIndex> {
        Some(self.wal_index.clone())
    }

    fn foreign_epoch(&self) -> Option<u64> {
        let s = self.locks.lock().ok()?;
        Some(s.epoch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    // `StdFile` is public API and was `Send + Sync + RefUnwindSafe` in 0.1.0.
    // A `Cell`-based lock level silently regresses those auto-traits (and would
    // block a thread-safe `Connection`); this compile-time check guards it.
    const _: fn() = || {
        fn assert<T: Send + Sync + std::panic::RefUnwindSafe + std::panic::UnwindSafe>() {}
        assert::<StdFile>();
    };

    fn temp_path(name: &str) -> String {
        let mut p = std::env::temp_dir();
        // Disambiguate within the test process without needing Date/random.
        p.push(format!("graphitesql-test-{}-{name}", std::process::id()));
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn write_read_truncate_roundtrip() {
        let vfs = StdVfs::new();
        let path = temp_path("rt");
        let _ = vfs.delete(&path);

        let mut f = vfs.open(&path, OpenFlags::READ_WRITE_CREATE).unwrap();
        f.write_all_at(b"graphite", 0).unwrap();
        f.sync().unwrap();
        assert_eq!(f.size().unwrap(), 8);

        let mut buf = [0u8; 4];
        f.read_exact_at(&mut buf, 4).unwrap();
        assert_eq!(&buf, b"hite");

        f.truncate(4).unwrap();
        assert_eq!(f.size().unwrap(), 4);

        vfs.delete(&path).unwrap();
        assert!(!vfs.exists(&path).unwrap());
    }

    #[test]
    fn open_missing_readonly_errors() {
        let vfs = StdVfs::new();
        let path = temp_path("missing");
        let _ = vfs.delete(&path);
        assert!(matches!(
            vfs.open(&path, OpenFlags::READ_ONLY),
            Err(Error::CantOpen(_))
        ));
    }
}
