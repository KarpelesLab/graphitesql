//! SQLite's cross-process lock protocol on the database file: byte-range locks
//! on the **lock-byte page** (`os.h`, `os_unix.c` `unixLock` / `posixUnlock` /
//! `unixCheckReservedLock`, `os_win.c` `winLock`), through the in-house
//! `oscall` crate — no `unsafe` and no libc here.
//!
//! * `PENDING` — one byte at `0x4000_0000`. A writer holds it (exclusively)
//!   while it waits for readers to drain on its way to `EXCLUSIVE`; a reader
//!   holds it only for the instant it takes `SHARED`, so a pending writer
//!   shuts new readers out.
//! * `RESERVED` — the next byte, held exclusively by the one writer with an
//!   open write transaction. Readers do not touch it, so they keep reading
//!   while a writer prepares its changes.
//! * `SHARED` — the 510 bytes after it: every reader holds a shared lock on
//!   the range; `EXCLUSIVE` is an exclusive lock on all of it.
//!
//! The bytes sit on the lock-byte page, which SQLite never stores data on, so
//! Windows' mandatory locks never get in the way of reads and writes.
//!
//! `oscall` takes open-file-description locks on Linux and macOS
//! (`F_OFD_SETLK`), which conflict with the classic POSIX record locks
//! (`F_SETLK`) sqlite3 takes on the same bytes, and `LockFileEx` locks on
//! Windows, the ones `os_win.c` takes. Linux documents the conflict; XNU
//! has it because it keeps every kind of lock on a file in one list, each
//! owned by its process or open file. `tests/sqlite3_lock_interop.rs`
//! (`ofd_locks_and_sqlite3_record_locks_conflict`) checks it byte by byte
//! against a sqlite3 process, on Linux and — in CI, against the sqlite3
//! macOS ships — on macOS. A platform where the two did not meet would need
//! record locks themselves, which `oscall` leaves out on purpose (they
//! belong to the process, and closing any descriptor of the file drops
//! them); graphitesql calls no `fcntl` of its own, so that would be a change
//! to `oscall`, not here. Because the locks belong to an open
//! file description, not to the process, closing some other descriptor of the
//! file does not drop them — the POSIX pitfall `unixInodeInfo` and its
//! deferred-close list work around. The VFS still keeps a single descriptor
//! per path for the process's locks and arbitrates its own connections in
//! [`LockState`](super::LockState), which is what `unixInodeInfo`'s lock
//! counts do in SQLite.

use alloc::string::{String, ToString};
use oscall::ErrorKind;
use oscall::fs::LockKind;
use std::fs;
use std::sync::{Arc, Condvar, Mutex};

/// `PENDING_BYTE` (`sqlite3PendingByte`, `0x40000000`).
pub(crate) const PENDING_BYTE: u64 = 0x4000_0000;
/// `RESERVED_BYTE`.
pub(crate) const RESERVED_BYTE: u64 = PENDING_BYTE + 1;
/// `SHARED_FIRST`.
pub(crate) const SHARED_FIRST: u64 = PENDING_BYTE + 2;
/// `SHARED_SIZE`.
pub(crate) const SHARED_SIZE: u64 = 510;

/// The kind of the transient `PENDING` lock a reader takes on its way to
/// `SHARED`: a shared one on Unix (`unixLock`), an exclusive one on Windows
/// (`winLock`, where two readers taking it at once simply retry).
const READER_PENDING: LockKind = if cfg!(windows) {
    LockKind::Exclusive
} else {
    LockKind::Shared
};

/// Which of the protocol's locks a descriptor holds — or should hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Ranges {
    /// The `SHARED` range: `Shared` for a reader, `Exclusive` for `EXCLUSIVE`.
    pub(crate) shared: Option<LockKind>,
    /// The `RESERVED` byte (always exclusive).
    pub(crate) reserved: bool,
    /// The `PENDING` byte, held exclusively (a writer's, not a reader's
    /// transient one).
    pub(crate) pending: bool,
}

impl Ranges {
    /// Whether any lock above a reader's is held.
    pub(crate) fn write_intent(&self) -> bool {
        self.reserved || self.pending || self.shared == Some(LockKind::Exclusive)
    }
}

/// Why a lock could not be taken.
#[derive(Debug)]
pub(crate) enum Fail {
    /// Another process holds a conflicting lock on this byte (the `PENDING`
    /// or `RESERVED` byte, or the first byte of the `SHARED` range): the
    /// byte to wait on.
    Busy(u64),
    /// The platform (or file system) has no byte-range locks.
    Unsupported,
    /// Any other error from the system.
    Io(String),
}

fn fail(e: oscall::Error) -> Fail {
    match e.kind() {
        ErrorKind::Unsupported | ErrorKind::InvalidInput => Fail::Unsupported,
        _ => Fail::Io(e.to_string()),
    }
}

fn try_lock(f: &fs::File, offset: u64, len: u64, kind: LockKind) -> Result<(), Fail> {
    match oscall::fs::try_lock_range(f, offset, len, kind) {
        Ok(true) => Ok(()),
        Ok(false) => Err(Fail::Busy(offset)),
        Err(e) => Err(fail(e)),
    }
}

fn unlock(f: &fs::File, offset: u64, len: u64) {
    let _ = oscall::fs::unlock_range(f, offset, len);
}

/// Move the locks `held` on `f` to `want`, in SQLite's order: up to `SHARED`
/// through a transient `PENDING`, then `RESERVED`, `PENDING` and the
/// exclusive `SHARED` range; then down (the `SHARED` range back to shared
/// before `PENDING` and `RESERVED` go, as `posixUnlock` does).
///
/// On failure `held` says what is held now — part of the way up — and the
/// caller moves back down to whatever its connections still hold.
pub(crate) fn transition(f: &fs::File, held: &mut Ranges, want: Ranges) -> Result<(), Fail> {
    // Up.
    if want.shared.is_some() && held.shared.is_none() {
        take_shared(f, !held.pending)?;
        held.shared = Some(LockKind::Shared);
    }
    if want.reserved && !held.reserved {
        try_lock(f, RESERVED_BYTE, 1, LockKind::Exclusive)?;
        held.reserved = true;
    }
    if want.pending && !held.pending {
        try_lock(f, PENDING_BYTE, 1, LockKind::Exclusive)?;
        held.pending = true;
    }
    if want.shared == Some(LockKind::Exclusive) && held.shared != Some(LockKind::Exclusive) {
        if cfg!(windows) {
            // Windows locks stack rather than convert: drop the read lock,
            // try for the write lock, and on refusal take the read lock back
            // (no new reader can take it meanwhile: this handle holds
            // PENDING), as `winLock` does.
            if held.shared.take().is_some() {
                unlock(f, SHARED_FIRST, SHARED_SIZE);
            }
            if let Err(e) = try_lock(f, SHARED_FIRST, SHARED_SIZE, LockKind::Exclusive) {
                if try_lock(f, SHARED_FIRST, SHARED_SIZE, LockKind::Shared).is_ok() {
                    held.shared = Some(LockKind::Shared);
                }
                return Err(e);
            }
        } else {
            // A refused conversion leaves the read lock in place.
            try_lock(f, SHARED_FIRST, SHARED_SIZE, LockKind::Exclusive)?;
        }
        held.shared = Some(LockKind::Exclusive);
    }
    // Down. The exclusive SHARED range goes back to a read lock first, before
    // PENDING and RESERVED — even on the way to no lock at all: a process
    // queued on either byte is woken the instant it is let go and then takes
    // SHARED itself, which a range still held exclusively for that instant
    // would refuse (sending it back to its busy handler, to lose its turn).
    if held.shared == Some(LockKind::Exclusive) && want.shared != Some(LockKind::Exclusive) {
        if cfg!(windows) {
            unlock(f, SHARED_FIRST, SHARED_SIZE);
            held.shared = None;
        }
        if want.shared.is_some() || !cfg!(windows) {
            // Converting a write lock to a read lock never conflicts; on
            // Windows this handle still holds PENDING, so no writer slipped
            // in.
            try_lock(f, SHARED_FIRST, SHARED_SIZE, LockKind::Shared)?;
            held.shared = Some(LockKind::Shared);
        }
    }
    if held.pending && !want.pending {
        unlock(f, PENDING_BYTE, 1);
        held.pending = false;
    }
    if held.reserved && !want.reserved {
        unlock(f, RESERVED_BYTE, 1);
        held.reserved = false;
    }
    if held.shared.is_some() && want.shared.is_none() {
        unlock(f, SHARED_FIRST, SHARED_SIZE);
        held.shared = None;
    }
    Ok(())
}

/// Take the reader's lock on the `SHARED` range, through a `transient`
/// `PENDING` lock unless the descriptor holds `PENDING` already (`unixLock`'s
/// path to `SHARED_LOCK`).
#[inline]
pub(crate) fn take_shared(f: &fs::File, transient: bool) -> Result<(), Fail> {
    if transient {
        try_lock(f, PENDING_BYTE, 1, READER_PENDING)?;
    }
    let r = try_lock(f, SHARED_FIRST, SHARED_SIZE, LockKind::Shared);
    if transient {
        unlock(f, PENDING_BYTE, 1);
    }
    // Refused while a writer holds EXCLUSIVE, which it holds PENDING for:
    // wait on that byte.
    r.map_err(|e| match e {
        Fail::Busy(_) => Fail::Busy(PENDING_BYTE),
        e => e,
    })
}

/// Let go of a reader's lock on the `SHARED` range (the descriptor holds
/// nothing else).
#[inline]
pub(crate) fn drop_shared(f: &fs::File) {
    unlock(f, SHARED_FIRST, SHARED_SIZE);
}

/// Whether another process holds `RESERVED` (or more): `unixCheckReservedLock`
/// asks with `F_GETLK`; this takes a shared lock on the byte for an instant
/// instead (as `winCheckReservedLock` does), which conflicts only with a
/// writer's exclusive one. `f` must not hold `RESERVED` itself.
pub(crate) fn reserved_elsewhere(f: &fs::File) -> Result<bool, Fail> {
    match try_lock(f, RESERVED_BYTE, 1, LockKind::Shared) {
        Ok(()) => {
            unlock(f, RESERVED_BYTE, 1);
            Ok(false)
        }
        Err(Fail::Busy(_)) => Ok(true),
        Err(e) => Err(e),
    }
}

/// Header bytes 18 and 19 of the database read through `f`: a file in WAL
/// mode has 2 in both. `false` when they cannot be read (a new, empty file).
pub(crate) fn wal_mode(f: &fs::File) -> bool {
    let mut b = [0u8; 2];
    matches!(oscall::io::read_at(f, &mut b, 18), Ok(2)) && (b[0] == 2 || b[1] == 2)
}

/// Block until the `RESERVED` byte can be had on `f` (a descriptor of its
/// own, open for writing), then take `SHARED` too: the lock a waiting writer
/// queues for in the OS, so that it — rather than whoever polls first — gets
/// the write lock when the current writer lets go (see the std VFS's
/// `LockWaiter`). `false`, holding nothing, if it cannot.
///
/// SQLite takes `SHARED` and rolls back any hot journal before it takes
/// `RESERVED`: a `RESERVED` holder tells readers its journal is live. So the
/// byte is let go at once when a journal that may be hot (left by a writer
/// that died holding the byte) sits next to the database — the caller's
/// next attempt goes the regular way and rolls it back.
pub(crate) fn queue_for_reserved(f: &fs::File, journal: &str) -> bool {
    if oscall::fs::lock_range(f, RESERVED_BYTE, 1, LockKind::Exclusive).is_err() {
        return false;
    }
    let mut held = Ranges {
        reserved: true,
        ..Ranges::default()
    };
    if maybe_hot(journal) {
        let _ = transition(f, &mut held, Ranges::default());
        return false;
    }
    let want = Ranges {
        shared: Some(LockKind::Shared),
        ..held
    };
    // The writer that let RESERVED go may still hold the SHARED range
    // exclusively for an instant (sqlite3's `posixUnlock` drops it last), and
    // on Windows another reader may hold its transient PENDING: give SHARED a
    // few milliseconds rather than give the place in the queue up at once.
    for _ in 0..SHARED_TRIES {
        match transition(f, &mut held, want) {
            Ok(()) => return true,
            Err(Fail::Busy(_)) => std::thread::sleep(core::time::Duration::from_micros(200)),
            Err(_) => break,
        }
    }
    let _ = transition(f, &mut held, Ranges::default());
    false
}

/// How many times [`queue_for_reserved`] tries for `SHARED` once it has
/// `RESERVED`.
const SHARED_TRIES: u32 = 25;

/// Whether the rollback journal at `path` might be hot: present, non-empty,
/// and not zeroed at its start (`hasHotJournal`'s cheap tests).
fn maybe_hot(path: &str) -> bool {
    use std::io::Read;
    let Ok(mut j) = fs::File::open(path) else {
        return false;
    };
    let mut b = [0u8; 1];
    matches!(j.read(&mut b), Ok(1)) && b[0] != 0
}

/// A thread **queued in the OS** on one of the protocol's bytes, waiting for
/// the process holding it to let go: it takes a shared lock on the byte
/// (which conflicts only with the holder's exclusive one), drops it at once,
/// and reports. A connection waiting for a lock through its busy handler is
/// then woken the moment the byte comes free instead of polling for it —
/// which, against a writer that commits back to back, can miss every gap.
#[derive(Default)]
pub(crate) struct Wake {
    done: Mutex<bool>,
    cv: Condvar,
}

impl Wake {
    /// Start waiting on `byte` of the file at `path` (on a descriptor of
    /// its own). `None` if the thread cannot be started.
    pub(crate) fn spawn(path: &str, byte: u64) -> Option<Arc<Wake>> {
        let f = fs::File::open(path).ok()?;
        let w = Arc::new(Wake::default());
        let tw = Arc::clone(&w);
        std::thread::Builder::new()
            .name("graphitesql-lock-wait".into())
            .spawn(move || {
                let _ = oscall::fs::lock_range(&f, byte, 1, LockKind::Shared);
                unlock(&f, byte, 1);
                drop(f);
                if let Ok(mut d) = tw.done.lock() {
                    *d = true;
                    tw.cv.notify_all();
                }
            })
            .ok()?;
        Some(w)
    }

    /// Whether the byte came free.
    pub(crate) fn is_done(&self) -> bool {
        self.done.lock().map(|d| *d).unwrap_or(true)
    }

    /// Wait up to `timeout` for the byte to come free; whether it did.
    pub(crate) fn wait(&self, timeout: core::time::Duration) -> bool {
        let Ok(d) = self.done.lock() else {
            return true;
        };
        match self.cv.wait_timeout_while(d, timeout, |d| !*d) {
            Ok((d, _)) => *d,
            Err(_) => true,
        }
    }
}
