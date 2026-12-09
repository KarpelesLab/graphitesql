//! The fallback census: which statements still run on the legacy executor,
//! and why (a debugging aid for retiring it; see `docs/vm-fallbacks.md`).
//!
//! Off unless the `GRAPHITESQL_VM_TRACE` environment variable is set (std
//! builds; every function here is a no-op without `std`, and a single cached
//! load when the variable is unset). With `GRAPHITESQL_VM_TRACE=1` each
//! outermost statement that did not run on the VM is reported on stderr as
//! `vm-fallback: [<statement kind>] <reason>\t<sql>`; any other value names
//! a file the same lines are appended to (one `write` per line, so parallel
//! test processes can share it).
//!
//! The reason is the first one recorded while the statement ran
//! ([`decline`]): an `Unsupported` message from the code generator or a
//! router precondition (possibly from a statement the legacy engine runs
//! internally on the way). A statement for which no VM program was compiled
//! ([`compiled`]) and no reason recorded is reported as `no VM route`.
//! Statements that failed before reaching either engine (and without a
//! recorded reason) are not reported.

#[cfg(feature = "std")]
mod imp {
    use std::cell::{Cell, RefCell};
    use std::string::String;
    use std::sync::OnceLock;

    /// `None`: census off; `Some(None)`: stderr; `Some(Some(path))`: file.
    fn target() -> &'static Option<Option<String>> {
        static T: OnceLock<Option<Option<String>>> = OnceLock::new();
        T.get_or_init(|| {
            let v = std::env::var("GRAPHITESQL_VM_TRACE").ok()?;
            Some((!v.is_empty() && v != "1").then_some(v))
        })
    }

    pub fn enabled() -> bool {
        target().is_some()
    }

    std::thread_local! {
        static DEPTH: Cell<u32> = const { Cell::new(0) };
        static RAN: Cell<bool> = const { Cell::new(false) };
        static REASON: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    pub fn begin() {
        if !enabled() {
            return;
        }
        let d = DEPTH.get();
        if d == 0 {
            RAN.set(false);
            REASON.with_borrow_mut(|r| *r = None);
        }
        DEPTH.set(d + 1);
    }

    pub fn decline(reason: &str) {
        if enabled() && DEPTH.get() > 0 {
            REASON.with_borrow_mut(|r| {
                if r.is_none() {
                    *r = Some(String::from(reason));
                }
            });
        }
    }

    pub fn compiled() {
        if enabled() {
            RAN.set(true);
        }
    }

    pub fn end(sql: &str, failed: bool, kind: impl FnOnce() -> &'static str) {
        if !enabled() {
            return;
        }
        let d = DEPTH.get().saturating_sub(1);
        DEPTH.set(d);
        if d > 0 {
            return;
        }
        let reason = REASON.with_borrow_mut(Option::take);
        let reason = match reason {
            Some(r) => r,
            None if RAN.get() || failed => return,
            None => String::from("no VM route"),
        };
        let sql: String = sql
            .trim()
            .chars()
            .map(|c| if c == '\n' || c == '\t' { ' ' } else { c })
            .collect();
        let line = std::format!("vm-fallback: [{}] {reason}\t{sql}\n", kind());
        match target() {
            Some(Some(path)) => {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                {
                    let _ = f.write_all(line.as_bytes());
                }
            }
            _ => std::eprint!("{line}"),
        }
    }
}

#[cfg(not(feature = "std"))]
mod imp {
    #[inline(always)]
    pub fn enabled() -> bool {
        false
    }
    #[inline(always)]
    pub fn begin() {}
    #[inline(always)]
    pub fn decline(_reason: &str) {}
    #[inline(always)]
    pub fn compiled() {}
    #[inline(always)]
    pub fn end(_sql: &str, _failed: bool, _kind: impl FnOnce() -> &'static str) {}
}

/// Whether the census is on (`GRAPHITESQL_VM_TRACE` set).
pub fn enabled() -> bool {
    imp::enabled()
}

/// A top-level statement starts (nested calls are counted with the outermost).
pub fn begin() {
    imp::begin()
}

/// The VM declined the current statement for `reason` (the first one wins).
pub fn decline(reason: &str) {
    imp::decline(reason)
}

/// A VM program was compiled for the current statement.
pub fn compiled() {
    imp::compiled()
}

/// The statement `sql` finished (`failed`: it returned an error); report it
/// if it ran on the legacy executor. `kind` names the statement kind.
pub fn end(sql: &str, failed: bool, kind: impl FnOnce() -> &'static str) {
    imp::end(sql, failed, kind)
}
