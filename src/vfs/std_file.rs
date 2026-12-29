//! A [`Vfs`] backed by real files via `std::fs` (feature `std`).
//!
//! Positioned I/O uses the safe `std::os::unix::fs::FileExt` (`pread`/`pwrite`)
//! on unix and falls back to `Seek` + `Read`/`Write` elsewhere, behind a
//! `Mutex` so reads can take `&self` — no `unsafe` either way.
//!
//! Cross-process locking follows SQLite's byte-range protocol on the
//! lock-byte page (through the in-house `oscall` crate, see `range_lock`), so
//! graphitesql and sqlite3 processes can work on one database together.

use super::{File, LockLevel, LockState, OpenFlags, Vfs};
use crate::error::{Error, Result};
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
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
#[cfg(not(any(unix, target_os = "fullrust")))]
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex, OnceLock};

/// Per-path cross-process lock coordinator: the process-local aggregate
/// [`LockState`] (the source of truth among this process's connections, as
/// SQLite's `unixInodeInfo` is) plus **one** process-wide descriptor carrying
/// the process's OS locks, driven off the aggregate so in-process connections
/// never conflict with each other at the OS level.
///
/// On Unix and Windows the OS locks are SQLite's own byte-range locks on the
/// lock-byte page (see `range_lock`): `SHARED` for readers, `RESERVED` for the
/// writer, `PENDING` and the exclusive `SHARED` range for a commit — so
/// graphitesql and sqlite3 processes coordinate as two sqlite3 processes do,
/// and readers keep reading while another process holds `RESERVED`. A database
/// in WAL mode is the exception: graphitesql keeps its wal-index per process
/// (no `-shm`), so a WAL write transaction holds the exclusive `SHARED` range
/// throughout, keeping other processes out while the log changes.
///
/// Where byte-range locks are unavailable (the platform or file system lacks
/// them) it falls back to a whole-file lock (`std::fs::File::lock`), mapped
/// pessimistically: exclusive for the whole duration of any write intent,
/// shared while only readers are active. If even that is unusable the
/// coordinator degrades to process-local locking. Genuine contention surfaces
/// as [`Error::Busy`].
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
    /// (see [`File::foreign_epoch`]). Atomic and shared with every handle on
    /// the path, so `foreign_epoch` — asked right after each lock is taken —
    /// reads it without taking the coordinator's mutex again; it is only
    /// written under that mutex.
    epoch: Arc<AtomicU64>,
    /// The process's place in the OS queue for `SHARED` / `EXCLUSIVE` (see
    /// [`LockWaiter`]).
    waiter_sh: Option<Arc<LockWaiter>>,
    waiter_ex: Option<Arc<LockWaiter>>,
    /// The byte-range locks held on [`os`](Self::os) — `None` once the
    /// coordinator fell back to the whole-file lock.
    #[cfg(any(unix, windows, target_os = "fullrust"))]
    ranges: Option<super::range_lock::Ranges>,
    /// For the current write intent: whether the database is in WAL mode
    /// (read from its header when the write intent began).
    #[cfg(any(unix, windows, target_os = "fullrust"))]
    wal_write: Option<bool>,
    /// The byte the last refused byte-range lock waits on.
    #[cfg(any(unix, windows, target_os = "fullrust"))]
    busy_on: Option<u64>,
    /// Threads queued on the `PENDING` / `RESERVED` byte (see
    /// [`Wake`](super::range_lock::Wake)).
    #[cfg(any(unix, windows, target_os = "fullrust"))]
    wake_pending: Option<Arc<super::range_lock::Wake>>,
    #[cfg(any(unix, windows, target_os = "fullrust"))]
    wake_reserved: Option<Arc<super::range_lock::Wake>>,
}

impl CpLock {
    fn new(path: &str) -> Self {
        CpLock {
            state: LockState::default(),
            path: String::from(path),
            os: None,
            os_level: LockLevel::Unlocked,
            os_disabled: false,
            epoch: Arc::new(AtomicU64::new(next_epoch())),
            waiter_sh: None,
            waiter_ex: None,
            #[cfg(any(unix, windows, target_os = "fullrust"))]
            ranges: Some(super::range_lock::Ranges::default()),
            #[cfg(any(unix, windows, target_os = "fullrust"))]
            wal_write: None,
            #[cfg(any(unix, windows, target_os = "fullrust"))]
            busy_on: None,
            #[cfg(any(unix, windows, target_os = "fullrust"))]
            wake_pending: None,
            #[cfg(any(unix, windows, target_os = "fullrust"))]
            wake_reserved: None,
        }
    }

    /// Open the process-wide lock descriptor if it is not open yet. `false`
    /// when it cannot be (OS locking is then disabled).
    fn open_os(&mut self) -> bool {
        if self.os.is_some() {
            return true;
        }
        // Open the data file purely for OS locking (it already exists — the
        // db is open). Fall back to a read-only handle for a read-only db.
        let opened = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
            .or_else(|_| fs::OpenOptions::new().read(true).open(&self.path));
        match opened {
            Ok(f) => {
                self.os = Some(f);
                true
            }
            Err(_) => {
                self.os_disabled = true;
                false
            }
        }
    }

    /// The byte-range locks the process should hold given the aggregate
    /// `state` (`None`: not in byte-range mode).
    #[cfg(any(unix, windows, target_os = "fullrust"))]
    fn reconcile_ranges(&mut self) -> Option<Result<()>> {
        use super::range_lock::{self, Fail, Ranges};
        use oscall::fs::LockKind;
        let mut held = self.ranges?;
        if self.os_disabled {
            return Some(Ok(()));
        }
        let st = &self.state;
        let intent = st.has_write_intent();
        let mut want = Ranges {
            shared: (intent || st.reader_count() > 0).then_some(LockKind::Shared),
            reserved: st.has_reserved(),
            pending: st.has_pending(),
        };
        if st.has_exclusive() {
            want.shared = Some(LockKind::Exclusive);
        }
        if !intent {
            self.wal_write = None;
        }
        if want == held {
            return Some(Ok(()));
        }
        if want.shared.is_some() && !self.open_os() {
            return Some(Ok(()));
        }
        if self.os.is_none() {
            // Nothing held and nothing wanted that needs the descriptor.
            return Some(Ok(()));
        }
        if want.reserved && !held.reserved && !held.write_intent() {
            if let Some(h) = take_acquired(&mut self.waiter_ex) {
                // A thread of this process queued for the write lock and got
                // it (with SHARED) on a descriptor of its own: that
                // descriptor becomes the process's (the old one's SHARED,
                // now redundant, goes with it).
                self.os = Some(h);
                held = Ranges {
                    shared: Some(LockKind::Shared),
                    reserved: true,
                    pending: false,
                };
            }
        } else if held.reserved {
            cancel(&mut self.waiter_ex);
        }
        let Some(f) = self.os.as_ref() else {
            return Some(Ok(()));
        };
        let mut r = Ok(());
        if intent && self.wal_write.is_none() {
            // A write intent begins: first SHARED (the header is stable
            // under it), then see whether the file is in WAL mode.
            let reader = Ranges {
                shared: Some(held.shared.unwrap_or(LockKind::Shared)),
                ..held
            };
            r = range_lock::transition(f, &mut held, reader);
            if r.is_ok() {
                self.wal_write = Some(range_lock::wal_mode(f));
            }
        }
        if self.wal_write == Some(true) {
            want = Ranges {
                shared: Some(LockKind::Exclusive),
                reserved: true,
                pending: true,
            };
        }
        if r.is_ok() {
            r = range_lock::transition(f, &mut held, want);
        }
        self.ranges = Some(held);
        Some(match r {
            Ok(()) => {
                self.busy_on = None;
                Ok(())
            }
            Err(Fail::Busy(byte)) => {
                self.busy_on = Some(byte);
                Err(Error::Busy)
            }
            Err(Fail::Io(e)) => Err(Error::Io(e)),
            Err(Fail::Unsupported) => {
                // No byte-range locks here: release whatever was taken and
                // use the whole-file lock from now on.
                let _ = range_lock::transition(f, &mut held, Ranges::default());
                self.ranges = None;
                return None;
            }
        })
    }

    /// The descriptor carrying the process's byte-range locks, when the
    /// coordinator is in byte-range mode and the process holds no lock at
    /// all: the case of every autocommit statement's `SHARED` lock in a
    /// process with one connection on the file, taken without
    /// [`reconcile`](Self::reconcile)'s general bookkeeping.
    #[cfg(any(unix, windows, target_os = "fullrust"))]
    fn idle_ranges_fd(&self) -> Option<&fs::File> {
        let st = &self.state;
        (self.ranges == Some(super::range_lock::Ranges::default())
            && !self.os_disabled
            && st.reader_count() == 0
            && !st.has_write_intent())
        .then_some(())?;
        self.os.as_ref()
    }

    /// `UNLOCKED → SHARED` for a handle while the process holds no lock on
    /// the file: exactly what [`reconcile`](Self::reconcile) does then (the
    /// transient `PENDING`, the `SHARED` range), on the short path. `false`
    /// when that is not the situation, or the OS refused the lock — the
    /// caller then goes the general way (which reports the refusal).
    #[cfg(any(unix, windows, target_os = "fullrust"))]
    fn shared_from_idle(&mut self) -> bool {
        use super::range_lock::{self, Ranges};
        let Some(f) = self.idle_ranges_fd() else {
            return false;
        };
        if range_lock::take_shared(f, true).is_err() {
            return false;
        }
        self.ranges = Some(Ranges {
            shared: Some(oscall::fs::LockKind::Shared),
            ..Ranges::default()
        });
        // Cannot fail: nothing in the process holds a lock.
        let _ = self.state.acquire(LockLevel::Unlocked, LockLevel::Shared);
        self.epoch.store(next_epoch(), Ordering::Release);
        self.wal_write = None;
        self.busy_on = None;
        true
    }

    /// `SHARED → UNLOCKED` for the one handle of the process that holds a
    /// lock on the file, holding nothing but `SHARED`: let the `SHARED` range
    /// go, as [`reconcile`](Self::reconcile) would. `false` (nothing done)
    /// in any other situation.
    #[cfg(any(unix, windows, target_os = "fullrust"))]
    fn unlock_last_reader(&mut self) -> bool {
        use super::range_lock::{self, Ranges};
        let st = &self.state;
        let reader = Ranges {
            shared: Some(oscall::fs::LockKind::Shared),
            ..Ranges::default()
        };
        if self.ranges != Some(reader)
            || self.os_disabled
            || st.reader_count() != 1
            || st.has_write_intent()
        {
            return false;
        }
        let Some(f) = self.os.as_ref() else {
            return false;
        };
        range_lock::drop_shared(f);
        self.ranges = Some(Ranges::default());
        self.state.release(LockLevel::Shared, LockLevel::Unlocked);
        self.wal_write = None;
        true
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
        #[cfg(any(unix, windows, target_os = "fullrust"))]
        if let Some(r) = self.reconcile_ranges() {
            return r;
        }
        if self.os_disabled {
            return Ok(());
        }
        let want = self.desired_os();
        if want == self.os_level {
            return Ok(());
        }
        if want != LockLevel::Unlocked && !self.open_os() {
            return Ok(());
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
                    self.epoch.store(next_epoch(), Ordering::Release);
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
    let handle = || fs::File::open(path).ok();
    let acquire = move |h: &fs::File| {
        if exclusive {
            h.lock().is_ok()
        } else {
            h.lock_shared().is_ok()
        }
    };
    if !waiter_live(slot) {
        *slot = Some(spawn_waiter(handle()?, acquire)?);
    }
    let taken = wait_waiter(slot.as_ref()?, QUEUE_SLICE, true);
    if taken.is_some() {
        *slot = None;
    }
    taken
}

/// Whether `slot` holds a waiter that is still queued or holding its lock.
fn waiter_live(slot: &Option<Arc<LockWaiter>>) -> bool {
    slot.as_ref()
        .is_some_and(|w| w.state.lock().is_ok_and(|s| !s.exited && !s.cancelled))
}

/// Start a waiter thread that blocks in `acquire` on `handle` and, if that
/// takes the lock, holds it for up to [`QUEUE_HOLD`] for the process to take
/// over (see [`LockWaiter`]).
fn spawn_waiter(
    handle: fs::File,
    acquire: impl FnOnce(&fs::File) -> bool + Send + 'static,
) -> Option<Arc<LockWaiter>> {
    let w = Arc::new(LockWaiter::default());
    let tw = Arc::clone(&w);
    std::thread::Builder::new()
        .name("graphitesql-lock-wait".into())
        .spawn(move || {
            let got = acquire(&handle);
            let Ok(mut st) = tw.state.lock() else { return };
            if got && !st.cancelled {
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
    Some(w)
}

/// Wait up to `timeout` for `w` to hold its lock (or give up). With `take`,
/// return its handle once it does; without, leave the handle with it (for a
/// later [`take_acquired`]) and return `None`.
fn wait_waiter(w: &LockWaiter, timeout: core::time::Duration, take: bool) -> Option<fs::File> {
    let st = w.state.lock().ok()?;
    let (mut st, _) =
        w.cv.wait_timeout_while(st, timeout, |s| s.handle.is_none() && !s.exited)
            .ok()?;
    if !take {
        return None;
    }
    let h = st.handle.take();
    w.cv.notify_all();
    h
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

/// The thread queued on the byte a lock waits for (see [`StdFile::lock_once`]).
#[cfg(any(unix, windows, target_os = "fullrust"))]
type Waker = Option<Arc<super::range_lock::Wake>>;
#[cfg(not(any(unix, windows, target_os = "fullrust")))]
type Waker = Option<core::convert::Infallible>;

#[cfg(any(unix, windows, target_os = "fullrust"))]
impl CpLock {
    /// The thread queued on the byte the last byte-range refusal waits on
    /// (started if none is waiting yet): `None` when that is not a byte
    /// worth queuing on.
    fn waker(&mut self) -> Waker {
        use super::range_lock::{PENDING_BYTE, RESERVED_BYTE, Wake};
        let byte = self.busy_on.take()?;
        let slot = match byte {
            PENDING_BYTE => &mut self.wake_pending,
            RESERVED_BYTE => &mut self.wake_reserved,
            _ => return None,
        };
        if slot.as_ref().is_none_or(|w| w.is_done()) {
            *slot = Wake::spawn(&self.path, byte);
        }
        slot.clone()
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

/// The [`File::foreign_epoch`] counter of `path`'s coordinator.
fn epoch_for(path: &str) -> Arc<AtomicU64> {
    let locks = locks_for(path);
    let s = locks.lock().expect("lock state poisoned");
    Arc::clone(&s.epoch)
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
            epoch: epoch_for(path),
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
            epoch: epoch_for(path),
            wal_index: wal_index_for(path),
            level: AtomicLockLevel::new(LockLevel::Unlocked),
            path: String::from(path),
            deleted: AtomicBool::new(true),
            dir_sync: AtomicBool::new(false),
            presence: AtomicBool::new(false),
            ident: Mutex::new(None),
        }))
    }

    fn open_or_readonly(&self, path: &str, flags: OpenFlags) -> Result<(Box<dyn File>, bool)> {
        match self.open(path, flags) {
            Ok(f) => Ok((f, false)),
            // `unixOpen`: anything but a directory is tried again read-only
            // (and is then a read-only database).
            Err(e) if flags.write && !fs::metadata(path).is_ok_and(|m| m.is_dir()) => {
                match self.open(path, OpenFlags::READ_ONLY) {
                    Ok(f) => Ok((f, true)),
                    Err(_) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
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
    /// The coordinator's [`epoch`](CpLock::epoch), shared.
    epoch: Arc<AtomicU64>,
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
        // Only looking: ask whether the path exists first (`stat`, as
        // `hasHotJournal`'s `xAccess` does), which costs the kernel about half
        // of a failed `open` — and a rollback journal is absent at the start
        // of almost every transaction.
        if !create
            && fs::metadata(&self.path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(false);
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
        #[cfg(any(unix, target_os = "fullrust"))]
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
        #[cfg(not(any(unix, target_os = "fullrust")))]
        {
            let _ = f;
            Ok(true)
        }
    }

    /// [`File::lock`] (`wait` false) / [`File::lock_wait`] (`wait` true).
    #[cfg(any(unix, windows, target_os = "fullrust"))]
    fn lock_impl(&self, level: LockLevel, wait: bool) -> Result<()> {
        // Read the clock only once a lock is refused: the uncontended lock is
        // taken at every statement.
        let mut deadline = None;
        loop {
            match self.lock_once(level, wait) {
                Ok(()) => return Ok(()),
                Err((Error::Busy, Some(wake))) => {
                    // Another process holds the byte in the way: wait (a
                    // slice at most — the busy handler calls again) for it to
                    // let go, then try again.
                    let now = std::time::Instant::now();
                    let end = *deadline.get_or_insert(now + QUEUE_SLICE);
                    let left = end.saturating_duration_since(now);
                    if left.is_zero() || !wake.wait(left) {
                        return Err(Error::Busy);
                    }
                }
                Err((e, _)) => return Err(e),
            }
        }
    }

    /// [`File::lock`] (`wait` false) / [`File::lock_wait`] (`wait` true).
    #[cfg(not(any(unix, windows, target_os = "fullrust")))]
    fn lock_impl(&self, level: LockLevel, wait: bool) -> Result<()> {
        self.lock_once(level, wait).map_err(|(e, _)| e)
    }

    /// One attempt of [`lock_impl`](Self::lock_impl). On a refusal by
    /// another process's byte-range lock while `wait`ing, also the thread
    /// queued on the byte in the way.
    fn lock_once(&self, level: LockLevel, wait: bool) -> core::result::Result<(), (Error, Waker)> {
        let from = self.level.get();
        let mut s = self
            .locks
            .lock()
            .map_err(|_| (Error::Io("lock state poisoned".into()), None))?;
        #[cfg(any(unix, windows, target_os = "fullrust"))]
        if from == LockLevel::Unlocked && level == LockLevel::Shared && s.shared_from_idle() {
            drop(s);
            self.level.set(level);
            return Ok(());
        }
        // Process-local first (source of truth within the process), then reconcile
        // the process-wide OS lock; on cross-process contention roll the local
        // acquire back so the handle's state stays consistent.
        let was_idle = s.state.reader_count() == 0 && !s.state.has_write_intent();
        if from < LockLevel::Shared && level > LockLevel::Shared {
            // Straight from no lock to a write lock (`File::lock_wait`): the
            // local state passes through SHARED, the OS lock goes straight to
            // the write lock — one queued acquisition, no upgrade.
            s.state
                .acquire(from, LockLevel::Shared)
                .map_err(|e| (e, None))?;
            if let Err(e) = s.state.acquire(LockLevel::Shared, level) {
                s.state.release(LockLevel::Shared, from);
                return Err((e, None));
            }
        } else {
            s.state.acquire(from, level).map_err(|e| (e, None))?;
        }
        if was_idle {
            // Nothing in this process held a lock: another process may have
            // written since. (Bumped even if the OS acquire below fails — a
            // spurious bump only costs the pager one re-check.)
            s.epoch.store(next_epoch(), Ordering::Release);
        }
        if let Err(e) = s.reconcile_wait(wait) {
            #[cfg(any(unix, windows, target_os = "fullrust"))]
            let waker = if wait { s.waker() } else { None };
            #[cfg(not(any(unix, windows, target_os = "fullrust")))]
            let waker = None;
            s.state.release(level, from);
            let _ = s.reconcile();
            return Err((e, waker));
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
        #[cfg(any(unix, target_os = "fullrust"))]
        {
            use std::os::unix::fs::FileExt;
            self.with(|f| f.read_exact_at(buf, offset))
        }
        #[cfg(not(any(unix, target_os = "fullrust")))]
        self.with(|f| {
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(buf)
        })
    }

    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> Result<()> {
        self.revive(true)?;
        #[cfg(any(unix, target_os = "fullrust"))]
        {
            use std::os::unix::fs::FileExt;
            self.with(|f| f.write_all_at(buf, offset))
        }
        #[cfg(not(any(unix, target_os = "fullrust")))]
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
        #[cfg(any(unix, target_os = "fullrust"))]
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
        if !cfg!(any(unix, target_os = "fullrust")) || self.presence.swap(true, Ordering::AcqRel) {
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

    fn wait_for_lock(&self, level: LockLevel) -> bool {
        #[cfg(any(unix, windows, target_os = "fullrust"))]
        {
            use super::range_lock::PENDING_BYTE;
            let Ok(mut s) = self.locks.lock() else {
                return false;
            };
            if s.ranges.is_none() || s.os_disabled {
                return false;
            }
            if level >= LockLevel::Reserved {
                // Queue for the write lock itself (see
                // `range_lock::queue_for_reserved`), and leave it with the
                // queued thread for the next attempt to adopt.
                if !waiter_live(&s.waiter_ex) {
                    let journal = alloc::format!("{}-journal", s.path);
                    s.waiter_ex = fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&s.path)
                        .ok()
                        .and_then(|h| {
                            spawn_waiter(h, move |h| {
                                super::range_lock::queue_for_reserved(h, &journal)
                            })
                        });
                }
                let w = s.waiter_ex.clone();
                drop(s);
                return w.is_some_and(|w| {
                    wait_waiter(&w, QUEUE_SLICE, false);
                    w.state.lock().is_ok_and(|st| st.handle.is_some())
                });
            }
            s.busy_on = Some(PENDING_BYTE);
            let wake = s.waker();
            drop(s);
            wake.is_some_and(|w| w.wait(QUEUE_SLICE))
        }
        #[cfg(not(any(unix, windows, target_os = "fullrust")))]
        {
            let _ = level;
            false
        }
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        let from = self.level.get();
        let mut s = self
            .locks
            .lock()
            .map_err(|_| Error::Io("lock state poisoned".into()))?;
        #[cfg(any(unix, windows, target_os = "fullrust"))]
        let done =
            from == LockLevel::Shared && level == LockLevel::Unlocked && s.unlock_last_reader();
        #[cfg(not(any(unix, windows, target_os = "fullrust")))]
        let done = false;
        if !done {
            s.state.release(from, level);
            let _ = s.reconcile();
        }
        drop(s);
        if level < from {
            self.level.set(level);
        }
        Ok(())
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        // In-process holders are tracked in the shared aggregate state
        // (`unixCheckReservedLock`'s `pInode->eFileLock>SHARED_LOCK`).
        let s = self
            .locks
            .lock()
            .map_err(|_| Error::Io("lock state poisoned".into()))?;
        if s.state.has_write_intent() {
            return Ok(true);
        }
        // Another process's: its RESERVED byte. (Under the whole-file
        // fallback a foreign writer holds the file exclusively for its whole
        // transaction, so this connection's SHARED acquire already failed
        // before hot-journal detection could ask.)
        #[cfg(any(unix, windows, target_os = "fullrust"))]
        if s.ranges.is_some()
            && !s.os_disabled
            && let Some(f) = s.os.as_ref()
        {
            return match super::range_lock::reserved_elsewhere(f) {
                Ok(held) => Ok(held),
                Err(super::range_lock::Fail::Io(e)) => Err(Error::Io(e)),
                Err(_) => Ok(false),
            };
        }
        Ok(false)
    }

    fn wal_index(&self) -> Option<crate::pager::SharedWalIndex> {
        Some(self.wal_index.clone())
    }

    fn foreign_epoch(&self) -> Option<u64> {
        Some(self.epoch.load(Ordering::Acquire))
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
