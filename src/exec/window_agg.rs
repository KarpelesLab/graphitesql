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
//! reproducing SQLite's results exactly, including its sticky REAL-ness,
//! `min`/`max`'s ephemeral index and `group_concat`'s separator bookkeeping.

use alloc::vec::Vec;

use crate::error::Result;
use crate::exec::eval::{self, SumState};
use crate::value::{Collation, Value};

/// The running state of one built-in aggregate over a growing frame.
#[derive(Debug, Clone)]
pub(crate) enum RunAgg {
    /// `count(*)` (`star`) or `count(x)`.
    Count { star: bool, n: i64 },
    /// `sum` / `total` / `avg`.
    Sum { kind: SumKind, st: SumState },
    /// `min` (`max` false) / `max` (`max` true) over a frame that starts at
    /// `UNBOUNDED PRECEDING`: SQLite's `minmaxStep`, which keeps the first of
    /// equal values.
    MinMax {
        max: bool,
        coll: Collation,
        best: Option<Value>,
    },
    /// `min` / `max` over a frame whose start moves: SQLite keeps the frame's
    /// non-NULL arguments in an ephemeral index keyed by `(value, sequence)`
    /// (descending values for `min`) and reads its last entry — so among equal
    /// values the most recently added one is returned, and `xInverse` deletes
    /// the oldest equal entry.
    MinMaxIndex {
        max: bool,
        coll: Collation,
        /// `(value, sequence)` in ascending value order, then by sequence.
        entries: Vec<(Value, u64)>,
        seq: u64,
    },
    /// `group_concat` / `string_agg` (`GroupConcatCtx` in `func.c`).
    GroupConcat(GroupConcat),
}

/// Which finalization a [`RunAgg::Sum`] applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SumKind {
    Sum,
    Total,
    Avg,
}

/// The state of `group_concat(X [, SEP])`, a byte-for-byte model of SQLite's
/// `GroupConcatCtx`: the accumulated text, how many values it holds, and the
/// length of each separator so `xInverse` can strip the oldest value together
/// with the separator after it.
#[derive(Debug, Clone, Default)]
pub(crate) struct GroupConcat {
    buf: Vec<u8>,
    /// Non-NULL values currently accumulated (`nAccum`).
    n_accum: usize,
    /// The separator length assumed between values until one differs
    /// (`nFirstSepLength`).
    first_sep_len: usize,
    /// Per-separator lengths, once one differed (`pnSepLengths`).
    sep_lens: Option<Vec<usize>>,
    /// Whether a value was appended since the accumulator last held none
    /// (`str.mxAlloc != 0`): the next value then gets a separator.
    started: bool,
}

/// The bytes of `v`'s text form (`sqlite3_value_text`).
fn text_bytes(v: &Value) -> Vec<u8> {
    match v {
        Value::Text(t) => t.as_bytes().to_vec(),
        Value::Blob(b) => b.clone(),
        other => eval::to_text(other).into_bytes(),
    }
}

impl GroupConcat {
    /// `groupConcatStep`.
    pub(crate) fn step(&mut self, args: &[Value]) {
        let Some(v) = args.first().filter(|v| !matches!(v, Value::Null)) else {
            return;
        };
        let first_term = !self.started;
        self.started = true;
        if args.len() < 2 {
            if first_term {
                self.first_sep_len = 1;
            } else {
                self.buf.push(b',');
            }
        } else if first_term {
            self.first_sep_len = match &args[1] {
                Value::Null => 0,
                sep => text_bytes(sep).len(),
            };
        } else {
            let n_sep = match &args[1] {
                Value::Null => 0,
                sep => {
                    let s = text_bytes(sep);
                    self.buf.extend_from_slice(&s);
                    s.len()
                }
            };
            if n_sep != self.first_sep_len || self.sep_lens.is_some() {
                let lens = self.sep_lens.get_or_insert_with(
                    || alloc::vec![self.first_sep_len; self.n_accum.saturating_sub(1)],
                );
                lens.resize(self.n_accum.saturating_sub(1), self.first_sep_len);
                lens.push(n_sep);
            }
        }
        self.n_accum += 1;
        self.buf.extend_from_slice(&text_bytes(v));
    }

    /// `groupConcatStep` of one non-NULL value (given as its text bytes)
    /// with the default `,` separator: [`step`](Self::step) with a single
    /// argument, without building a [`Value`].
    pub(crate) fn step_one(&mut self, v: &[u8]) {
        if self.buf.capacity() == 0 {
            // `StrAccum` starts from a fixed-size buffer rather than growing
            // from nothing.
            self.buf.reserve(128);
        }
        if self.started {
            self.buf.push(b',');
        } else {
            self.first_sep_len = 1;
        }
        self.started = true;
        self.n_accum += 1;
        self.buf.extend_from_slice(v);
    }

    /// `groupConcatInverse`: drop the oldest value and the separator after it.
    pub(crate) fn inverse(&mut self, args: &[Value]) {
        let Some(v) = args.first().filter(|v| !matches!(v, Value::Null)) else {
            return;
        };
        let mut n = text_bytes(v).len();
        self.n_accum = self.n_accum.saturating_sub(1);
        match &mut self.sep_lens {
            Some(lens) => {
                if self.n_accum > 0 && !lens.is_empty() {
                    n += lens.remove(0);
                }
            }
            // Removing the only value harmlessly over-counts.
            None => n += self.first_sep_len,
        }
        if n >= self.buf.len() {
            self.buf.clear();
        } else {
            self.buf.drain(..n);
        }
        if self.n_accum == 0 {
            self.started = false;
            self.sep_lens = None;
        }
    }

    /// [`value`](Self::value) as bytes: `None` for NULL.
    pub(crate) fn text(&self) -> Option<&[u8]> {
        (self.n_accum != 0).then_some(&self.buf[..])
    }

    /// `groupConcatValue`: NULL once no value is accumulated.
    pub(crate) fn value(&self) -> Value {
        if self.n_accum == 0 {
            Value::Null
        } else {
            Value::Text(crate::value::Text::from_bytes(self.buf.clone()))
        }
    }
}

impl RunAgg {
    /// A fresh running state for the built-in aggregate `lname` (lower-case), or
    /// `None` when it has no incremental form here. `coll` is the collation of
    /// the first argument (`min`/`max` compare under it); `sliding` is set when
    /// the frame's start is not `UNBOUNDED PRECEDING` (SQLite's `min`/`max` then
    /// switch to their ephemeral index).
    pub(crate) fn new(lname: &str, star: bool, coll: Collation, sliding: bool) -> Option<Self> {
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
            "min" | "max" if sliding => RunAgg::MinMaxIndex {
                max: lname == "max",
                coll,
                entries: Vec::new(),
                seq: 0,
            },
            "min" | "max" => RunAgg::MinMax {
                max: lname == "max",
                coll,
                best: None,
            },
            "group_concat" | "string_agg" => RunAgg::GroupConcat(GroupConcat::default()),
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
            RunAgg::MinMax { max, coll, best } => {
                if let Some(v) = v {
                    let replace = match best {
                        None => true,
                        Some(b) => {
                            let o = cmp(v, b, *coll);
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
            RunAgg::MinMaxIndex {
                coll, entries, seq, ..
            } => {
                if let Some(v) = v {
                    *seq += 1;
                    // After every entry not greater than `v` (equal values stay
                    // in sequence order).
                    let at = entries.partition_point(|(e, _)| cmp(e, v, *coll).is_le());
                    entries.insert(at, (v.clone(), *seq));
                }
            }
            RunAgg::GroupConcat(gc) => gc.step(args),
        }
    }

    /// Whether this aggregate can remove rows from the front of its frame
    /// ([`inverse`](Self::inverse)) — SQLite's `xInverse`. The plain `min`/
    /// `max` fold cannot (SQLite never needs it to: its frame start is fixed).
    pub(crate) fn has_inverse(&self) -> bool {
        !matches!(self, RunAgg::MinMax { .. })
    }

    /// Remove one frame row previously passed to [`step`](Self::step) — the
    /// `xInverse` of `count` / `sum` / `total` / `avg` (`countInverse` /
    /// `sumInverse`), `group_concat`, and the `min`/`max` index delete, so a
    /// sliding frame costs no re-fold. Only valid when
    /// [`has_inverse`](Self::has_inverse).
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
                debug_assert!(false, "the plain min/max fold has no inverse");
            }
            RunAgg::MinMaxIndex { coll, entries, .. } => {
                // `OP_SeekGE` on the value alone, then `OP_Delete`: the oldest
                // entry equal to `v`.
                if let Some(v) = v {
                    let at = entries.partition_point(|(e, _)| cmp(e, v, *coll).is_lt());
                    if at < entries.len() {
                        entries.remove(at);
                    }
                }
            }
            RunAgg::GroupConcat(gc) => gc.inverse(args),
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
            RunAgg::MinMaxIndex {
                max, coll, entries, ..
            } => {
                // The index's last entry: the greatest value for `max`; for
                // `min` (a descending index) the least value — in both cases
                // the latest-added of equal values.
                let pick = if *max {
                    entries.last()
                } else {
                    match entries.first() {
                        Some((least, _)) => {
                            let run =
                                entries.partition_point(|(e, _)| cmp(e, least, *coll).is_le());
                            entries.get(run - 1)
                        }
                        None => None,
                    }
                };
                pick.map(|(v, _)| v.clone()).unwrap_or(Value::Null)
            }
            RunAgg::GroupConcat(gc) => gc.value(),
        })
    }
}

/// Compare two non-NULL values under `coll` (`sqlite3MemCompare`).
fn cmp(a: &Value, b: &Value, coll: Collation) -> core::cmp::Ordering {
    super::cmp_order(a, b, false, None, coll)
}
