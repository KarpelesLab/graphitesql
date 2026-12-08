//! Nested-loop execution of a [`super::where_plan::JoinPlan`] (`wherecode.c`).
//!
//! Each level of the plan reads its table through the access path the planner
//! chose — a rowid seek or range, an index equality/range scan (stopping at
//! the first key past the upper bound), a covering index scan, a full scan, or
//! an automatic index built once per statement — and the rows stream straight
//! into the next level, so a selective outer level never touches most of the
//! inner tables. Every WHERE/ON conjunct is re-evaluated at the first level
//! where all of its tables are bound, so a seek only has to return a *superset*
//! of the matching rows: correctness never rests on the seek bounds.

use super::where_plan::{Access, Bound, CmpOp, EqKey, JoinPlan};
use super::{Connection, InputRow, TableMeta, promote_real_columns};
use crate::btree::cursor::{TableCursor, read_payload};
use crate::btree::page::{BtreePage, PageType};
use crate::error::{Error, Result};
use crate::exec::eval::{self, Affinity, EvalCtx, Params};
use crate::format::TextEncoding;
use crate::format::record::decode_record;
use crate::pager::PageSource;
use crate::sql::ast::Expr;
use crate::value::{Collation, Value, cmp_values_coll};
use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cmp::Ordering;

/// A comparison operand whose value needs no expression evaluation.
enum Opnd {
    /// A slot of the combined row (a bare column reference).
    Slot(usize),
    /// A constant (literal or bound parameter), evaluated once.
    Val(Value),
    /// `l op r` for an arithmetic operator (no affinity, no collation).
    Arith(crate::sql::ast::BinaryOp, Box<Opnd>, Box<Opnd>),
}

/// A WHERE/ON conjunct, compiled when it has a common simple shape.
enum Pred {
    /// `l op r` with both operands simple: the comparison affinities and the
    /// collation are resolved once, exactly as `eval` resolves them per row.
    Cmp {
        op: CmpOp,
        ne: bool,
        l: Opnd,
        r: Opnd,
        /// The affinity coercion applied to each operand before comparing.
        l_aff: Option<Affinity>,
        r_aff: Option<Affinity>,
        coll: Collation,
    },
    /// `x BETWEEN lo AND hi`: true exactly when both comparisons are.
    Both(Box<Pred>, Box<Pred>),
    /// Anything else: evaluate the conjunct expression.
    Eval,
}

/// Whether `aff.coerce(v)` would return `v` unchanged (skips the clone).
fn coerce_is_noop(aff: Affinity, v: &Value) -> bool {
    matches!(
        (aff, v),
        (Affinity::Blob, _)
            | (_, Value::Null | Value::Blob(_))
            | (Affinity::Integer | Affinity::Numeric, Value::Integer(_))
            | (Affinity::Real, Value::Real(_))
            | (Affinity::Text, Value::Text(_))
    )
}

/// How a b-tree walk ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Walk {
    /// Keep going with the next subtree.
    More,
    /// Past the upper bound: this scan is over.
    Done,
    /// The consumer asked to stop (the row cap was reached).
    Halt,
}

/// An automatic index: the table's rows sorted in the index's key order.
struct AutoIndex {
    rows: Vec<(i64, Vec<Value>)>,
}

/// Executor state for one run of a plan.
struct Exec<'a> {
    conn: &'a Connection,
    plan: &'a JoinPlan,
    params: &'a Params,
    src: &'a dyn PageSource,
    enc: TextEncoding,
    usable: usize,
    /// The combined row being built (every table's columns, declared order).
    row: Vec<Value>,
    out: Vec<InputRow>,
    /// Stop once this many rows have been produced (`LIMIT`+`OFFSET`).
    max: Option<usize>,
    /// Per level: lazily built automatic index.
    auto: Vec<Option<AutoIndex>>,
    /// Per level: lazily decoded table rows for an inner full scan.
    full: Vec<Option<Vec<RowidRow>>>,
    /// Each conjunct, compiled.
    preds: Vec<Pred>,
    /// Seek-probe expressions that are bare columns: `(node address, slot)`.
    probe_slots: Vec<(usize, usize)>,
    /// Per level, the `MultiOr` accesses being run (outermost first, as an
    /// OR sub-plan may itself be an OR scan): the current disjunct's gate
    /// and the rowids produced so far (SQLite's RowSet).
    or_stack: Vec<Vec<(&'a Expr, alloc::collections::BTreeSet<i64>)>>,
}

/// Every seek-probe expression of an access path.
fn collect_probes<'p>(access: &'p Access, probes: &mut Vec<&'p Expr>) {
    match access {
        Access::RowidEq(e) => probes.push(e),
        Access::RowidIn(list) => probes.extend(list.iter()),
        Access::RowidRange(lo, hi) => {
            probes.extend(lo.iter().chain(hi.iter()).map(|b| &b.0));
        }
        Access::Index { eq, lo, hi, .. } => {
            for k in eq {
                match k {
                    EqKey::One(e, _) => probes.push(e),
                    EqKey::In { list, .. } => probes.extend(list.iter()),
                }
            }
            probes.extend(lo.iter().chain(hi.iter()).map(|b| &b.expr));
        }
        Access::Auto { keys, .. } => probes.extend(keys.iter().map(|k| &k.1)),
        Access::MultiOr(subs) => {
            for (_, sub) in subs {
                collect_probes(sub, probes);
            }
        }
        Access::FullScan => {}
    }
}

impl Connection {
    /// Run `plan`, returning the joined rows (already filtered by every WHERE
    /// and ON conjunct) in nested-loop order. `max` caps the number of rows
    /// produced. Returns `Ok(None)` if evaluating some conjunct failed: the
    /// caller then reruns the query on the historical path, which reports
    /// errors in SQLite's precedence order.
    pub(super) fn run_join_plan(
        &self,
        plan: &JoinPlan,
        params: &Params,
        max: Option<usize>,
    ) -> Result<Option<Vec<InputRow>>> {
        let src = self.backend.source();
        let mut ex = Exec {
            conn: self,
            plan,
            params,
            src,
            enc: src.header().text_encoding,
            usable: src.usable_size(),
            row: alloc::vec![Value::Null; plan.columns.len()],
            out: Vec::new(),
            max,
            auto: plan.levels.iter().map(|_| None).collect(),
            full: plan.levels.iter().map(|_| None).collect(),
            preds: Vec::new(),
            probe_slots: Vec::new(),
            or_stack: plan.levels.iter().map(|_| Vec::new()).collect(),
        };
        ex.preds = plan.conjuncts.iter().map(|c| ex.compile(c)).collect();
        let mut probes: Vec<&Expr> = Vec::new();
        for lv in &plan.levels {
            collect_probes(&lv.access, &mut probes);
        }
        for e in probes {
            if let Some(slot) = ex.slot_of(e) {
                ex.probe_slots.push((e as *const Expr as usize, slot));
            }
        }
        if max == Some(0) {
            return Ok(Some(Vec::new()));
        }
        for &c in &plan.constant_filters {
            match ex.test(c) {
                Ok(true) => {}
                Ok(false) => return Ok(Some(Vec::new())),
                Err(_) => return Ok(None),
            }
        }
        match ex.level(0) {
            Ok(_) => Ok(Some(ex.out)),
            Err(Error::Corrupt(m)) => Err(Error::Corrupt(m)),
            Err(_) => Ok(None),
        }
    }
}

impl<'a> Exec<'a> {
    fn ctx(&self) -> EvalCtx<'_> {
        EvalCtx {
            row: &self.row,
            columns: &self.plan.columns,
            rowid: None,
            params: self.params,
            anon_counter: core::cell::Cell::new(0),
            subqueries: Some(self.conn),
        }
    }

    /// The combined-row slot a bare column reference reads.
    fn slot_of(&self, e: &Expr) -> Option<usize> {
        let Expr::Column {
            schema: None,
            table,
            column,
            ..
        } = e
        else {
            return None;
        };
        let mut found = None;
        for t in &self.plan.tables {
            if table
                .as_deref()
                .is_some_and(|q| !t.qual.eq_ignore_ascii_case(q))
            {
                continue;
            }
            if let Some(ci) = t
                .meta
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(column))
            {
                if found.is_some() {
                    return None;
                }
                found = Some(t.off + ci);
            }
        }
        found
    }

    /// A simple comparison operand: `(operand, its affinity, its collation)`.
    fn operand(&self, e: &Expr) -> Option<(Opnd, Option<Affinity>, Option<Collation>)> {
        match e {
            Expr::Paren(x) => self.operand(x),
            Expr::Column {
                schema: None,
                table,
                column,
                ..
            } => {
                if let Some(slot) = self.slot_of(e) {
                    let c = &self.plan.columns[slot];
                    return Some((Opnd::Slot(slot), Some(c.affinity), Some(c.collation)));
                }
                // A correlated reference names no column of this query's
                // tables: bind the enclosing row's value (fixed for this run).
                let inner = self.plan.tables.iter().any(|t| match table {
                    Some(q) => t.qual.eq_ignore_ascii_case(q),
                    None => t
                        .meta
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(column)),
                });
                if inner || (table.is_none() && eval::is_rowid_alias(column)) {
                    return None;
                }
                let (v, aff, coll) = self.conn.outer_column(table.as_deref(), column)?;
                Some((Opnd::Val(v), Some(aff), Some(coll)))
            }
            Expr::Literal(_) | Expr::Parameter(_) => {
                let v = eval::eval(e, &self.ctx()).ok()?;
                Some((Opnd::Val(v), None, None))
            }
            Expr::Binary { op, left, right }
                if matches!(
                    op,
                    crate::sql::ast::BinaryOp::Add
                        | crate::sql::ast::BinaryOp::Sub
                        | crate::sql::ast::BinaryOp::Mul
                        | crate::sql::ast::BinaryOp::Div
                        | crate::sql::ast::BinaryOp::Mod
                ) =>
            {
                // An arithmetic result carries neither affinity nor collation.
                let (l, _, _) = self.operand(left)?;
                let (r, _, _) = self.operand(right)?;
                Some((Opnd::Arith(*op, Box::new(l), Box::new(r)), None, None))
            }
            _ => None,
        }
    }

    /// Compile a conjunct (see [`Pred`]).
    fn compile(&self, e: &Expr) -> Pred {
        let mut e = e;
        while let Expr::Paren(x) = e {
            e = x;
        }
        if let Expr::Between {
            expr,
            low,
            high,
            negated: false,
        } = e
        {
            // Each bound compares like `expr >= low` / `expr <= high` (operand
            // affinities, the expression's collation first).
            let ge = self.compile_cmp(CmpOp::Ge, false, expr, low);
            let le = self.compile_cmp(CmpOp::Le, false, expr, high);
            return match (&ge, &le) {
                (Pred::Cmp { .. }, Pred::Cmp { .. }) => Pred::Both(Box::new(ge), Box::new(le)),
                _ => Pred::Eval,
            };
        }
        let Expr::Binary { op, left, right } = e else {
            return Pred::Eval;
        };
        let (cop, ne) = match op {
            crate::sql::ast::BinaryOp::NotEq => (CmpOp::Eq, true),
            o => match CmpOp::from_binary(*o) {
                Some(c) => (c, false),
                None => return Pred::Eval,
            },
        };
        self.compile_cmp(cop, ne, left, right)
    }

    /// Compile `left op right` (negated for `<>`) when both operands are simple.
    fn compile_cmp(&self, cop: CmpOp, ne: bool, left: &Expr, right: &Expr) -> Pred {
        let (Some((l, la, lc)), Some((r, ra, rc))) = (self.operand(left), self.operand(right))
        else {
            return Pred::Eval;
        };
        Pred::Cmp {
            op: cop,
            ne,
            l,
            r,
            l_aff: super::vdbe::side_comparison_affinity(la, ra),
            r_aff: super::vdbe::side_comparison_affinity(ra, la),
            coll: lc.or(rc).unwrap_or_default(),
        }
    }

    fn opnd<'v>(&'v self, o: &'v Opnd) -> Cow<'v, Value> {
        match o {
            Opnd::Slot(i) => Cow::Borrowed(&self.row[*i]),
            Opnd::Val(v) => Cow::Borrowed(v),
            Opnd::Arith(op, l, r) => {
                Cow::Owned(eval::arithmetic_values(*op, &self.opnd(l), &self.opnd(r)))
            }
        }
    }

    /// Evaluate conjunct `c` against the current row.
    fn test(&self, c: usize) -> Result<bool> {
        match self.preds.get(c) {
            Some(p @ (Pred::Cmp { .. } | Pred::Both(..))) => Ok(self.holds(p)),
            _ => {
                let v = eval::eval(&self.plan.conjuncts[c], &self.ctx())?;
                Ok(eval::truth(&v) == Some(true))
            }
        }
    }

    /// Whether a compiled predicate is true for the current row.
    fn holds(&self, p: &Pred) -> bool {
        if let Pred::Both(a, b) = p {
            return self.holds(a) && self.holds(b);
        }
        if let Pred::Cmp {
            op,
            ne,
            l,
            r,
            l_aff,
            r_aff,
            coll,
        } = p
        {
            let (lv, rv) = (self.opnd(l), self.opnd(r));
            let (lv, rv) = (lv.as_ref(), rv.as_ref());
            if matches!(lv, Value::Null) || matches!(rv, Value::Null) {
                return false;
            }
            let lc;
            let lv = match l_aff {
                Some(a) if !coerce_is_noop(*a, lv) => {
                    lc = a.coerce(lv.clone());
                    &lc
                }
                _ => lv,
            };
            let rc;
            let rv = match r_aff {
                Some(a) if !coerce_is_noop(*a, rv) => {
                    rc = a.coerce(rv.clone());
                    &rc
                }
                _ => rv,
            };
            let ord = cmp_values_coll(lv, rv, *coll);
            let hit = match op {
                CmpOp::Eq => ord == Ordering::Equal,
                CmpOp::Lt => ord == Ordering::Less,
                CmpOp::Le => ord != Ordering::Greater,
                CmpOp::Gt => ord == Ordering::Greater,
                CmpOp::Ge => ord != Ordering::Less,
            };
            return hit != *ne;
        }
        false
    }

    fn value(&self, e: &Expr, aff: Option<Affinity>) -> Result<Value> {
        let id = e as *const Expr as usize;
        let v = match self.probe_slots.iter().find(|p| p.0 == id) {
            Some(&(_, slot)) => self.row[slot].clone(),
            None => eval::eval(e, &self.ctx())?,
        };
        Ok(match aff {
            Some(a) => a.coerce(v),
            None => v,
        })
    }

    /// Place a table row in the combined row and continue with the next level.
    /// Returns `false` once the output cap is reached.
    fn emit(&mut self, li: usize, rowid: i64, values: &[Value]) -> Result<bool> {
        let t = &self.plan.tables[self.plan.levels[li].tab];
        let off = t.off;
        self.row[off..off + values.len()].clone_from_slice(values);
        self.proceed(li, rowid)
    }

    /// [`emit`](Self::emit) for a row given as its stored record.
    fn emit_record(&mut self, li: usize, rowid: i64, payload: &[u8]) -> Result<bool> {
        if self.fill_row(li, rowid, payload) {
            return self.proceed(li, rowid);
        }
        let values = self
            .conn
            .decode_full_row(self.meta(li), rowid, payload, self.enc)?;
        self.emit(li, rowid, &values)
    }

    /// Decode the record straight into level `li`'s slots of the combined
    /// row, materializing only the columns the query uses (the others read
    /// as NULL; nothing references them). `false` when the record needs the
    /// general decoder (UTF-16 text, columns added by `ALTER TABLE` and
    /// missing from the record, generated columns, a malformed record).
    fn fill_row(&mut self, li: usize, rowid: i64, payload: &[u8]) -> bool {
        if self.enc != TextEncoding::Utf8 {
            return false;
        }
        let plan = self.plan;
        let t = &plan.tables[plan.levels[li].tab];
        let meta = &t.meta;
        let Some(mut fields) = Fields::new(payload) else {
            return false;
        };
        // Fields past the last used column are not even parsed.
        let n_parse = if t.col_used & (1u64 << 63) != 0 {
            meta.columns.len()
        } else {
            meta.columns
                .len()
                .min(64 - t.col_used.leading_zeros() as usize)
        };
        for (i, col) in meta.columns.iter().enumerate() {
            if meta.is_virtual(i) {
                return false;
            }
            let used = t.col_used & (1u64 << i.min(63)) != 0;
            if i >= n_parse {
                if !matches!(self.row[t.off + i], Value::Null) {
                    self.row[t.off + i] = Value::Null;
                }
                continue;
            }
            let Some(Some(f)) = fields.next_field() else {
                return false;
            };
            self.row[t.off + i] = if !used {
                Value::Null
            } else {
                match f {
                    Field::Null => Value::Null,
                    // A REAL column reads a stored integer back as a real.
                    Field::Int(x) if col.affinity == Affinity::Real => Value::Real(x as f64),
                    Field::Int(x) => Value::Integer(x),
                    Field::Real(r) => Value::Real(r),
                    Field::Text(b) => Value::Text(crate::value::Text::from_bytes(b.to_vec())),
                    Field::Blob(b) => Value::Blob(b.to_vec()),
                }
            };
        }
        if let Some(ipk) = meta.ipk {
            self.row[t.off + ipk] = Value::Integer(rowid);
        }
        true
    }

    /// Visit the rows of level `li`'s table b-tree (subtree `page_no`) with
    /// rowids in `lo..=hi`, in rowid order, emitting each. Record bytes are
    /// read in place unless the row overflows its page.
    fn walk_table(
        &mut self,
        li: usize,
        page_no: u32,
        lo: Option<i64>,
        hi: Option<i64>,
        depth: u32,
    ) -> Result<Walk> {
        if depth > 64 {
            return Err(Error::Corrupt("table b-tree too deep".into()));
        }
        let bt = BtreePage::parse(self.src.page(page_no)?)?;
        let n = bt.num_cells();
        match bt.page_type() {
            PageType::LeafTable => {
                let mut i = 0;
                if let Some(lo) = lo {
                    let mut h = n;
                    while i < h {
                        let mid = (i + h) / 2;
                        if bt.table_leaf_cell(mid, self.usable)?.rowid < lo {
                            i = mid + 1;
                        } else {
                            h = mid;
                        }
                    }
                }
                for k in i..n {
                    let cell = bt.table_leaf_cell(k, self.usable)?;
                    if hi.is_some_and(|h| cell.rowid > h) {
                        return Ok(Walk::Done);
                    }
                    let p = &cell.payload;
                    let go = if p.overflow == 0 && p.local_len == p.total_len {
                        let bytes = bt
                            .data()
                            .get(p.local_offset..p.local_offset + p.local_len)
                            .ok_or_else(|| Error::Corrupt("table cell past end of page".into()))?;
                        self.emit_record(li, cell.rowid, bytes)?
                    } else {
                        let bytes = read_payload(self.src, bt.data(), p)?;
                        self.emit_record(li, cell.rowid, &bytes)?
                    };
                    if !go {
                        return Ok(Walk::Halt);
                    }
                }
                Ok(Walk::More)
            }
            PageType::InteriorTable => {
                // Child `i` holds rowids up to key `i`; the right child the rest.
                let mut i = 0;
                if let Some(lo) = lo {
                    let mut h = n;
                    while i < h {
                        let mid = (i + h) / 2;
                        if bt.table_interior_key(mid)? < lo {
                            i = mid + 1;
                        } else {
                            h = mid;
                        }
                    }
                }
                for k in i..=n {
                    match self.walk_table(li, bt.child_pointer(k)?, lo, hi, depth + 1)? {
                        Walk::More => {}
                        w => return Ok(w),
                    }
                    if k < n
                        && hi.is_some_and(|h| bt.table_interior_key(k).is_ok_and(|key| key >= h))
                    {
                        return Ok(Walk::Done);
                    }
                }
                Ok(Walk::More)
            }
            _ => Err(Error::Corrupt("table scan on a non-table b-tree".into())),
        }
    }

    /// Continue from level `li` once its table's slots hold the current row.
    fn proceed(&mut self, li: usize, rowid: i64) -> Result<bool> {
        let lv = &self.plan.levels[li];
        let t = &self.plan.tables[lv.tab];
        if let Some(rs) = t.rowid_slot {
            self.row[rs] = Value::Integer(rowid);
        }
        // A MULTI_OR scan: each running disjunct's gate must hold, and the
        // row must not have come from an earlier disjunct.
        for j in 0..self.or_stack[li].len() {
            let gate = self.or_stack[li][j].0;
            if !matches!(gate, Expr::Literal(_)) {
                let v = eval::eval(gate, &self.ctx())?;
                if eval::truth(&v) != Some(true) {
                    return Ok(true);
                }
            }
        }
        for j in (0..self.or_stack[li].len()).rev() {
            if !self.or_stack[li][j].1.insert(rowid) {
                return Ok(true);
            }
        }
        for &c in &lv.filters {
            if !self.test(c)? {
                return Ok(true);
            }
        }
        if li + 1 < self.plan.levels.len() {
            return self.level(li + 1);
        }
        self.out.push(InputRow {
            values: self.row.clone(),
            rowid: None,
        });
        Ok(self.max.is_none_or(|m| self.out.len() < m))
    }

    /// Scan level `li`'s index `index` for the entries whose leading columns
    /// equal `key`, within the optional range `first..last` (stored-key order:
    /// value, inclusive) on the next column. `false` once the output cap is
    /// reached.
    fn index_scan(
        &mut self,
        li: usize,
        index: usize,
        covering: bool,
        key: Vec<Value>,
        first: Option<(Value, bool)>,
        last: Option<(Value, bool)>,
    ) -> Result<bool> {
        let plan = self.plan;
        let lv = &plan.levels[li];
        let ix = &plan.tables[lv.tab].indexes[index].meta;
        let mk = |b: Option<(Value, bool)>| -> (Vec<Value>, bool) {
            let mut k = key.clone();
            match b {
                Some((v, inc)) => {
                    k.push(v);
                    (k, inc)
                }
                None => (k, true),
            }
        };
        let (lower, lower_inc) = mk(first);
        let (upper, upper_inc) = mk(last);
        let colls: &[Collation] = &ix.collations;
        let descs: &[bool] = &ix.descending;
        let walker = IndexWalk {
            src: self.src,
            enc: self.enc,
            usable: self.usable,
            lower: (!lower.is_empty()).then_some((&lower[..], lower_inc)),
            upper: (!upper.is_empty()).then_some((&upper[..], upper_inc)),
            colls,
            descs,
        };
        let root = ix.root;
        let tab = lv.tab;
        // `walk` also stops at the upper bound; only a `false` from
        // `emit` (the output cap) stops the whole join.
        let mut keep = true;
        walker.walk(root, &mut |bytes| {
            // A non-covering entry only needs its trailing rowid.
            let rec = if covering || self.enc != TextEncoding::Utf8 {
                decode_record(bytes, self.enc)?
            } else {
                match Fields::new(bytes).and_then(Fields::last) {
                    Some(Field::Int(r)) => alloc::vec![Value::Integer(r)],
                    _ => decode_record(bytes, self.enc)?,
                }
            };
            let Some(Value::Integer(rowid)) = rec.last().cloned() else {
                return Err(Error::Corrupt("index entry without a rowid".into()));
            };
            let values = if covering {
                let t = &plan.tables[tab];
                let ix = &t.indexes[index].meta;
                let mut v = alloc::vec![Value::Null; t.meta.columns.len()];
                for (j, &c) in ix.cols.iter().enumerate() {
                    if let Some(x) = rec.get(j) {
                        v[c] = x.clone();
                    }
                }
                promote_real_columns(&t.meta, &mut v);
                if let Some(ipk) = t.meta.ipk {
                    v[ipk] = Value::Integer(rowid);
                }
                v
            } else {
                match self.fetch(li, rowid)? {
                    Some(v) => v,
                    None => return Ok(true),
                }
            };
            keep = self.emit(li, rowid, &values)?;
            Ok(keep)
        })?;
        Ok(keep)
    }

    /// The distinct non-NULL values of an `IN` list as its ephemeral index
    /// holds them: with `aff` applied, ordered by `coll` (descending for a
    /// DESC index column), the last of several equal values kept.
    fn in_values(
        &self,
        list: &[Expr],
        aff: Option<Affinity>,
        coll: Collation,
        desc: bool,
    ) -> Result<Vec<Value>> {
        let mut vals = Vec::with_capacity(list.len());
        for e in list {
            let v = self.value(e, aff)?;
            if v != Value::Null {
                vals.push(v);
            }
        }
        vals.sort_by(|a, b| cmp_values_coll(a, b, coll));
        let mut out: Vec<Value> = Vec::with_capacity(vals.len());
        for v in vals {
            match out.last_mut() {
                Some(l) if cmp_values_coll(l, &v, coll) == Ordering::Equal => *l = v,
                _ => out.push(v),
            }
        }
        if desc {
            out.reverse();
        }
        Ok(out)
    }

    fn meta(&self, li: usize) -> &TableMeta {
        &self.plan.tables[self.plan.levels[li].tab].meta
    }

    /// Decode the row `rowid` of level `li`'s table (`None` if absent).
    fn fetch(&self, li: usize, rowid: i64) -> Result<Option<Vec<Value>>> {
        let meta = self.meta(li);
        let Some(payload) = rowid_payload(self.src, meta.root, rowid, self.usable)? else {
            return Ok(None);
        };
        self.conn
            .decode_full_row(meta, rowid, &payload, self.enc)
            .map(Some)
    }

    /// Run level `li` for the current outer rows.
    fn level(&mut self, li: usize) -> Result<bool> {
        let plan = self.plan;
        self.run_access(li, &plan.levels[li].access)
    }

    /// Read level `li`'s table through `access` for the current outer rows.
    fn run_access(&mut self, li: usize, access: &'a Access) -> Result<bool> {
        let plan = self.plan;
        let lv = &plan.levels[li];
        match access {
            Access::MultiOr(subs) => {
                let depth = self.or_stack[li].len();
                let mut res = Ok(true);
                for (gate, sub) in subs {
                    if self.or_stack[li].len() == depth {
                        self.or_stack[li].push((gate, Default::default()));
                    } else {
                        self.or_stack[li][depth].0 = gate;
                    }
                    match self.run_access(li, sub) {
                        Ok(true) => {}
                        other => {
                            res = other;
                            break;
                        }
                    }
                }
                self.or_stack[li].truncate(depth);
                res
            }
            Access::FullScan => {
                if li == 0 {
                    let root = self.meta(li).root;
                    return Ok(self.walk_table(li, root, None, None, 0)? != Walk::Halt);
                }
                if self.full[li].is_none() {
                    self.full[li] = Some(self.read_all(li)?);
                }
                let rows = self.full[li].take().unwrap_or_default();
                let mut res = Ok(true);
                for (rowid, r) in &rows {
                    match self.emit(li, *rowid, r) {
                        Ok(true) => {}
                        other => {
                            res = other;
                            break;
                        }
                    }
                }
                self.full[li] = Some(rows);
                res
            }
            Access::RowidEq(e) => {
                let v = self.value(e, None)?;
                let Some(rowid) = rowid_value(v) else {
                    return Ok(true);
                };
                let root = self.meta(li).root;
                match rowid_payload(self.src, root, rowid, self.usable)? {
                    Some(payload) => self.emit_record(li, rowid, &payload),
                    None => Ok(true),
                }
            }
            Access::RowidIn(list) => {
                let mut ids = Vec::with_capacity(list.len());
                for e in list {
                    if let Some(r) = rowid_value(self.value(e, None)?) {
                        ids.push(r);
                    }
                }
                ids.sort_unstable();
                ids.dedup();
                let root = self.meta(li).root;
                for rowid in ids {
                    if let Some(payload) = rowid_payload(self.src, root, rowid, self.usable)?
                        && !self.emit_record(li, rowid, &payload)?
                    {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Access::RowidRange(lo, hi) => {
                let mut start = None;
                if let Some((e, op)) = lo {
                    let v = self.value(e, None)?;
                    if v == Value::Null {
                        return Ok(true);
                    }
                    start = rowid_lower(&v, *op);
                    if start == Some(None) {
                        return Ok(true);
                    }
                }
                let mut stop = None;
                if let Some((e, op)) = hi {
                    let v = self.value(e, None)?;
                    if v == Value::Null {
                        return Ok(true);
                    }
                    stop = rowid_upper(&v, *op);
                    if stop == Some(None) {
                        return Ok(true);
                    }
                }
                let root = self.meta(li).root;
                Ok(self.walk_table(li, root, start.flatten(), stop.flatten(), 0)? != Walk::Halt)
            }
            Access::Index {
                index,
                eq,
                lo,
                hi,
                covering,
            } => {
                let ix = &plan.tables[lv.tab].indexes[*index].meta;
                // Each equality column's value(s), in the order the scan
                // visits them.
                let mut choices: Vec<Vec<Value>> = Vec::with_capacity(eq.len());
                for k in eq {
                    match k {
                        EqKey::One(e, aff) => {
                            let v = self.value(e, *aff)?;
                            if v == Value::Null {
                                return Ok(true);
                            }
                            choices.push(alloc::vec![v]);
                        }
                        EqKey::In {
                            list,
                            aff,
                            coll,
                            desc,
                        } => {
                            let vals = self.in_values(list, *aff, *coll, *desc)?;
                            if vals.is_empty() {
                                return Ok(true);
                            }
                            choices.push(vals);
                        }
                    }
                }
                let n_eq = choices.len();
                let bound =
                    |me: &Self, b: &Option<Bound>| -> Result<Option<Option<(Value, bool)>>> {
                        match b {
                            None => Ok(Some(None)),
                            // `x IS NOT NULL`: start (or stop) just past the NULLs.
                            Some(b) if b.not_null => Ok(Some(Some((Value::Null, false)))),
                            Some(b) => {
                                let v = me.value(&b.expr, b.aff)?;
                                if v == Value::Null {
                                    return Ok(None);
                                }
                                Ok(Some(Some((v, matches!(b.op, CmpOp::Ge | CmpOp::Le)))))
                            }
                        }
                    };
                let Some(lo_v) = bound(self, lo)? else {
                    return Ok(true);
                };
                let Some(hi_v) = bound(self, hi)? else {
                    return Ok(true);
                };
                // Bounds in stored-key order: a DESC range column swaps them.
                let desc = ix.descending.get(n_eq).copied().unwrap_or(false);
                let (first, last) = if desc { (hi_v, lo_v) } else { (lo_v, hi_v) };
                // Every combination of the equality values, the last column
                // varying fastest (nested IN loops).
                let mut at = alloc::vec![0usize; n_eq];
                loop {
                    let key: Vec<Value> = choices
                        .iter()
                        .zip(&at)
                        .map(|(c, &i)| c[i].clone())
                        .collect();
                    if !self.index_scan(li, *index, *covering, key, first.clone(), last.clone())? {
                        return Ok(false);
                    }
                    let mut j = n_eq;
                    loop {
                        if j == 0 {
                            return Ok(true);
                        }
                        j -= 1;
                        at[j] += 1;
                        if at[j] < choices[j].len() {
                            break;
                        }
                        at[j] = 0;
                    }
                }
            }
            Access::Auto { keys, extras } => {
                if self.auto[li].is_none() {
                    let mut rows = self.read_all(li)?;
                    // Index order: keys (comparison collation), the extra
                    // columns (BINARY), then the rowid — which the stable sort
                    // keeps from the rowid-ordered read.
                    rows.sort_by(|(_, a), (_, b)| {
                        for (c, _, _, coll) in keys {
                            let o = cmp_values_coll(&a[*c], &b[*c], *coll);
                            if o != Ordering::Equal {
                                return o;
                            }
                        }
                        for &c in extras {
                            let o = cmp_values_coll(&a[c], &b[c], Collation::Binary);
                            if o != Ordering::Equal {
                                return o;
                            }
                        }
                        Ordering::Equal
                    });
                    self.auto[li] = Some(AutoIndex { rows });
                }
                let mut probe = Vec::with_capacity(keys.len());
                for (_, e, aff, _) in keys {
                    let v = self.value(e, *aff)?;
                    if v == Value::Null {
                        return Ok(true);
                    }
                    probe.push(v);
                }
                let ai = self.auto[li].take().expect("auto index built");
                let cmp = |(_, r): &(i64, Vec<Value>)| -> Ordering {
                    for ((c, _, _, coll), p) in keys.iter().zip(&probe) {
                        let o = cmp_values_coll(&r[*c], p, *coll);
                        if o != Ordering::Equal {
                            return o;
                        }
                    }
                    Ordering::Equal
                };
                let start = ai.rows.partition_point(|r| cmp(r) == Ordering::Less);
                let mut res = Ok(true);
                for r in &ai.rows[start..] {
                    if cmp(r) != Ordering::Equal {
                        break;
                    }
                    match self.emit(li, r.0, &r.1) {
                        Ok(true) => {}
                        other => {
                            res = other;
                            break;
                        }
                    }
                }
                self.auto[li] = Some(ai);
                res
            }
        }
    }

    /// Every row of level `li`'s table, in rowid order.
    fn read_all(&self, li: usize) -> Result<Vec<(i64, Vec<Value>)>> {
        let meta = self.meta(li);
        let mut cur = TableCursor::new(self.src, meta.root);
        let mut ok = cur.first()?;
        let mut rows = Vec::new();
        while ok {
            let rowid = cur.rowid()?;
            let payload = cur.payload()?;
            rows.push((
                rowid,
                self.conn.decode_full_row(meta, rowid, &payload, self.enc)?,
            ));
            ok = cur.next()?;
        }
        Ok(rows)
    }
}

/// The record of row `rowid` in the table b-tree rooted at `root`: a
/// binary-search descent (`O(log n)` cells examined per page).
fn rowid_payload(
    src: &dyn PageSource,
    root: u32,
    rowid: i64,
    usable: usize,
) -> Result<Option<Vec<u8>>> {
    let mut page_no = root;
    loop {
        let page = BtreePage::parse(src.page(page_no)?)?;
        let n = page.num_cells();
        match page.page_type() {
            PageType::LeafTable => {
                let (mut lo, mut hi) = (0usize, n);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    let cell = page.table_leaf_cell(mid, usable)?;
                    match cell.rowid.cmp(&rowid) {
                        Ordering::Less => lo = mid + 1,
                        Ordering::Greater => hi = mid,
                        Ordering::Equal => {
                            return read_payload(src, page.data(), &cell.payload).map(Some);
                        }
                    }
                }
                return Ok(None);
            }
            PageType::InteriorTable => {
                // The first cell whose key is >= rowid, else the right child.
                let (mut lo, mut hi) = (0usize, n);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    if page.table_interior_key(mid)? < rowid {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                page_no = page.child_pointer(lo)?;
            }
            _ => return Err(Error::Corrupt("rowid lookup on a non-table b-tree".into())),
        }
    }
}

/// The rowid a value compares equal to (after the INTEGER affinity a rowid
/// comparison applies), or `None` when it equals no rowid.
fn rowid_value(v: Value) -> Option<i64> {
    match v {
        Value::Integer(i) => Some(i),
        Value::Real(r) => real_to_rowid(r),
        Value::Text(_) => match Affinity::Numeric.coerce(v) {
            Value::Integer(i) => Some(i),
            Value::Real(r) => real_to_rowid(r),
            _ => None,
        },
        _ => None,
    }
}

fn real_to_rowid(r: f64) -> Option<i64> {
    (crate::util::float::trunc(r) == r
        && (-9.223_372_036_854_776e18..9.223_372_036_854_776e18).contains(&r))
    .then_some(r as i64)
}

/// The numeric image of a range-bound value (`None`: not numeric — no bound).
fn numeric_bound(v: &Value) -> Option<f64> {
    match v {
        Value::Integer(i) => Some(*i as f64),
        Value::Real(r) if !r.is_nan() => Some(*r),
        Value::Text(_) => match Affinity::Numeric.coerce(v.clone()) {
            Value::Integer(i) => Some(i as f64),
            Value::Real(r) if !r.is_nan() => Some(r),
            _ => None,
        },
        _ => None,
    }
}

/// The first rowid a lower bound admits: `None` = unbounded (scan from the
/// start), `Some(None)` = no rowid can satisfy it, `Some(Some(r))` = start at
/// `r`. Conservative (a superset is fine: the term is rechecked).
fn rowid_lower(v: &Value, op: CmpOp) -> Option<Option<i64>> {
    if let Value::Integer(i) = v {
        return Some(match op {
            CmpOp::Gt => i.checked_add(1),
            _ => Some(*i),
        });
    }
    let f = numeric_bound(v)?;
    if f >= 9.223_372_036_854_776e18 {
        return Some(None);
    }
    if f < -9.223_372_036_854_776e18 {
        return None;
    }
    Some(Some(crate::util::float::floor(f) as i64))
}

/// The last rowid an upper bound admits, with the same conventions as
/// [`rowid_lower`].
fn rowid_upper(v: &Value, op: CmpOp) -> Option<Option<i64>> {
    if let Value::Integer(i) = v {
        return Some(match op {
            CmpOp::Lt => i.checked_sub(1),
            _ => Some(*i),
        });
    }
    let f = numeric_bound(v)?;
    if f < -9.223_372_036_854_776e18 {
        return Some(None);
    }
    if f >= 9.223_372_036_854_776e18 {
        return None;
    }
    Some(Some(crate::util::float::ceil(f) as i64))
}

/// A table row with its rowid.
type RowidRow = (i64, Vec<Value>);

/// One field of an undecoded record, borrowed from the record bytes.
enum Field<'b> {
    Null,
    Int(i64),
    Real(f64),
    Text(&'b [u8]),
    Blob(&'b [u8]),
}

/// A streaming reader over a record's fields (header serial types and body).
struct Fields<'b> {
    rec: &'b [u8],
    hp: usize,
    hdr_len: usize,
    body: usize,
}

impl<'b> Fields<'b> {
    /// `None` on a malformed header.
    fn new(rec: &'b [u8]) -> Option<Self> {
        let (hdr_len, hp) = crate::util::varint::decode(rec)?;
        let hdr_len = usize::try_from(hdr_len).ok()?;
        if hdr_len > rec.len() {
            return None;
        }
        Some(Fields {
            rec,
            hp,
            hdr_len,
            body: hdr_len,
        })
    }

    /// The next field: `None` past the last field, `Some(None)` when malformed.
    fn next_field(&mut self) -> Option<Option<Field<'b>>> {
        if self.hp >= self.hdr_len {
            return None;
        }
        Some(self.read())
    }

    fn read(&mut self) -> Option<Field<'b>> {
        let rec = self.rec;
        let (st, n) = crate::util::varint::decode(&rec[self.hp..self.hdr_len])?;
        self.hp += n;
        let len = match st {
            0 | 8 | 9 => 0,
            1 => 1,
            2 => 2,
            3 => 3,
            4 => 4,
            5 => 6,
            6 | 7 => 8,
            n if n >= 12 => usize::try_from((n - 12) / 2).ok()?,
            _ => return None,
        };
        let b = rec.get(self.body..self.body.checked_add(len)?)?;
        self.body += len;
        let int = |b: &[u8]| -> i64 {
            let mut v: i64 = if b[0] & 0x80 != 0 { -1 } else { 0 };
            for &x in b {
                v = (v << 8) | i64::from(x);
            }
            v
        };
        Some(match st {
            0 => Field::Null,
            1..=6 => Field::Int(int(b)),
            7 => Field::Real(f64::from_be_bytes(b.try_into().ok()?)),
            8 => Field::Int(0),
            9 => Field::Int(1),
            n if n % 2 == 0 => Field::Blob(b),
            _ => Field::Text(b),
        })
    }

    /// The last field of the record (an index entry's rowid).
    fn last(mut self) -> Option<Field<'b>> {
        let mut last = None;
        while let Some(f) = self.next_field() {
            last = Some(f?);
        }
        last
    }
}

/// `cmp_values_coll(key, field, coll)` without materializing the field.
fn cmp_field(key: &Value, f: &Field, coll: Collation) -> Ordering {
    let class = |v: &Value| match v {
        Value::Null => 0u8,
        Value::Integer(_) | Value::Real(_) => 1,
        Value::Text(_) => 2,
        Value::Blob(_) => 3,
    };
    match f {
        Field::Null => crate::value::cmp_values(key, &Value::Null),
        Field::Int(i) => crate::value::cmp_values(key, &Value::Integer(*i)),
        Field::Real(r) => crate::value::cmp_values(key, &Value::Real(*r)),
        // A text value compares through its `&str` view (invalid UTF-8 reads
        // as the empty string), exactly as `cmp_values_coll` does.
        Field::Text(b) => match key {
            Value::Text(k) => {
                crate::value::cmp_text(k.as_str(), core::str::from_utf8(b).unwrap_or(""), coll)
            }
            _ => class(key).cmp(&2),
        },
        Field::Blob(b) => match key {
            Value::Blob(k) => k.as_slice().cmp(b),
            _ => class(key).cmp(&3),
        },
    }
}

/// An in-order walk over the index entries between two key prefixes,
/// descending straight to the lower bound (`O(log n)` plus the entries
/// visited). Keys are compared against the raw record bytes; the callback
/// receives each admitted entry's record bytes.
struct IndexWalk<'a> {
    src: &'a dyn PageSource,
    enc: TextEncoding,
    usable: usize,
    lower: Option<(&'a [Value], bool)>,
    upper: Option<(&'a [Value], bool)>,
    colls: &'a [Collation],
    descs: &'a [bool],
}

impl IndexWalk<'_> {
    /// Compare `key` with the leading columns of the record `rec` in
    /// stored-key order.
    fn cmp(&self, key: &[Value], rec: &[u8]) -> Result<Ordering> {
        if self.enc == TextEncoding::Utf8
            && let Some(o) = self.cmp_raw(key, rec)
        {
            return Ok(o);
        }
        // UTF-16 text (or an odd record): compare decoded values.
        let vals = decode_record(rec, self.enc)?;
        Ok(self.cmp_values(key, &vals))
    }

    /// [`cmp`](Self::cmp) straight off the record bytes (`None`: malformed).
    fn cmp_raw(&self, key: &[Value], rec: &[u8]) -> Option<Ordering> {
        let mut fields = Fields::new(rec)?;
        for (i, k) in key.iter().enumerate() {
            let Some(f) = fields.next_field() else {
                break;
            };
            let c = self.colls.get(i).copied().unwrap_or_default();
            let mut o = cmp_field(k, &f?, c);
            if self.descs.get(i).copied().unwrap_or(false) {
                o = o.reverse();
            }
            if o != Ordering::Equal {
                return Some(o);
            }
        }
        Some(Ordering::Equal)
    }

    fn cmp_values(&self, key: &[Value], rec: &[Value]) -> Ordering {
        for (i, (k, r)) in key.iter().zip(rec.iter()).enumerate() {
            let c = self.colls.get(i).copied().unwrap_or_default();
            let mut o = cmp_values_coll(k, r, c);
            if self.descs.get(i).copied().unwrap_or(false) {
                o = o.reverse();
            }
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    }

    /// `rec` sorts strictly before the lower bound's first admissible entry.
    fn before_lower(&self, rec: &[u8]) -> Result<bool> {
        Ok(match self.lower {
            None => false,
            Some((k, inc)) => match self.cmp(k, rec)? {
                Ordering::Greater => true,
                Ordering::Equal => !inc,
                Ordering::Less => false,
            },
        })
    }

    /// `rec` sorts after every entry the upper bound admits.
    fn after_upper(&self, rec: &[u8]) -> Result<bool> {
        Ok(match self.upper {
            None => false,
            Some((k, inc)) => match self.cmp(k, rec)? {
                Ordering::Less => true,
                Ordering::Equal => !inc,
                Ordering::Greater => false,
            },
        })
    }

    /// Visit the entries of the subtree at `page_no` in order; `f` returns
    /// `false` to stop. Returns `false` once stopped (by `f` or the bound).
    fn walk(&self, page_no: u32, f: &mut dyn FnMut(&[u8]) -> Result<bool>) -> Result<bool> {
        let page = self.src.page(page_no)?;
        let bt = BtreePage::parse(page)?;
        // A cell's record bytes, borrowed from the page unless it overflows.
        let record = |i: usize| -> Result<Cow<'_, [u8]>> {
            let cell = bt.index_cell(i, self.usable)?;
            let p = &cell.payload;
            if p.overflow == 0 && p.local_len == p.total_len {
                return bt
                    .data()
                    .get(p.local_offset..p.local_offset + p.local_len)
                    .map(Cow::Borrowed)
                    .ok_or_else(|| Error::Corrupt("index cell past end of page".into()));
            }
            read_payload(self.src, bt.data(), p).map(Cow::Owned)
        };
        let n = bt.num_cells();
        // The first cell not before the lower bound (binary search: cells are
        // sorted).
        let (mut lo, mut hi) = (0usize, n);
        if self.lower.is_some() {
            while lo < hi {
                let mid = (lo + hi) / 2;
                if self.before_lower(&record(mid)?)? {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
        }
        let start = lo;
        match bt.page_type() {
            PageType::LeafIndex => {
                for i in start..n {
                    let rec = record(i)?;
                    if self.after_upper(&rec)? {
                        return Ok(false);
                    }
                    if !f(&rec)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            PageType::InteriorIndex => {
                // Entries before cell `start` but after cell `start-1` live in
                // the left child of `start`.
                if !self.walk(bt.child_pointer(start)?, f)? {
                    return Ok(false);
                }
                for k in start..n {
                    let rec = record(k)?;
                    if self.after_upper(&rec)? {
                        return Ok(false);
                    }
                    if !self.before_lower(&rec)? && !f(&rec)? {
                        return Ok(false);
                    }
                    if !self.walk(bt.child_pointer(k + 1)?, f)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Err(Error::Corrupt("index walk on a non-index b-tree".into())),
        }
    }
}
