//! Coverage counters for the fuzzers (the opt-in `fuzzcov` feature).
//!
//! The crate has no dependencies and no `unsafe`, so libFuzzer / sancov are
//! out; instead a few hand-placed hooks bump counters in a fixed-size table
//! that the fuzzers (`tests/fuzz_sql.rs`, `tests/fuzz_corruption.rs`) read
//! to keep the inputs that reach new behaviour:
//!
//! - every VDBE dispatch records the opcode edge `(previous opcode, taken or
//!   fall-through, opcode)` — so each conditional jump's two outcomes are
//!   distinct counters — plus `(opcode, P5)`;
//! - the planner records the candidate loops, the chosen loop of each join
//!   level (index choice and join order), automatic indexes and Bloom
//!   filters;
//! - the parser records its grammar rules;
//! - the b-tree records page types, overflow chains, the balance paths and
//!   cell edits, and every site that reports a corruption (`cov_caller!`);
//! - the pager records freelist trunk/leaf allocation and freeing, rollback
//!   journal writes and playback, and WAL frame writes, reads, checkpoints
//!   and recovery.
//!
//! The hooks are the crate-internal `cov!` / `cov_op!` macros. Without the
//! feature they expand to nothing, so the default build's code is unchanged.
//! With it, a hook is one table update: with `std` the table is
//! **thread-local** (so concurrent fuzzer threads each see the coverage of
//! their own input), without `std` it is one global table of relaxed atomics
//! (no counting at all on targets without 8-bit atomics).
//!
//! Counting is also switched off at run time until `enable` is called, so
//! that a build with the feature on (`cargo test --all-features`, as CI
//! runs) costs one relaxed load and a branch per hook everywhere but in the
//! fuzzers. Nothing in the engine reads the counters: the feature changes no
//! result. `enable`, `reset` and `snapshot` are the fuzzers' API.

/// The number of counters (a power of two). Hook sites and values hash into
/// it, so distinct hooks can (rarely) share a counter.
pub const MAP_SIZE: usize = 1 << 16;

/// Bump the counter of this hook site (`cov!()`), or of this site combined
/// with a value (`cov!(v)`, `v` castable `as u32`).
#[cfg(feature = "fuzzcov")]
macro_rules! cov {
    () => {
        if $crate::fuzzcov::enabled() {
            const S: u32 = $crate::fuzzcov::site(file!(), line!(), column!());
            $crate::fuzzcov::hit(S)
        }
    };
    ($v:expr) => {
        if $crate::fuzzcov::enabled() {
            const S: u32 = $crate::fuzzcov::site(file!(), line!(), column!());
            $crate::fuzzcov::hit_val(S, ($v) as u32)
        }
    };
}

/// Without the `fuzzcov` feature a hook is nothing at all.
#[cfg(not(feature = "fuzzcov"))]
macro_rules! cov {
    ($($t:tt)*) => {};
}

/// Bump the counter of the *caller's* location: the hook of a
/// `#[cfg_attr(feature = "fuzzcov", track_caller)]` helper (the b-tree's
/// and pager's `corrupt()` constructors), so each site that detects a
/// corruption is its own counter. Without the feature the helper is a plain
/// function and the hook nothing.
#[cfg(feature = "fuzzcov")]
macro_rules! cov_caller {
    () => {
        if $crate::fuzzcov::enabled() {
            $crate::fuzzcov::hit_caller(core::panic::Location::caller())
        }
    };
}

/// Without the `fuzzcov` feature a hook is nothing at all.
#[cfg(not(feature = "fuzzcov"))]
macro_rules! cov_caller {
    () => {};
}

/// The VDBE dispatch hook: `cov_op!(opcode, p5, pc)` before executing the
/// instruction at `pc`.
#[cfg(feature = "fuzzcov")]
macro_rules! cov_op {
    ($opcode:expr, $p5:expr, $pc:expr) => {
        if $crate::fuzzcov::enabled() {
            $crate::fuzzcov::op($opcode as u8, $p5 as u16, $pc as usize)
        }
    };
}

/// Without the `fuzzcov` feature a hook is nothing at all.
#[cfg(not(feature = "fuzzcov"))]
macro_rules! cov_op {
    ($($t:tt)*) => {};
}

/// Whether the hooks count (see [`enable`]).
#[cfg(feature = "fuzzcov")]
static ENABLED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Switch counting on or off, for the whole process. Off until called.
#[cfg(feature = "fuzzcov")]
pub fn enable(on: bool) {
    ENABLED.store(on, core::sync::atomic::Ordering::Relaxed);
}

/// Whether the hooks count.
#[cfg(feature = "fuzzcov")]
#[inline(always)]
pub fn enabled() -> bool {
    ENABLED.load(core::sync::atomic::Ordering::Relaxed)
}

/// A 32-bit FNV-1a hash of a hook's source location, computed at compile
/// time: the identity of a `cov!` site.
#[cfg(feature = "fuzzcov")]
pub const fn site(file: &str, line: u32, col: u32) -> u32 {
    let b = file.as_bytes();
    let mut h: u32 = 0x811c_9dc5;
    let mut i = 0;
    while i < b.len() {
        h = (h ^ b[i] as u32).wrapping_mul(0x0100_0193);
        i += 1;
    }
    h = (h ^ line).wrapping_mul(0x0100_0193);
    (h ^ col).wrapping_mul(0x0100_0193)
}

/// Spread a key over the table (a murmur3 finalizer).
#[cfg(feature = "fuzzcov")]
#[inline]
const fn mix(mut h: u32) -> usize {
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    h as usize & (MAP_SIZE - 1)
}

/// Bump the counter of a `cov!()` site.
#[cfg(feature = "fuzzcov")]
#[inline]
pub fn hit(site: u32) {
    imp::bump(mix(site));
}

/// Bump the counter of a `cov!(v)` site for the value `v`.
#[cfg(feature = "fuzzcov")]
#[inline]
pub fn hit_val(site: u32, v: u32) {
    imp::bump(mix(site ^ v.wrapping_mul(0x9e37_79b1)));
}

/// Bump the counter of a source location known only at run time (see
/// `cov_caller!`).
#[cfg(feature = "fuzzcov")]
#[inline(never)]
pub fn hit_caller(loc: &core::panic::Location<'_>) {
    hit(site(loc.file(), loc.line(), loc.column()));
}

/// The VDBE dispatch hook (see `cov_op!`).
#[cfg(feature = "fuzzcov")]
#[inline]
pub fn op(opcode: u8, p5: u16, pc: usize) {
    const EDGE: u32 = site("vdbe-edge", 0, 0);
    const P5: u32 = site("vdbe-p5", 0, 0);
    let prev = imp::swap_prev(((pc as u64) << 8) | opcode as u64);
    if prev == ((pc as u64) << 8) | opcode as u64 {
        // The row-loop interpreter handed this instruction back to the
        // full one: the same dispatch, already counted.
        return;
    }
    let (ppc, pop) = (prev >> 8, (prev & 0xff) as u32);
    let taken = ppc.wrapping_add(1) != pc as u64;
    hit_val(EDGE, (pop << 9) | ((opcode as u32) << 1) | taken as u32);
    hit_val(P5, ((opcode as u32) << 16) | p5 as u32);
}

/// Zero every counter (with `std`, the calling thread's).
#[cfg(feature = "fuzzcov")]
pub fn reset() {
    imp::reset();
}

/// A copy of the counters (with `std`, the calling thread's): `MAP_SIZE`
/// saturating hit counts.
#[cfg(feature = "fuzzcov")]
pub fn snapshot() -> alloc::vec::Vec<u8> {
    let mut v = alloc::vec![0u8; MAP_SIZE];
    imp::snapshot_into(&mut v);
    v
}

#[cfg(all(feature = "fuzzcov", feature = "std"))]
mod imp {
    use super::MAP_SIZE;
    use core::cell::Cell;

    std::thread_local! {
        static MAP: [Cell<u8>; MAP_SIZE] = const { [const { Cell::new(0) }; MAP_SIZE] };
        static PREV: Cell<u64> = const { Cell::new(u64::MAX) };
    }

    #[inline]
    pub(super) fn bump(i: usize) {
        MAP.with(|m| {
            let c = &m[i];
            c.set(c.get().saturating_add(1));
        });
    }

    #[inline]
    pub(super) fn swap_prev(v: u64) -> u64 {
        PREV.with(|p| p.replace(v))
    }

    pub(super) fn reset() {
        MAP.with(|m| m.iter().for_each(|c| c.set(0)));
        PREV.with(|p| p.set(u64::MAX));
    }

    pub(super) fn snapshot_into(out: &mut [u8]) {
        MAP.with(|m| {
            for (o, c) in out.iter_mut().zip(m.iter()) {
                *o = c.get();
            }
        });
    }
}

#[cfg(all(feature = "fuzzcov", not(feature = "std"), target_has_atomic = "64"))]
mod imp {
    use super::MAP_SIZE;
    use core::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};

    static MAP: [AtomicU8; MAP_SIZE] = [const { AtomicU8::new(0) }; MAP_SIZE];
    static PREV: AtomicU64 = AtomicU64::new(u64::MAX);

    #[inline]
    pub(super) fn bump(i: usize) {
        // Load + store, not a read-modify-write: a lost update between
        // threads only blurs a count.
        let c = &MAP[i];
        c.store(c.load(Relaxed).saturating_add(1), Relaxed);
    }

    #[inline]
    pub(super) fn swap_prev(v: u64) -> u64 {
        let p = PREV.load(Relaxed);
        PREV.store(v, Relaxed);
        p
    }

    pub(super) fn reset() {
        MAP.iter().for_each(|c| c.store(0, Relaxed));
        PREV.store(u64::MAX, Relaxed);
    }

    pub(super) fn snapshot_into(out: &mut [u8]) {
        for (o, c) in out.iter_mut().zip(MAP.iter()) {
            *o = c.load(Relaxed);
        }
    }
}

/// No atomics to count with: the hooks do nothing.
#[cfg(all(
    feature = "fuzzcov",
    not(feature = "std"),
    not(target_has_atomic = "64")
))]
mod imp {
    #[inline]
    pub(super) fn bump(_: usize) {}
    #[inline]
    pub(super) fn swap_prev(_: u64) -> u64 {
        u64::MAX
    }
    pub(super) fn reset() {}
    pub(super) fn snapshot_into(_: &mut [u8]) {}
}

/// `Error::Corrupt(msg)`, counted (with the `fuzzcov` feature) as a hit of
/// the caller's location: the b-tree's and pager's corruption sites build
/// their errors through it, so the corruption fuzzer sees each detection
/// site as its own counter. Without the feature it is exactly the variant
/// constructor.
#[cfg_attr(feature = "fuzzcov", track_caller)]
#[inline]
pub(crate) fn corrupt(msg: alloc::string::String) -> crate::error::Error {
    cov_caller!();
    crate::error::Error::Corrupt(msg)
}
