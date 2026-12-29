//! A native-stack budget for the engine's recursive passes.
//!
//! The parser bounds every tree it builds to SQLite's limits (expression
//! height 1000, parser-stack depth 2500, …), but the passes that recurse over
//! those trees — name resolution, planning, code generation, evaluation, nested
//! subqueries and views — still use native stack proportional to the depth,
//! and how much per level depends on the build (an unoptimized build's frames
//! are many times larger). Running out of stack aborts the whole process, so
//! the recursion points call [`check`], which fails the statement cleanly once
//! the engine has used more than [`BUDGET`] bytes below the shallowest point it
//! has been entered at on the current thread — well inside the smallest stack
//! a host thread typically has (2 MiB for a spawned Rust thread).
//!
//! The probe is safe Rust: the address of a local is a stack address, and only
//! address *differences* are compared.

use crate::error::{Error, Result};

/// Bytes of native stack the engine allows itself below its entry point.
///
/// Sized against the 2 MiB default stack of a spawned Rust thread: an
/// optimized build keeps 512 KiB of it for the frames between two checks and
/// for the host's own frames; an unoptimized build, whose frames are several
/// times larger, keeps half. WebAssembly targets default to a 1 MiB stack in
/// total, so they get less.
#[cfg(all(not(target_family = "wasm"), not(debug_assertions)))]
pub const BUDGET: usize = 3 << 19;
/// Bytes of native stack the engine allows itself below its entry point.
#[cfg(all(not(target_family = "wasm"), debug_assertions))]
pub const BUDGET: usize = 1 << 20;
/// Bytes of native stack the engine allows itself below its entry point.
#[cfg(target_family = "wasm")]
pub const BUDGET: usize = 384 << 10;

/// A distance larger than any real stack: past it the recorded entry point
/// cannot belong to the current stack (e.g. a recycled thread-local value), so
/// it is re-based instead of reporting a false overflow.
const IMPLAUSIBLE: usize = 256 << 20;

/// The message of the error [`check`] raises.
pub const MESSAGE: &str = "Expression tree is too large (native stack limit reached)";

/// The current approximate stack pointer.
#[inline(always)]
fn sp() -> usize {
    let probe = 0u8;
    core::hint::black_box(&probe) as *const u8 as usize
}

#[cfg(any(feature = "std", test))]
std::thread_local! {
    /// The shallowest (highest-addressed) engine entry point seen on this thread.
    static TOP: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

#[cfg(any(feature = "std", test))]
fn with_top<R>(f: impl FnOnce(&core::cell::Cell<usize>) -> R) -> R {
    TOP.with(f)
}

/// Without `std` there are no thread-locals, so one process-wide entry point is
/// kept: a `no_std` host is taken to run the engine on a single thread (the
/// usual embedded / WebAssembly setup).
#[cfg(not(any(feature = "std", test)))]
static TOP_ATOMIC: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[cfg(not(any(feature = "std", test)))]
fn with_top<R>(f: impl FnOnce(&core::cell::Cell<usize>) -> R) -> R {
    use core::sync::atomic::Ordering::Relaxed;
    let cell = core::cell::Cell::new(TOP_ATOMIC.load(Relaxed));
    let r = f(&cell);
    TOP_ATOMIC.store(cell.get(), Relaxed);
    r
}

/// Record the current position as an engine entry point (a public API call),
/// so the frames between it and the first [`check`] count toward the budget.
#[inline]
pub fn enter() {
    let s = sp();
    with_top(|top| {
        let t = top.get();
        if s > t || t - s > IMPLAUSIBLE {
            top.set(s);
        }
    });
}

/// Fail with [`MESSAGE`] if more than [`BUDGET`] bytes of native stack are in
/// use below the engine's entry point. Called at every level of the engine's
/// recursive passes.
#[inline]
pub fn check() -> Result<()> {
    let s = sp();
    with_top(|top| {
        let t = top.get();
        if s > t || t - s > IMPLAUSIBLE {
            top.set(s);
            Ok(())
        } else if t - s > BUDGET {
            Err(Error::Parse(MESSAGE.into()))
        } else {
            Ok(())
        }
    })
}
