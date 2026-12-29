//! Aggregate accumulators of the built-in aggregate functions (`sum` /
//! `avg` / `total`, `percentile`, `decimal_sum`, `group_concat`), stepped by
//! the VM's `OP_AggStep` / `OP_AggInverse`.
//!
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

use super::ops as eval;
use super::ops::{to_f64, to_i64, to_number_strict, to_text};
use crate::error::{Error, Result};
use crate::value::Value;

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
    /// The database encoding (`ENC(db)`; 0 or `SQLITE_UTF8`, else UTF-16):
    /// the text of a blob is its bytes read in that encoding.
    enc: u8,
}

impl GroupConcat {
    /// Set the database encoding the text of a blob is read in.
    pub(crate) fn set_enc(&mut self, enc: u8) {
        self.enc = enc;
    }

    /// Whether the text of a blob is not its bytes (a UTF-16 database).
    pub(crate) fn blob_text_translated(&self) -> bool {
        self.enc > crate::vm::vdbe::mem::SQLITE_UTF8
    }

    /// The bytes of `v`'s text form (`sqlite3_value_text`): a blob's bytes
    /// are text in the database encoding.
    fn text_bytes(&self, v: &Value) -> Vec<u8> {
        match v {
            Value::Text(t) => t.as_bytes().to_vec(),
            Value::Blob(b) if self.blob_text_translated() => {
                let mut out = Vec::with_capacity(b.len());
                crate::vm::vdbe::mem::sqlite3_vdbe_mem_translate(
                    b,
                    self.enc,
                    crate::vm::vdbe::mem::SQLITE_UTF8,
                    &mut out,
                );
                out
            }
            Value::Blob(b) => b.clone(),
            other => eval::to_text(other).into_bytes(),
        }
    }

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
                sep => self.text_bytes(sep).len(),
            };
        } else {
            let n_sep = match &args[1] {
                Value::Null => 0,
                sep => {
                    let s = self.text_bytes(sep);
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
        let t = self.text_bytes(v);
        self.buf.extend_from_slice(&t);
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

    /// `groupConcatStep` of one non-NULL value with an explicit separator
    /// (`sep`: its text bytes, `None` for NULL), both given as bytes:
    /// [`step`](Self::step) with two arguments, without building
    /// [`Value`]s.
    pub(crate) fn step_sep(&mut self, v: &[u8], sep: Option<&[u8]>) {
        if self.buf.capacity() == 0 {
            self.buf.reserve(128);
        }
        let n_sep = sep.map_or(0, <[u8]>::len);
        if !self.started {
            self.first_sep_len = n_sep;
        } else {
            if let Some(s) = sep {
                self.buf.extend_from_slice(s);
            }
            if n_sep != self.first_sep_len || self.sep_lens.is_some() {
                let lens = self.sep_lens.get_or_insert_with(
                    || alloc::vec![self.first_sep_len; self.n_accum.saturating_sub(1)],
                );
                lens.resize(self.n_accum.saturating_sub(1), self.first_sep_len);
                lens.push(n_sep);
            }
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
        let mut n = self.text_bytes(v).len();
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
}

/// SQLite-compatible `sum()` over `vals` (the already-collected non-null inputs).
///
/// The result is an exact INTEGER only when *every* value's numeric type is
/// INTEGER, mirroring `sqlite3_value_numeric_type` in SQLite's `sumStep`: an
/// INTEGER storage value — or a TEXT value that is a pure signed integer (with
/// optional surrounding whitespace and no decimal point or exponent, fitting in
/// an `i64`) — counts as integer. A REAL value, or any text/blob that is
/// real-valued or non-numeric, makes the result REAL. An all-integer sum that
/// overflows `i64` is the "integer overflow" error, exactly as SQLite reports
/// for both plain and windowed `sum()`. An empty input is NULL.
/// The running quantities SQLite's `sum`/`avg`/`total` maintain over the
/// non-NULL inputs (`sumStep`): an exact integer sum, frozen the moment a
/// non-integer input appears or the integer sum overflows; whether the result
/// must be approximate (any of those happened); and a Kahan–Babuška–Neumaier
/// compensated double sum of *every* value. The compensated sum is why a large
/// cancellation keeps small contributions — `sum(1e308, 3, -1e308)` is `3.0`,
/// not `0.0`.
#[derive(Debug, Clone)]
struct SumAccum {
    i_sum: i64,
    ovrfl: bool,
    approx: bool,
    r_sum: f64,
    r_err: f64,
}

/// One Kahan–Babuška–Neumaier step: `rSum += r` with the correction term `rErr`
/// recovering the low-order bits the plain add drops when magnitudes differ.
fn kbn_step(a: &mut SumAccum, r: f64) {
    let s = a.r_sum;
    let t = s + r;
    if crate::util::float::abs(s) > crate::util::float::abs(r) {
        a.r_err += (s - t) + r;
    } else {
        a.r_err += (r - t) + s;
    }
    a.r_sum = t;
}

/// Add a possibly-large integer to the compensated sum. A magnitude ≥ 2^52 is
/// split into a high part (a multiple of 2^14) and a small remainder so each
/// piece converts to a double exactly — SQLite's `kahanBabuskaNeumaierStepInt64`.
fn kbn_step_i64(a: &mut SumAccum, v: i64) {
    if v <= -4_503_599_627_370_496 || v >= 4_503_599_627_370_496 {
        let sm = v % 16_384;
        kbn_step(a, (v - sm) as f64);
        kbn_step(a, sm as f64);
    } else {
        kbn_step(a, v as f64);
    }
}

/// Seed the compensated sum from the exact integer running sum when the first
/// non-integer (or an overflow) forces the approximate path — SQLite's
/// `kahanBabuskaNeumaierInit`, with the same 2^52 split for exactness.
fn kbn_init(a: &mut SumAccum, v: i64) {
    if v <= -4_503_599_627_370_496 || v >= 4_503_599_627_370_496 {
        let sm = v % 16_384;
        a.r_sum = (v - sm) as f64;
        a.r_err = sm as f64;
    } else {
        a.r_sum = v as f64;
        a.r_err = 0.0;
    }
}

/// Fold one non-NULL value into `a` (one iteration of [`accumulate`]).
fn accumulate_step(a: &mut SumAccum, v: &Value) {
    {
        let int = match v {
            Value::Integer(i) => Some(*i),
            _ => match to_number_strict(v) {
                Some(Value::Integer(i)) => Some(i),
                _ => None,
            },
        };
        let is_int = int.is_some();
        let iv = int.unwrap_or(0);
        if !a.approx {
            if is_int {
                match a.i_sum.checked_add(iv) {
                    Some(x) => a.i_sum = x,
                    None => {
                        // Integer overflow: freeze the exact sum, seed the
                        // compensated sum from it, and continue approximately.
                        // The integer sum keeps wrapping alongside (SQLite's
                        // `iSum` under `ovrfl`), so a window's `xInverse` can
                        // recover the exact path once the overflow leaves.
                        a.ovrfl = true;
                        let seed = a.i_sum;
                        kbn_init(a, seed);
                        a.approx = true;
                        kbn_step_i64(a, iv);
                        a.i_sum = a.i_sum.wrapping_add(iv);
                    }
                }
            } else {
                let seed = a.i_sum;
                kbn_init(a, seed);
                a.approx = true;
                kbn_step(a, to_f64(v));
            }
        } else if is_int {
            kbn_step_i64(a, iv);
            if a.ovrfl {
                a.i_sum = a.i_sum.wrapping_add(iv);
            }
        } else {
            // A real input after an integer overflow rescues the sum: SQLite
            // clears the overflow flag, so `sum` yields a REAL rather than error.
            a.ovrfl = false;
            kbn_step(a, to_f64(v));
        }
    }
}

/// An incremental `sum`/`total`/`avg` accumulator: stepping values one at a time
/// and finalizing at any point gives exactly what [`sum_values`] /
/// [`total_value`] / [`avg_value`] return over the values stepped so far (they
/// are the same left fold). Used by running window aggregates.
#[derive(Debug, Clone)]
pub(crate) struct SumState {
    a: SumAccum,
    n: usize,
}

impl SumState {
    pub(crate) fn new() -> Self {
        SumState {
            a: SumAccum {
                i_sum: 0,
                ovrfl: false,
                approx: false,
                r_sum: 0.0,
                r_err: 0.0,
            },
            n: 0,
        }
    }

    /// Fold one non-NULL value.
    pub(crate) fn step(&mut self, v: &Value) {
        accumulate_step(&mut self.a, v);
        self.n += 1;
    }

    /// Fold one REAL value: [`step`](Self::step) of `Value::Real(r)`.
    #[inline]
    pub(crate) fn step_real(&mut self, r: f64) {
        let a = &mut self.a;
        if !a.approx {
            let seed = a.i_sum;
            kbn_init(a, seed);
            a.approx = true;
        } else {
            a.ovrfl = false;
        }
        kbn_step(a, r);
        self.n += 1;
    }

    /// Remove one previously-stepped non-NULL value — a faithful port of
    /// SQLite's `sumInverse` (the window-function `xInverse` of
    /// `sum`/`total`/`avg`), including its quirks: once a real has entered the
    /// frame the sum stays approximate (REAL) even after it leaves, and an
    /// integer overflow that leaves the frame recovers the exact path.
    pub(crate) fn inverse(&mut self, v: &Value) {
        self.n = self.n.saturating_sub(1);
        let int = match to_number_strict(v) {
            Some(Value::Integer(i)) => Some(i),
            _ => None,
        };
        let a = &mut self.a;
        if !a.approx {
            let iv = int.unwrap_or_else(|| to_i64(v));
            if let Some(x) = a.i_sum.checked_sub(iv) {
                a.i_sum = x;
                return;
            }
            a.ovrfl = true;
            a.approx = true;
            let seed = a.i_sum;
            kbn_init(a, seed);
        }
        match int {
            Some(iv) => {
                if iv != i64::MIN {
                    kbn_step_i64(a, -iv);
                } else {
                    kbn_step_i64(a, i64::MAX);
                    kbn_step_i64(a, 1);
                }
                if a.ovrfl {
                    a.i_sum = a.i_sum.wrapping_sub(iv);
                    // `sumRecoverFromOverflow`: back on the exact path once the
                    // compensated sum agrees with the wrapped integer sum.
                    let d = (a.r_sum + a.r_err - a.i_sum as f64) / 18_446_744_073_709_551_616.0;
                    if d > -0.5 && d < 0.5 {
                        a.approx = false;
                        a.ovrfl = false;
                    }
                }
            }
            None => kbn_step(a, -to_f64(v)),
        }
    }

    /// `sum(X)` over the stepped values (see [`sum_values`]).
    pub(crate) fn sum(&self) -> Result<Value> {
        if self.n == 0 {
            Ok(Value::Null)
        } else if !self.a.approx {
            Ok(Value::Integer(self.a.i_sum))
        } else if self.a.ovrfl {
            Err(Error::Error("integer overflow".into()))
        } else {
            Ok(Value::Real(kbn_result(&self.a)))
        }
    }

    /// `total(X)` over the stepped values (see [`total_value`]).
    pub(crate) fn total(&self) -> f64 {
        if self.a.approx {
            kbn_result(&self.a)
        } else {
            self.a.i_sum as f64
        }
    }

    /// `avg(X)` over the stepped values (see [`avg_value`]).
    pub(crate) fn avg(&self) -> Option<f64> {
        (self.n > 0).then(|| self.total() / self.n as f64)
    }
}

/// The finalized compensated real: `rSum + rErr`, but only when `rErr` is finite
/// (SQLite drops it when it has itself overflowed to ±∞ or NaN — its
/// `sqlite3IsOverflow` test — leaving the ±∞ `rSum` alone).
fn kbn_result(a: &SumAccum) -> f64 {
    if a.r_err.is_finite() {
        a.r_sum + a.r_err
    } else {
        a.r_sum
    }
}

/// A running `median`/`percentile`/`percentile_cont`/`percentile_disc`
/// accumulator (the VM's `OP_AggStep` / `OP_AggInverse`). It performs the same per-row validation as
/// SQLite's `percentStep` (`ext/misc/percentile.c`) and delegates the final
/// sort-and-compute math to [`crate::util::percentile::compute`].
///
/// Order of checks per row mirrors `percentStep` exactly: the fraction argument
/// is validated *first* (even on a NULL-value row), the "same fraction for all
/// rows" invariant is enforced next, and only then is a NULL value ignored or a
/// non-NULL value type-checked and collected.
pub(crate) struct PercentileAcc {
    kind: crate::util::percentile::PercentileKind,
    /// The collected non-NULL numeric inputs (unsorted; sorted at finalize).
    vals: Vec<f64>,
    /// The fraction `P` (in 0..=1), remembered from the very first row —
    /// including a NULL-value row — and then frozen for the group.
    rpct: f64,
    /// Whether any row has been stepped yet (drives the first-row capture of
    /// `rpct`). SQLite remembers the fraction on the first `xStep` regardless of
    /// whether that row's value is NULL, and never revises it.
    seen_any: bool,
}

impl PercentileAcc {
    /// A fresh accumulator for the given percentile-family function.
    pub(crate) fn new(kind: crate::util::percentile::PercentileKind) -> Self {
        Self {
            kind,
            vals: Vec::new(),
            rpct: 0.5,
            seen_any: false,
        }
    }

    /// Fold one row: `y` is the value argument (`argv[0]`); `frac` is the
    /// fraction argument (`argv[1]`) for the two-argument forms, or `None` for
    /// `median`.
    pub(crate) fn step(&mut self, y: &Value, frac: Option<&Value>) -> Result<()> {
        let name = self.kind.name();
        // 1. Determine and validate this row's fraction (before any NULL check).
        let rpct = match frac {
            // `median`: fraction fixed at 0.5, no argument to validate.
            None => 0.5,
            Some(fv) => {
                let numeric = to_number_strict(fv).is_some();
                let r = to_f64(fv) / self.kind.mx_frac();
                if !numeric || !(0.0..=1.0).contains(&r) {
                    return Err(Error::Error(alloc::format!(
                        "the fraction argument to {name}() is not between 0.0 and {:.1}",
                        self.kind.mx_frac()
                    )));
                }
                r
            }
        };
        // 2. The fraction must be the same for every row. It is captured on the
        //    very first row (even one whose value is NULL) and then frozen; a
        //    later row differing by more than 0.001 is an error.
        if !self.seen_any {
            self.rpct = rpct;
            self.seen_any = true;
        } else if crate::util::float::abs(self.rpct - rpct) > 0.001 {
            return Err(Error::Error(alloc::format!(
                "the fraction argument to {name}() is not the same for all input rows"
            )));
        }
        // 3. Ignore rows whose value is NULL.
        if matches!(y, Value::Null) {
            return Ok(());
        }
        // 4. The value's *storage class* must be INTEGER or FLOAT. Unlike the
        //    fraction argument, SQLite's `percentStep` tests the value with
        //    `sqlite3_value_type` (not `_numeric_type`), so a TEXT value errors
        //    even when it looks numeric (`'1'`), and so does a BLOB. Affinity
        //    applied at storage time still counts — an INTEGER-affinity column
        //    holding `'1'` is stored as an integer and is accepted.
        let yv = match y {
            Value::Integer(i) => *i as f64,
            Value::Real(r) => *r,
            _ => {
                return Err(Error::Error(alloc::format!(
                    "input to {name}() is not numeric"
                )));
            }
        };
        // 5. Infinity is rejected (NaN never reaches here — SQLite stores it as NULL).
        if yv.is_infinite() {
            return Err(Error::Error(alloc::format!("Inf input to {name}()")));
        }
        self.vals.push(yv);
        Ok(())
    }

    /// `percentInverse`: remove one value equal to `y` (a NULL, non-numeric
    /// or infinite `y` is ignored; the fraction is not checked).
    pub(crate) fn inverse(&mut self, y: &Value) {
        let yv = match y {
            Value::Integer(i) => *i as f64,
            Value::Real(r) => *r,
            _ => return,
        };
        if yv.is_infinite() {
            return;
        }
        if let Some(i) = self.vals.iter().position(|&x| x == yv) {
            self.vals.remove(i);
        }
    }

    /// Finalize: NULL for an empty (all-NULL / no-row) group, else the REAL
    /// percentile value.
    pub(crate) fn finalize(&self) -> Result<Value> {
        if self.vals.is_empty() {
            return Ok(Value::Null);
        }
        let mut a = self.vals.clone();
        a.sort_by(f64::total_cmp);
        Ok(Value::Real(crate::util::percentile::compute(
            &a,
            self.rpct,
            self.kind.is_discrete(),
        )))
    }
}

/// A running `decimal_sum(X)` accumulator (SQLite's `decimal` extension,
/// `decimalSumStep`/`decimalSumFinalize`) — the arbitrary-precision analogue of
/// `sum`.
///
/// The accumulator is initialized to decimal `0` on the *first* stepped row —
/// even one whose value is NULL — so any group with at least one row finalizes
/// to a `"0"`-based decimal string, while a group with *no* rows finalizes to
/// NULL. Each non-NULL row's argument is interpreted the `decimal_new(bTextOnly=1)`
/// way (text/blob as raw bytes, integer/real via their text rendering) and added.
pub(crate) struct DecimalSumAcc {
    /// `None` until the first row is stepped, then the running decimal total.
    acc: Option<crate::util::decimal::Decimal>,
}

impl DecimalSumAcc {
    /// A fresh, un-stepped accumulator (finalizes to NULL if never stepped).
    pub(crate) fn new() -> Self {
        Self { acc: None }
    }

    /// Fold one row's value argument into the running total.
    pub(crate) fn step(&mut self, v: &Value) {
        use crate::util::decimal::Decimal;
        // The very first row (NULL or not) allocates the `0` accumulator.
        let acc = self.acc.get_or_insert_with(Decimal::zero);
        // `bTextOnly=1`: a NULL value contributes nothing; everything else is
        // parsed as decimal text (blobs/text as raw bytes, int/real via text).
        match v {
            Value::Null => {}
            Value::Text(t) => acc.add(Decimal::from_bytes(t.as_bytes())),
            Value::Blob(b) => acc.add(Decimal::from_bytes(b)),
            other => acc.add(Decimal::from_bytes(to_text(other).as_bytes())),
        }
    }

    /// `decimalSumInverse`: subtract one row's value from the running total.
    pub(crate) fn inverse(&mut self, v: &Value) {
        use crate::util::decimal::Decimal;
        let acc = self.acc.get_or_insert_with(Decimal::zero);
        match v {
            Value::Null => {}
            Value::Text(t) => acc.sub(Decimal::from_bytes(t.as_bytes())),
            Value::Blob(b) => acc.sub(Decimal::from_bytes(b)),
            other => acc.sub(Decimal::from_bytes(to_text(other).as_bytes())),
        }
    }

    /// Finalize: NULL for a zero-row group, else the PLAIN-notation decimal sum.
    pub(crate) fn finalize(&self) -> Value {
        match &self.acc {
            Some(d) => Value::Text(d.to_decimal_string().into()),
            None => Value::Null,
        }
    }
}
