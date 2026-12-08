//! Running (incremental) window aggregates.
//!
//! A window aggregate is recomputed over each row's frame. For the common frames
//! whose start stays put while the end only advances (`UNBOUNDED PRECEDING …`,
//! the default frame, peers), re-folding the whole frame per row is quadratic in
//! the partition size. [`RunAgg`] instead keeps the fold's state and steps only
//! the rows newly added to the frame. Each supported aggregate is a left fold in
//! frame order, so the incremental value is identical to a from-scratch fold.
//! Frames whose start also advances (sliding `ROWS`/`RANGE`/`GROUPS` frames)
//! remove the departing rows with [`RunAgg::inverse`] — SQLite's `xInverse` —
//! reproducing SQLite's results exactly, including its sticky REAL-ness.

use crate::error::Result;
use crate::exec::eval::{self, SumState};
use crate::value::Value;

/// The running state of one built-in aggregate over a growing frame.
#[derive(Debug, Clone)]
pub(crate) enum RunAgg {
    /// `count(*)` (`star`) or `count(x)`.
    Count { star: bool, n: i64 },
    /// `sum` / `total` / `avg`.
    Sum { kind: SumKind, st: SumState },
    /// `min` (`max` false) / `max` (`max` true): the running extreme.
    MinMax { max: bool, best: Option<Value> },
}

/// Which finalization a [`RunAgg::Sum`] applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SumKind {
    Sum,
    Total,
    Avg,
}

impl RunAgg {
    /// A fresh running state for the built-in aggregate `lname` (lower-case), or
    /// `None` when it has no incremental form here.
    pub(crate) fn new(lname: &str, star: bool) -> Option<Self> {
        Some(match lname {
            "count" => RunAgg::Count { star, n: 0 },
            "sum" => RunAgg::Sum {
                kind: SumKind::Sum,
                st: SumState::new(),
            },
            "total" => RunAgg::Sum {
                kind: SumKind::Total,
                st: SumState::new(),
            },
            "avg" => RunAgg::Sum {
                kind: SumKind::Avg,
                st: SumState::new(),
            },
            "min" => RunAgg::MinMax {
                max: false,
                best: None,
            },
            "max" => RunAgg::MinMax {
                max: true,
                best: None,
            },
            _ => return None,
        })
    }

    /// Fold one frame row (its evaluated arguments; the aggregate reads the
    /// first). Mirrors `window_aggregate`: NULL arguments are skipped except by
    /// `count(*)`.
    pub(crate) fn step(&mut self, args: &[Value]) {
        let v = args.first().filter(|v| !matches!(v, Value::Null));
        match self {
            RunAgg::Count { star, n } => {
                if *star || v.is_some() {
                    *n += 1;
                }
            }
            RunAgg::Sum { st, .. } => {
                if let Some(v) = v {
                    st.step(v);
                }
            }
            RunAgg::MinMax { max, best } => {
                if let Some(v) = v {
                    let replace = match best {
                        None => true,
                        Some(b) => {
                            let o = eval::compare(v, b);
                            if *max {
                                o == core::cmp::Ordering::Greater
                            } else {
                                o == core::cmp::Ordering::Less
                            }
                        }
                    };
                    if replace {
                        *best = Some(v.clone());
                    }
                }
            }
        }
    }

    /// Whether this aggregate can remove rows from the front of its frame
    /// ([`inverse`](Self::inverse)) — SQLite's `xInverse`. `min`/`max` cannot.
    pub(crate) fn has_inverse(&self) -> bool {
        !matches!(self, RunAgg::MinMax { .. })
    }

    /// Remove one frame row previously passed to [`step`](Self::step) — the
    /// `xInverse` of `count` / `sum` / `total` / `avg` (`countInverse` /
    /// `sumInverse`), so a sliding frame costs O(1) per row instead of a
    /// re-fold. Only valid when [`has_inverse`](Self::has_inverse).
    pub(crate) fn inverse(&mut self, args: &[Value]) {
        let v = args.first().filter(|v| !matches!(v, Value::Null));
        match self {
            RunAgg::Count { star, n } => {
                if *star || v.is_some() {
                    *n -= 1;
                }
            }
            RunAgg::Sum { st, .. } => {
                if let Some(v) = v {
                    st.inverse(v);
                }
            }
            RunAgg::MinMax { .. } => {
                debug_assert!(false, "min/max have no inverse");
            }
        }
    }

    /// The aggregate's value over the rows stepped so far.
    pub(crate) fn value(&self) -> Result<Value> {
        Ok(match self {
            RunAgg::Count { n, .. } => Value::Integer(*n),
            RunAgg::Sum { kind, st } => match kind {
                SumKind::Sum => st.sum()?,
                SumKind::Total => Value::Real(st.total()),
                SumKind::Avg => st.avg().map(Value::Real).unwrap_or(Value::Null),
            },
            RunAgg::MinMax { best, .. } => best.clone().unwrap_or(Value::Null),
        })
    }
}
