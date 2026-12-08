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

use super::exec::{VdbeEnv, VdbeExec};
use super::mem::{MEM_AGG, MEM_NULL, MEM_STR, MEM_SUBTYPE, Mem, sqlite3_mem_compare};
use super::{P4, VdbeOp};
use crate::error::{Error, Result};
use crate::exec::eval::{DecimalSumAcc, PercentileAcc, SumState};
use crate::exec::window_agg::GroupConcat;
use crate::value::Value;
use crate::vm::codegen::func::SQLITE_RESULT_SUBTYPE;
use crate::vm::opcodes::OP_CollSeq;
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
    /// `json_group_array` / `jsonb_group_array`: the elements so far.
    JsonArray {
        /// `jsonb_group_array`.
        blob: bool,
        /// The elements.
        items: Vec<crate::exec::json::Json>,
    },
    /// `json_group_object` / `jsonb_group_object`: the members so far.
    JsonObject {
        /// `jsonb_group_object`.
        blob: bool,
        /// `(label, value)` pairs.
        items: Vec<(alloc::string::String, crate::exec::json::Json)>,
    },
}

impl AggCtx {
    /// A fresh (zeroed) context for `def`.
    fn new(def: &FuncDef) -> Result<AggCtx> {
        let name = def.name.as_str();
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
            "json_group_array" | "jsonb_group_array" => AggCtx::JsonArray {
                blob: name.starts_with("jsonb"),
                items: Vec::new(),
            },
            "json_group_object" | "jsonb_group_object" => AggCtx::JsonObject {
                blob: name.starts_with("jsonb"),
                items: Vec::new(),
            },
            _ => match crate::util::percentile::PercentileKind::from_name(name) {
                Some(k) => AggCtx::Percentile(PercentileAcc::new(k)),
                None => return Err(Error::Unsupported("vm: aggregate function body")),
            },
        })
    }

    /// `xSFunc` (the step). Returns `true` for `sqlite3SkipAccumulatorLoad`.
    fn step(&mut self, argv: &[Mem], coll: Option<&CollSeq>) -> Result<bool> {
        match self {
            AggCtx::Count(n) => {
                if argv.is_empty() || argv[0].flags & MEM_NULL == 0 {
                    *n += 1;
                }
            }
            AggCtx::Sum(_, st) => {
                if argv[0].flags & MEM_NULL == 0 {
                    st.step(&argv[0].to_value());
                }
            }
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
                let args: Vec<Value> = argv.iter().map(Mem::to_value).collect();
                gc.step(&args);
            }
            AggCtx::Percentile(acc) => {
                let y = argv[0].to_value();
                let frac = argv.get(1).map(Mem::to_value);
                acc.step(&y, frac.as_ref())?;
            }
            AggCtx::DecimalSum(acc) => acc.step(&argv[0].to_value()),
            AggCtx::JsonArray { items, .. } => items.push(json_of(&argv[0])),
            AggCtx::JsonObject { items, .. } => {
                if argv[0].flags & MEM_NULL == 0 {
                    let k = crate::exec::eval::to_text(&argv[0].to_value());
                    items.push((k, json_of(&argv[1])));
                }
            }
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
                    st.inverse(&argv[0].to_value());
                }
            }
            AggCtx::GroupConcat(gc) => {
                let args: Vec<Value> = argv.iter().map(Mem::to_value).collect();
                gc.inverse(&args);
            }
            AggCtx::JsonArray { items, .. } => {
                if !items.is_empty() {
                    items.remove(0);
                }
            }
            AggCtx::JsonObject { items, .. } => {
                if !items.is_empty() {
                    items.remove(0);
                }
            }
            _ => return Err(Error::Unsupported("vm: xInverse of this aggregate")),
        }
        Ok(())
    }

    /// `xValue` / `xFinalize`: the current result into `out`.
    fn value(&self, out: &mut Mem) -> Result<()> {
        match self {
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
            AggCtx::GroupConcat(gc) => out.set_value(&gc.value()),
            AggCtx::Percentile(acc) => out.set_value(&acc.finalize()?),
            AggCtx::DecimalSum(acc) => out.set_value(&acc.finalize()),
            AggCtx::JsonArray { blob, items } => {
                let j = crate::exec::json::Json::Array(items.clone());
                json_result(out, j, *blob);
            }
            AggCtx::JsonObject { blob, items } => {
                let j = crate::exec::json::Json::Object(
                    items
                        .iter()
                        .map(|(k, v)| (k.clone(), None, v.clone()))
                        .collect(),
                );
                json_result(out, j, *blob);
            }
        }
        Ok(())
    }
}

/// An argument as a JSON value (`jsonAppendSqlValue`): text carrying the
/// JSON subtype is embedded as JSON.
fn json_of(m: &Mem) -> crate::exec::json::Json {
    let subtype =
        m.flags & MEM_SUBTYPE != 0 && m.e_subtype == JSON_SUBTYPE && m.flags & MEM_STR != 0;
    crate::exec::func::arg_to_json_with_subtype(&m.to_value(), subtype)
}

/// The result of a JSON aggregate: text with the JSON subtype, or JSONB.
fn json_result(out: &mut Mem, j: crate::exec::json::Json, blob: bool) {
    if blob {
        out.set_blob(&j.to_jsonb());
    } else {
        out.set_str(j.serialize().as_bytes());
        out.e_subtype = JSON_SUBTYPE;
        out.flags |= MEM_SUBTYPE;
    }
}

impl VdbeExec<'_> {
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
            P4::CollSeq(c) => Some(c.clone()),
            _ => None,
        });
        if self.a_mem[p3].flags & MEM_AGG == 0 || !self.agg_ctx.contains_key(&p3) {
            let ctx = AggCtx::new(def)?;
            self.agg_ctx.insert(p3, ctx);
            self.a_mem[p3].flags = MEM_AGG;
        }
        let ctx = self.agg_ctx.get_mut(&p3).expect("aggregate context");
        let argv = &self.a_mem[p2..p2 + n];
        if op.p1 != 0 {
            ctx.inverse(argv)?;
        } else if ctx.step(argv, coll.as_ref())? {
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
        let fresh;
        let ctx = if self.a_mem[p1].flags & MEM_AGG != 0
            && let Some(c) = self.agg_ctx.get(&p1)
        {
            c
        } else {
            fresh = AggCtx::new(def)?;
            &fresh
        };
        let mut out = Mem::default();
        ctx.value(&mut out)?;
        if def.func_flags & SQLITE_RESULT_SUBTYPE == 0 {
            out.flags &= !MEM_SUBTYPE;
        }
        if op.p3 != 0 {
            // OP_AggValue (sqlite3VdbeMemAggValue): the context lives on.
            self.a_mem[op.p3 as usize] = out;
        } else {
            // sqlite3VdbeMemFinalize: the context is released.
            self.agg_ctx.remove(&p1);
            self.a_mem[p1] = out;
        }
        Ok(())
    }
}
