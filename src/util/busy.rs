//! The default busy handler (`sqliteDefaultBusyCallback`): retry a lock
//! acquisition that reported [`Busy`](crate::Error::Busy) with SQLite's escalating sleep
//! schedule until a timeout elapses.

#[cfg(feature = "std")]
use crate::error::Error;
use crate::error::Result;

/// Run the lock acquisition `op`, retrying on [`Busy`](crate::Error::Busy) for up to
/// `timeout_ms` milliseconds (`sqlite3_busy_timeout`). A zero or negative
/// timeout runs `op` once — no busy handler, as in SQLite. Only side-effect-free
/// acquisition steps may be wrapped: a retry re-runs `op` from the start.
///
/// `no_std` cannot sleep, so there `op` always runs exactly once.
#[cfg(feature = "std")]
pub(crate) fn retry<T>(timeout_ms: i64, mut op: impl FnMut() -> Result<T>) -> Result<T> {
    if timeout_ms <= 0 {
        return op();
    }
    // `sqliteDefaultBusyCallback`'s delay schedule (milliseconds).
    const DELAYS: [u64; 12] = [1, 2, 5, 10, 15, 20, 25, 25, 25, 50, 50, 100];
    let start = std::time::Instant::now();
    let mut n = 0usize;
    loop {
        let tried = std::time::Instant::now();
        match op() {
            Err(Error::Busy) => {
                let elapsed = start.elapsed().as_millis() as i64;
                if elapsed >= timeout_ms {
                    return Err(Error::Busy);
                }
                // An attempt that itself waited (a lock queued in the OS, see
                // `File::lock_wait`) has already spent its delay: sleep only for
                // what is left of it, so a lock handed over meanwhile is taken
                // at once.
                let want = DELAYS[n.min(DELAYS.len() - 1)];
                let spent = tried.elapsed().as_millis() as u64;
                let remaining = (timeout_ms - elapsed) as u64;
                let nap = want.saturating_sub(spent).min(remaining);
                if nap > 0 {
                    std::thread::sleep(core::time::Duration::from_millis(nap));
                }
                n += 1;
            }
            other => return other,
        }
    }
}

/// The `no_std` variant: no way to sleep, so no busy handler.
#[cfg(not(feature = "std"))]
pub(crate) fn retry<T>(timeout_ms: i64, mut op: impl FnMut() -> Result<T>) -> Result<T> {
    let _ = timeout_ms;
    op()
}
