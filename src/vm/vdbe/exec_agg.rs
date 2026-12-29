//! `OP_AggStep` / `OP_AggStep1` / `OP_AggInverse` / `OP_AggValue` /
//! `OP_AggFinal` (vdbe.c) and the aggregate-function contexts they drive.
//!
//! As in C, the accumulator register `P3` (`P1` of `OP_AggFinal`) holds the
//! aggregate's context once stepped (`MEM_Agg`); the context object itself
//! lives in `VdbeExec::agg_ctx` keyed by register, and is created lazily
//! (`sqlite3_aggregate_context`) the first time the register is stepped
//! after an `OP_Null` cleared it. `OP_AggFinal` on a register never stepped
//! finalizes a fresh context, exactly like `sqlite3VdbeMemFinalize`.
//!
//! The step/inverse/value/finalize bodies are func.c's / json.c's /
//! window.c's, built on graphitesql's existing aggregate state
//! (`SumState`, `GroupConcat`, `PercentileAcc`, `DecimalSumAcc`, the JSON
//! value conversion). `minmaxStep` reports "not a new best" through
//! `sqlite3SkipAccumulatorLoad`: the preceding `OP_CollSeq`'s register is
//! set to 1 so the bare columns of the row are not loaded.

use super::cursor::{BtCursor, CACHE_STALE, CURTYPE_BTREE, VdbeCursor};
use super::exec::{VdbeEnv, VdbeExec};
use super::mem::{
    MEM_AGG, MEM_BLOB, MEM_INT, MEM_INTREAL, MEM_NULL, MEM_REAL, MEM_STR, MEM_SUBTYPE, MEM_ZERO,
    Mem, sqlite3_mem_compare,
};
use super::{P4, VdbeOp};
use crate::error::{Error, Result};
use crate::func::agg::GroupConcat;
use crate::func::agg::{DecimalSumAcc, PercentileAcc, SumState};
use crate::value::Value;
use crate::vm::codegen::func::SQLITE_FUNC_WINDOW;
use crate::vm::opcodes::*;
use crate::vm::schema::{CollSeq, FuncDef};
use alloc::vec::Vec;

/// `JSON_SUBTYPE` (json.c).
const JSON_SUBTYPE: u8 = 74;

/// Which finalization a [`AggCtx::Sum`] applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SumKind {
    /// `sum()`.
    Sum,
    /// `total()`.
    Total,
    /// `avg()`.
    Avg,
}

/// The context of one aggregate (`sqlite3_aggregate_context`).
pub(crate) enum AggCtx {
    /// `CountCtx`.
    Count(i64),
    /// `SumCtx` (`sum`, `total`, `avg`).
    Sum(SumKind, SumState),
    /// `minmaxStep`'s best value so far (`None` before the first non-NULL).
    MinMax {
        /// `max()` rather than `min()`.
        max: bool,
        /// `pBest`.
        best: Option<Mem>,
    },
    /// `GroupConcatCtx`.
    GroupConcat(GroupConcat),
    /// `Percentile` (percentile.c).
    Percentile(PercentileAcc),
    /// `decimal_sum` (decimal.c).
    DecimalSum(DecimalSumAcc),
    /// `GeoBBox` of `geopoly_group_bbox` (geopoly.c): the bounding box so
    /// far (`None` before the first polygon, `isInit==0`).
    GeopolyBBox(Option<[f32; 4]>),
    /// `json_group_array` / `jsonb_group_array`: the JSON text so far.
    JsonArray {
        /// `jsonb_group_array`.
        blob: bool,
        /// The text (json.c's `JsonString` context).
        text: crate::func::json_blob::GroupText,
    },
    /// `json_group_object` / `jsonb_group_object`: the JSON text so far
    /// (a NULL label leaves an `@` placeholder, so that xInverse removes
    /// the right entry).
    JsonObject {
        /// `jsonb_group_object`.
        blob: bool,
        /// The text (json.c's `JsonString` context).
        text: crate::func::json_blob::GroupText,
    },
    // --- the built-in window functions (window.c) ---
    /// `row_number()`.
    RowNumber(i64),
    /// `struct CallCount` of `dense_rank()`, `rank()`, `percent_rank()`,
    /// `cume_dist()`.
    CallCount {
        /// Which function.
        kind: WinKind,
        /// `nValue`.
        n_value: i64,
        /// `nStep`.
        n_step: i64,
        /// `nTotal`.
        n_total: i64,
    },
    /// `struct NtileCtx`.
    Ntile {
        /// `nTotal`.
        n_total: i64,
        /// `nParam`.
        n_param: i64,
        /// `iRow`.
        i_row: i64,
    },
    /// `struct LastValueCtx`.
    LastValue {
        /// `pVal`.
        val: Option<Mem>,
        /// `nVal`.
        n_val: i64,
    },
    /// `struct NthValueCtx` of `nth_value()` / `first_value()`.
    NthValue {
        /// `first_value()` rather than `nth_value()`.
        first: bool,
        /// `nStep`.
        n_step: i64,
        /// `pValue`.
        value: Option<Mem>,
    },
    /// `lead()` / `lag()` (`noopStepFunc` / `noopValueFunc`).
    Noop,
    /// An aggregate registered on the connection
    /// (`Connection::register_aggregate_function`: its `xStep` / `xFinal`).
    App(alloc::boxed::Box<dyn crate::connection::AggregateFunction>),
}

/// The `struct CallCount` window functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WinKind {
    /// `dense_rank()`.
    DenseRank,
    /// `rank()`.
    Rank,
    /// `percent_rank()`.
    PercentRank,
    /// `cume_dist()`.
    CumeDist,
}

/// The text bytes `group_concat` takes of register `m` when they need no
/// conversion beyond an integer's rendering into `buf`: `Some(None)` for
/// NULL, `None` when [`Mem::to_value`] is needed (a REAL, a zero-blob, a
/// blob read as UTF-16).
#[inline(always)]
fn gc_text<'a>(m: &'a Mem, translated: bool, buf: &'a mut [u8; 20]) -> Option<Option<&'a [u8]>> {
    let f = m.flags;
    if f & MEM_NULL != 0 {
        return Some(None);
    }
    if f & MEM_INT != 0 {
        return Some(Some(super::mem::i64_to_text(m.i, buf)));
    }
    if f & (MEM_STR | MEM_BLOB) != 0
        && f & (MEM_ZERO | MEM_INTREAL | MEM_REAL) == 0
        && (f & MEM_BLOB == 0 || !translated)
    {
        return Some(Some(&m.z));
    }
    None
}

impl AggCtx {
    /// A fresh (zeroed) context for `def`.
    fn new(def: &FuncDef, env: &VdbeEnv) -> Result<AggCtx> {
        let name = def.name.as_str();
        // An application-defined aggregate (`sqlite3_create_function`).
        if def.func_flags == 0
            && def.n_arg == -1
            && let Some(f) = env.func_host.and_then(|h| h.new_app_aggregate(name))
        {
            return Ok(AggCtx::App(f));
        }
        Ok(match name {
            "count" => AggCtx::Count(0),
            "sum" => AggCtx::Sum(SumKind::Sum, SumState::new()),
            "total" => AggCtx::Sum(SumKind::Total, SumState::new()),
            "avg" => AggCtx::Sum(SumKind::Avg, SumState::new()),
            "min" | "max" => AggCtx::MinMax {
                max: name == "max",
                best: None,
            },
            "group_concat" | "string_agg" => AggCtx::GroupConcat(GroupConcat::default()),
            "decimal_sum" => AggCtx::DecimalSum(DecimalSumAcc::new()),
            "geopoly_group_bbox" => AggCtx::GeopolyBBox(None),
            "json_group_array" | "jsonb_group_array" => AggCtx::JsonArray {
                blob: name.starts_with("jsonb"),
                text: Default::default(),
            },
            "json_group_object" | "jsonb_group_object" => AggCtx::JsonObject {
                blob: name.starts_with("jsonb"),
                text: Default::default(),
            },
            _ if def.func_flags & SQLITE_FUNC_WINDOW != 0 => {
                let cc = |kind| AggCtx::CallCount {
                    kind,
                    n_value: 0,
                    n_step: 0,
                    n_total: 0,
                };
                match name {
                    "row_number" => AggCtx::RowNumber(0),
                    "dense_rank" => cc(WinKind::DenseRank),
                    "rank" => cc(WinKind::Rank),
                    "percent_rank" => cc(WinKind::PercentRank),
                    "cume_dist" => cc(WinKind::CumeDist),
                    "ntile" => AggCtx::Ntile {
                        n_total: 0,
                        n_param: 0,
                        i_row: 0,
                    },
                    "last_value" => AggCtx::LastValue {
                        val: None,
                        n_val: 0,
                    },
                    "nth_value" | "first_value" => AggCtx::NthValue {
                        first: name == "first_value",
                        n_step: 0,
                        value: None,
                    },
                    _ => AggCtx::Noop,
                }
            }
            _ => match crate::util::percentile::PercentileKind::from_name(name) {
                Some(k) => AggCtx::Percentile(PercentileAcc::new(k)),
                // Name resolution only finds the aggregates above and the
                // connection's (whose host the statement always has).
                None => {
                    return Err(crate::vm::codegen::internal_error(
                        "aggregate function body",
                    ));
                }
            },
        })
    }

    /// `xSFunc` (the step). Returns `true` for `sqlite3SkipAccumulatorLoad`.
    fn step(&mut self, argv: &[Mem], coll: Option<&CollSeq>) -> Result<bool> {
        match self {
            AggCtx::App(f) => {
                let args: Vec<Value> = argv.iter().map(Mem::to_value).collect();
                f.step(&args)?;
            }
            AggCtx::Count(n) => {
                if argv.is_empty() || argv[0].flags & MEM_NULL == 0 {
                    *n += 1;
                }
            }
            AggCtx::Sum(_, st) => {
                if argv[0].flags & MEM_NULL == 0 {
                    st.step(&sum_operand(&argv[0]));
                }
            }
            AggCtx::GeopolyBBox(acc) => crate::vtab::vm_geopoly::bbox_step(acc, &argv[0]),
            AggCtx::MinMax { max, best } => {
                let arg = &argv[0];
                if arg.flags & MEM_NULL != 0 {
                    if best.is_some() {
                        return Ok(true);
                    }
                } else if let Some(b) = best {
                    let cmp = sqlite3_mem_compare(b, arg, coll);
                    if (*max && cmp < 0) || (!*max && cmp > 0) {
                        b.copy_from(arg);
                    } else {
                        return Ok(true);
                    }
                } else {
                    let mut m = Mem::default();
                    m.copy_from(arg);
                    *best = Some(m);
                }
            }
            AggCtx::GroupConcat(gc) => {
                // groupConcatStep of registers whose text form is at hand
                // (integers, strings, blobs): appended without building
                // `Value`s.
                let translated = gc.blob_text_translated();
                let (mut b0, mut b1) = ([0u8; 20], [0u8; 20]);
                if let Some(v) = gc_text(&argv[0], translated, &mut b0) {
                    let Some(v) = v else {
                        return Ok(false);
                    };
                    if argv.len() == 1 {
                        gc.step_one(v);
                        return Ok(false);
                    }
                    if argv.len() == 2
                        && let Some(sep) = gc_text(&argv[1], translated, &mut b1)
                    {
                        gc.step_sep(v, sep);
                        return Ok(false);
                    }
                }
                let args: Vec<Value> = argv.iter().map(Mem::to_value).collect();
                gc.step(&args);
            }
            AggCtx::Percentile(acc) => {
                let y = argv[0].to_value();
                let frac = argv.get(1).map(Mem::to_value);
                acc.step(&y, frac.as_ref())?;
            }
            AggCtx::DecimalSum(acc) => acc.step(&argv[0].to_value()),
            AggCtx::JsonArray { text, .. } => {
                text.array_step(&argv[0].to_value(), json_subtype(&argv[0]))?;
            }
            AggCtx::JsonObject { text, .. } => {
                let label = (argv[0].flags & MEM_NULL == 0).then(|| {
                    let k = crate::func::json::jtext(&argv[0].to_value());
                    crate::func::json::text_bytes(&k).into_owned()
                });
                text.object_step(
                    label.as_deref(),
                    &argv[1].to_value(),
                    json_subtype(&argv[1]),
                )?;
            }
            AggCtx::RowNumber(n) => *n += 1,
            AggCtx::CallCount {
                kind,
                n_value,
                n_step,
                n_total,
            } => match kind {
                WinKind::DenseRank => *n_step = 1,
                WinKind::Rank => {
                    *n_step += 1;
                    if *n_value == 0 {
                        *n_value = *n_step;
                    }
                }
                WinKind::PercentRank | WinKind::CumeDist => *n_total += 1,
            },
            AggCtx::Ntile {
                n_total, n_param, ..
            } => {
                let mut err = false;
                if *n_total == 0 {
                    *n_param = argv[0].int_value();
                    err = *n_param <= 0;
                }
                *n_total += 1;
                if err {
                    return Err(Error::Error(
                        "argument of ntile must be a positive integer".into(),
                    ));
                }
            }
            AggCtx::LastValue { val, n_val } => {
                let mut m = Mem::default();
                m.copy_from(&argv[0]);
                *val = Some(m);
                *n_val += 1;
            }
            AggCtx::NthValue {
                first: true, value, ..
            } => {
                if value.is_none() {
                    let mut m = Mem::default();
                    m.copy_from(&argv[0]);
                    *value = Some(m);
                }
            }
            AggCtx::NthValue { n_step, value, .. } => {
                const ERR: &str = "second argument to nth_value must be a positive integer";
                // sqlite3_value_numeric_type
                let mut a1 = Mem::default();
                a1.copy_from(&argv[1]);
                if a1.flags & MEM_STR != 0 && a1.flags & (MEM_INT | MEM_REAL | MEM_INTREAL) == 0 {
                    a1.apply_numeric_affinity(false);
                }
                let i_val = match a1.value_type() {
                    1 => a1.int_value(),
                    2 => {
                        let f = a1.real_value();
                        if super::mem::sqlite3_real_to_i64(f) as f64 != f {
                            return Err(Error::Error(ERR.into()));
                        }
                        f as i64
                    }
                    _ => return Err(Error::Error(ERR.into())),
                };
                if i_val <= 0 {
                    return Err(Error::Error(ERR.into()));
                }
                *n_step += 1;
                if i_val == *n_step {
                    let mut m = Mem::default();
                    m.copy_from(&argv[0]);
                    *value = Some(m);
                }
            }
            AggCtx::Noop => {}
        }
        Ok(false)
    }

    /// `xInverse`.
    fn inverse(&mut self, argv: &[Mem]) -> Result<()> {
        match self {
            AggCtx::Count(n) => {
                if argv.is_empty() || argv[0].flags & MEM_NULL == 0 {
                    *n -= 1;
                }
            }
            AggCtx::Sum(_, st) => {
                if argv[0].flags & MEM_NULL == 0 {
                    st.inverse(&sum_operand(&argv[0]));
                }
            }
            AggCtx::GroupConcat(gc) => {
                let args: Vec<Value> = argv.iter().map(Mem::to_value).collect();
                gc.inverse(&args);
            }
            AggCtx::JsonArray { text, .. } | AggCtx::JsonObject { text, .. } => text.inverse(),
            AggCtx::CallCount { n_step, .. } => *n_step += 1,
            AggCtx::Ntile { i_row, .. } => *i_row += 1,
            AggCtx::LastValue { val, n_val } => {
                *n_val -= 1;
                if *n_val == 0 {
                    *val = None;
                }
            }
            AggCtx::Percentile(acc) => acc.inverse(&argv[0].to_value()),
            AggCtx::DecimalSum(acc) => acc.inverse(&argv[0].to_value()),
            AggCtx::NthValue { .. } | AggCtx::RowNumber(_) | AggCtx::Noop => {}
            // min()/max(), geopoly_group_bbox() and application aggregates
            // have no xInverse: the window code never emits OP_AggInverse
            // for them.
            _ => {
                return Err(crate::vm::codegen::internal_error(
                    "xInverse of this aggregate",
                ));
            }
        }
        Ok(())
    }

    /// `xValue` (`b_fin` false) / `xFinalize`: the current result into
    /// `out`. The built-in window functions' xValue may update the context.
    fn value(&mut self, out: &mut Mem, b_fin: bool) -> Result<()> {
        match self {
            AggCtx::App(f) => out.set_value(&f.finalize()?),
            AggCtx::Count(n) => out.set_int(*n),
            AggCtx::Sum(kind, st) => match kind {
                SumKind::Sum => out.set_value(&st.sum()?),
                SumKind::Total => out.set_real(st.total()),
                SumKind::Avg => match st.avg() {
                    Some(r) => out.set_real(r),
                    None => out.set_null(),
                },
            },
            AggCtx::MinMax { best, .. } => match best {
                Some(b) => out.copy_from(b),
                None => out.set_null(),
            },
            AggCtx::GroupConcat(gc) => match gc.text() {
                Some(t) => out.set_str(t),
                None => out.set_null(),
            },
            AggCtx::Percentile(acc) => out.set_value(&acc.finalize()?),
            AggCtx::DecimalSum(acc) => out.set_value(&acc.finalize()),
            AggCtx::GeopolyBBox(acc) => crate::vtab::vm_geopoly::bbox_final(acc, out),
            AggCtx::JsonArray { blob, text } => json_result(out, text.compute(false, *blob)?),
            AggCtx::JsonObject { blob, text } => json_result(out, text.compute(true, *blob)?),
            AggCtx::RowNumber(n) => out.set_int(*n),
            AggCtx::CallCount {
                kind,
                n_value,
                n_step,
                n_total,
            } => match kind {
                WinKind::DenseRank => {
                    if *n_step != 0 {
                        *n_value += 1;
                        *n_step = 0;
                    }
                    out.set_int(*n_value);
                }
                WinKind::Rank => {
                    out.set_int(*n_value);
                    *n_value = 0;
                }
                WinKind::PercentRank => {
                    *n_value = *n_step;
                    if *n_total > 1 {
                        out.set_real(*n_value as f64 / (*n_total - 1) as f64);
                    } else {
                        out.set_real(0.0);
                    }
                }
                WinKind::CumeDist => {
                    let r = *n_step as f64 / *n_total as f64;
                    if r.is_nan() {
                        out.set_null();
                    } else {
                        out.set_real(r);
                    }
                }
            },
            AggCtx::Ntile {
                n_total,
                n_param,
                i_row,
            } => {
                if *n_param > 0 {
                    let n_size = i64::from((*n_total / *n_param) as i32);
                    if n_size == 0 {
                        out.set_int(*i_row + 1);
                    } else {
                        let n_large = *n_total - *n_param * n_size;
                        let i_small = n_large * (n_size + 1);
                        if *i_row < i_small {
                            out.set_int(1 + *i_row / (n_size + 1));
                        } else {
                            out.set_int(1 + n_large + (*i_row - i_small) / n_size);
                        }
                    }
                } else {
                    out.set_null();
                }
            }
            AggCtx::LastValue { val, .. } => {
                match val.as_ref() {
                    Some(v) => out.copy_from(v),
                    None => out.set_null(),
                }
                if b_fin {
                    *val = None;
                }
            }
            AggCtx::NthValue { value, .. } => {
                // nth_valueValueFunc / first_valueValueFunc are no-ops.
                match value.as_ref() {
                    Some(v) if b_fin => out.copy_from(v),
                    _ => out.set_null(),
                }
                if b_fin {
                    *value = None;
                }
            }
            AggCtx::Noop => out.set_null(),
        }
        Ok(())
    }
}

/// Whether an argument is text carrying the JSON subtype (embedded as
/// JSON by `jsonAppendSqlValue`).
fn json_subtype(m: &Mem) -> bool {
    m.flags & MEM_SUBTYPE != 0 && m.e_subtype == JSON_SUBTYPE && m.flags & MEM_STR != 0
}

/// The result of a JSON aggregate: text with the JSON subtype, or JSONB.
fn json_result(out: &mut Mem, v: Value) {
    let text = matches!(v, Value::Text(_));
    out.set_value(&v);
    if text {
        out.e_subtype = JSON_SUBTYPE;
        out.flags |= MEM_SUBTYPE;
    }
}

impl VdbeExec<'_> {
    /// The common cases of `OP_AggStep` on a context the register already
    /// holds — `count()`, `sum()` / `total()` / `avg()` of an integer, and
    /// one-argument `group_concat()` of an integer or a string — with none
    /// of [`op_agg_step`](Self::op_agg_step)'s set-up. `false` (nothing
    /// done) for everything else.
    #[inline(never)]
    pub(crate) fn agg_step_fast(&mut self, op: &VdbeOp) -> bool {
        if op.p1 != 0 {
            return false;
        }
        let p3 = op.p3 as usize;
        if self.a_mem.get(p3).is_none_or(|m| m.flags & MEM_AGG == 0) {
            return false;
        }
        let Some(Some(ctx)) = self.s.agg_ctx.get_mut(p3) else {
            return false;
        };
        let n = op.p5 as usize;
        let arg = if n == 1 {
            match self.a_mem.get(op.p2 as usize) {
                Some(m) => Some(m),
                None => return false,
            }
        } else if n == 0 {
            None
        } else {
            return false;
        };
        match (ctx, arg) {
            (AggCtx::Count(c), None) => *c += 1,
            (AggCtx::Count(c), Some(a)) => {
                if a.flags & MEM_NULL == 0 {
                    *c += 1;
                }
            }
            (AggCtx::Sum(_, st), Some(a)) => {
                if a.flags & MEM_NULL == 0 {
                    if a.flags & MEM_INT == 0 {
                        return false;
                    }
                    st.step(&Value::Integer(a.i));
                }
            }
            (AggCtx::GroupConcat(gc), Some(m)) => {
                let f = m.flags;
                if f & MEM_NULL != 0 {
                } else if f & MEM_INT != 0 {
                    let mut buf = [0u8; 20];
                    gc.step_one(super::mem::i64_to_text(m.i, &mut buf));
                } else if f & (MEM_STR | MEM_BLOB) != 0
                    && f & (MEM_ZERO | MEM_INTREAL | MEM_REAL) == 0
                    && (f & MEM_BLOB == 0 || !gc.blob_text_translated())
                {
                    gc.step_one(&m.z);
                } else {
                    return false;
                }
            }
            _ => return false,
        }
        true
    }

    /// `case OP_AggStep` / `OP_AggStep1` / `OP_AggInverse`.
    pub(crate) fn op_agg_step(&mut self, op: &VdbeOp, _env: &mut VdbeEnv) -> Result<()> {
        let P4::FuncDef(def) = &op.p4 else {
            return Err(Error::Error("vm: OP_AggStep without P4_FUNCDEF".into()));
        };
        let n = op.p5 as usize;
        let p2 = op.p2 as usize;
        let p3 = op.p3 as usize;
        // `sqlite3GetFuncCollSeq`: the OP_CollSeq just before this one.
        let prev = (self.pc as usize)
            .checked_sub(2)
            .and_then(|i| self.p.a_op.get(i))
            .filter(|prev| prev.opcode == OP_CollSeq);
        let coll = prev.and_then(|prev| match &prev.p4 {
            P4::CollSeq(c) => Some(c),
            _ => None,
        });
        if self.s.agg_ctx.len() <= p3 {
            self.s.agg_ctx.resize_with(p3 + 1, || None);
        }
        if self.a_mem[p3].flags & MEM_AGG == 0 || self.s.agg_ctx[p3].is_none() {
            let mut ctx = AggCtx::new(def, _env)?;
            if let AggCtx::GroupConcat(gc) = &mut ctx {
                gc.set_enc(self.p.enc);
            }
            self.s.agg_ctx[p3] = Some(ctx);
            self.a_mem[p3].flags = MEM_AGG;
        }
        let ctx = self.s.agg_ctx[p3].as_mut().expect("aggregate context");
        let argv = &self.a_mem[p2..p2 + n];
        if op.p1 != 0 {
            ctx.inverse(argv)?;
        } else if ctx.step(argv, coll)? {
            // sqlite3SkipAccumulatorLoad
            if let Some(prev) = prev
                && prev.p1 != 0
            {
                self.a_mem[prev.p1 as usize].set_int(1);
            }
        }
        Ok(())
    }

    /// `case OP_AggFinal` / `OP_AggValue`.
    pub(crate) fn op_agg_final(&mut self, op: &VdbeOp, _env: &mut VdbeEnv) -> Result<()> {
        let P4::FuncDef(def) = &op.p4 else {
            return Err(Error::Error("vm: OP_AggFinal without P4_FUNCDEF".into()));
        };
        let p1 = op.p1 as usize;
        let mut fresh;
        let ctx = if self.a_mem[p1].flags & MEM_AGG != 0
            && let Some(Some(c)) = self.s.agg_ctx.get_mut(p1)
        {
            c
        } else {
            fresh = AggCtx::new(def, _env)?;
            &mut fresh
        };
        // The result register's buffer is reused for the value.
        let target = if op.p3 != 0 { op.p3 as usize } else { p1 };
        let mut out = Mem {
            z: core::mem::take(&mut self.a_mem[target].z),
            ..Mem::default()
        };
        out.z.clear();
        // The result keeps the subtype the function gave it (min() / max()
        // return their best argument with sqlite3_result_value, subtype
        // included).
        ctx.value(&mut out, op.p3 == 0)?;
        if op.p3 != 0 {
            // OP_AggValue (sqlite3VdbeMemAggValue): the context lives on.
            self.a_mem[op.p3 as usize] = out;
        } else {
            // sqlite3VdbeMemFinalize: the context is released.
            if let Some(c) = self.s.agg_ctx.get_mut(p1) {
                *c = None;
            }
            self.a_mem[p1] = out;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------
// OP_OpenDup: several cursors on one ephemeral table (window functions).
// ---------------------------------------------------------------------

/// Whether `opcode` uses `P1` as a cursor number (a table: it is asked
/// before every opcode of a program with `OP_OpenDup` groups).
#[inline(always)]
pub(crate) fn op_uses_cursor_p1(opcode: u8) -> bool {
    CURSOR_P1_OPS[opcode as usize] & 1 != 0
}

/// Whether `opcode` modifies the b-tree of its cursor.
#[inline(always)]
fn op_writes_cursor_p1(opcode: u8) -> bool {
    CURSOR_P1_OPS[opcode as usize] & 2 != 0
}

/// By opcode: 1 when it uses `P1` as a cursor, 2 when it also writes the
/// cursor's b-tree.
static CURSOR_P1_OPS: [u8; 256] = {
    let mut t = [0u8; 256];
    let uses = [
        OP_Rewind,
        OP_Last,
        OP_Next,
        OP_Prev,
        OP_Column,
        OP_Rowid,
        OP_RowData,
        OP_Delete,
        OP_Insert,
        OP_NewRowid,
        OP_SeekRowid,
        OP_NotExists,
        OP_SeekGE,
        OP_SeekGT,
        OP_SeekLE,
        OP_SeekLT,
        OP_ResetSorter,
        OP_IdxInsert,
        OP_IdxDelete,
        OP_NullRow,
        OP_Close,
        OP_Found,
        OP_NotFound,
        OP_NoConflict,
        OP_Sequence,
        OP_Count,
    ];
    let mut i = 0;
    while i < uses.len() {
        t[uses[i] as usize] |= 1;
        i += 1;
    }
    let writes = [
        OP_Insert,
        OP_Delete,
        OP_IdxInsert,
        OP_IdxDelete,
        OP_ResetSorter,
    ];
    let mut i = 0;
    while i < writes.len() {
        t[writes[i] as usize] |= 2;
        i += 1;
    }
    t
};

/// The `OP_OpenDup` groups of a program: cursor -> the cursor whose
/// ephemeral table it duplicates. A program has a handful at most, and
/// they are looked up before every cursor opcode, so a flat list.
#[derive(Default, Debug)]
pub(crate) struct DupGroups {
    /// `(dup, group)` pairs.
    list: Vec<(usize, usize)>,
    /// By cursor number: whether the cursor is in a group (as a duplicate
    /// or as the cursor that opened the table), for the check before every
    /// cursor opcode.
    member: Vec<bool>,
}

impl DupGroups {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.list.clear();
        self.member.clear();
    }

    /// The group of duplicate cursor `cur`.
    #[inline]
    pub(crate) fn get(&self, cur: usize) -> Option<usize> {
        self.list.iter().find(|e| e.0 == cur).map(|e| e.1)
    }

    /// Whether `cur` is in a group, as a duplicate or as the cursor that
    /// opened the table.
    #[inline]
    pub(crate) fn involves(&self, cur: usize) -> bool {
        self.member.get(cur).copied().unwrap_or(false)
    }

    fn rebuild_members(&mut self) {
        self.member.clear();
        for &(a, b) in &self.list {
            let n = a.max(b) + 1;
            if self.member.len() < n {
                self.member.resize(n, false);
            }
            self.member[a] = true;
            self.member[b] = true;
        }
    }

    pub(crate) fn insert(&mut self, cur: usize, group: usize) {
        match self.list.iter_mut().find(|e| e.0 == cur) {
            Some(e) => e.1 = group,
            None => self.list.push((cur, group)),
        }
        self.rebuild_members();
    }

    pub(crate) fn remove(&mut self, cur: usize) {
        self.list.retain(|e| e.0 != cur);
        self.rebuild_members();
    }

    /// The duplicates of `group` (not `group` itself).
    #[inline]
    fn dups_of(&self, group: usize) -> impl Iterator<Item = usize> + '_ {
        self.list.iter().filter(move |e| e.1 == group).map(|e| e.0)
    }
}

impl VdbeExec<'_> {
    /// `case OP_OpenDup`: cursor `P1` on the same ephemeral table as cursor
    /// `P2`.
    ///
    /// The private database of an ephemeral table is owned by one cursor
    /// (`VdbeCursor::eph`); the cursors of a duplicate group hand it to
    /// whichever member is about to be used (see [`Self::claim_dup_eph`]).
    pub(crate) fn op_open_dup(&mut self, op: &VdbeOp) -> Result<()> {
        let p2 = op.p2 as usize;
        let (root, ki, n_field) = match self.cursors.get(p2).and_then(|c| c.as_deref()) {
            Some(c) if c.is_ephemeral && c.e_cur_type == CURTYPE_BTREE => {
                (c.bt.root, c.key_info.clone(), c.n_field)
            }
            _ => {
                return Err(Error::Error(
                    "vm: OP_OpenDup of a non-ephemeral cursor".into(),
                ));
            }
        };
        let group = self.s.eph_dups.get(p2).unwrap_or(p2);
        let mut c = VdbeCursor::new(CURTYPE_BTREE, -1, n_field, BtCursor::new(root, ki));
        c.is_ephemeral = true;
        c.null_row = true;
        self.alloc_cursor(op.p1, c);
        self.s.eph_dups.insert(op.p1 as usize, group);
        Ok(())
    }

    /// Before an opcode on a cursor of an `OP_OpenDup` group: give the
    /// group's ephemeral database to that cursor, and before a write save
    /// the positions of the other members (`saveAllCursors`).
    #[inline(always)]
    pub(crate) fn claim_dup_eph(&mut self, op: &VdbeOp) -> Result<()> {
        let cur = op.p1 as usize;
        // A cursor outside the groups, or a read through the cursor that
        // holds the database already: nothing to hand over.
        if !op_uses_cursor_p1(op.opcode)
            || !self.s.eph_dups.involves(cur)
            || (!op_writes_cursor_p1(op.opcode)
                && op.opcode != OP_Close
                && self
                    .cursors
                    .get(cur)
                    .and_then(|c| c.as_deref())
                    .is_some_and(|c| c.eph.is_some()))
        {
            return Ok(());
        }
        self.claim_dup_eph_slow(op)
    }

    /// [`claim_dup_eph`](Self::claim_dup_eph) of a cursor of a group that
    /// is to be handed the database, or that writes.
    #[inline(never)]
    fn claim_dup_eph_slow(&mut self, op: &VdbeOp) -> Result<()> {
        let cur = op.p1 as usize;
        let holds = |cs: &[Option<alloc::boxed::Box<VdbeCursor>>], i: usize| {
            cs.get(i)
                .and_then(|c| c.as_deref())
                .is_some_and(|c| c.eph.is_some())
        };
        let group = match self.s.eph_dups.get(cur) {
            Some(g) => g,
            None if self.s.eph_dups.involves(cur) => cur,
            None => return Ok(()),
        };
        // The group's members (the cursor that opened the table first),
        // without allocating: this runs before every cursor opcode.
        let dups = &self.s.eph_dups;
        let members = || core::iter::once(group).chain(dups.dups_of(group));
        if !holds(&self.cursors, cur) {
            let Some(from) = members().find(|&m| holds(&self.cursors, m)) else {
                return Ok(());
            };
            let eph = self.cursors[from]
                .as_deref_mut()
                .expect("cursor")
                .eph
                .take();
            match self.cursors.get_mut(cur).and_then(|c| c.as_deref_mut()) {
                Some(c) => c.eph = eph,
                None => self.cursors[from].as_deref_mut().expect("cursor").eph = eph,
            }
        }
        if op.opcode == OP_Close {
            // Keep the database with another member of the group.
            let eph = self.cursors[cur].as_deref_mut().and_then(|c| c.eph.take());
            if let Some(to) =
                members().find(|&m| m != cur && self.cursors.get(m).is_some_and(|c| c.is_some()))
            {
                self.cursors[to].as_deref_mut().expect("cursor").eph = eph;
            }
            self.s.eph_dups.remove(cur);
            return Ok(());
        }
        if op_writes_cursor_p1(op.opcode) {
            let Some(eph) = self.cursors[cur].as_deref_mut().and_then(|c| c.eph.take()) else {
                return Ok(());
            };
            for m in members() {
                if m == cur {
                    continue;
                }
                if let Some(c) = self.cursors.get_mut(m).and_then(|c| c.as_deref_mut()) {
                    if op.opcode == OP_ResetSorter {
                        // sqlite3BtreeClearTable: the table is emptied.
                        c.bt = BtCursor::new(c.bt.root, c.key_info.clone());
                        c.null_row = true;
                    } else {
                        c.bt.save_position(&*eph)?;
                    }
                    // Drop the cached row's page too (as `save_all_cursors`
                    // does), so that the write does not copy the page.
                    c.row.page = None;
                    c.cache_status = CACHE_STALE;
                }
            }
            self.cursors[cur].as_deref_mut().expect("cursor").eph = Some(eph);
        }
        Ok(())
    }
}

/// What sumStep / sumInverse add for `m`: its `sqlite3_value_numeric_type`
/// integer, else its `sqlite3_value_double` (the C string's numeric prefix
/// for a text or blob).
fn sum_operand(m: &Mem) -> Value {
    if m.flags & MEM_INT != 0 {
        Value::Integer(m.i)
    } else if m.flags & MEM_STR != 0 && m.flags & (MEM_REAL | MEM_INTREAL) == 0 {
        // (Without copying the register: the conversion is not kept.)
        match m.numeric_affinity_of() {
            Some(Ok(i)) => Value::Integer(i),
            Some(Err(r)) => Value::Real(r),
            None => Value::Real(m.real_value()),
        }
    } else {
        Value::Real(m.real_value())
    }
}
