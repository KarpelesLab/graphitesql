//! The interpreter's inner loop: the opcodes of a query's row loop.
//!
//! `sqlite3VdbeExec` is one function, and a C compiler keeps `pOp` in a
//! register across the whole `switch`. The Rust port's `match` over every
//! opcode is too big for that: the program counter lived in memory and the
//! loop paid for it on every instruction. [`VdbeExec::exec_hot`] runs the
//! opcodes that make up the row loops of queries (column reads, compares,
//! jumps, cursor steps, aggregate steps) in a small function of its own
//! that keeps the program counter in a local, and returns to the full
//! interpreter (`exec`) for every other opcode, which runs it and comes
//! back. Opcodes that call out (aggregate steps, functions, seeks) publish
//! the program counter first, as the full interpreter would have.

use super::*;

impl<'v> VdbeExec<'v> {
    /// Run opcodes from `self.pc` until one that the inner loop does not
    /// handle, which is left at `self.pc` for the caller; `Some` when the
    /// program produced a row.
    #[inline(never)]
    pub(super) fn exec_hot(
        &mut self,
        a_op: &'v [VdbeOp],
        env: &mut VdbeEnv,
    ) -> Result<Option<StepResult>> {
        let mut pc = self.pc as usize;
        // On an error the program counter is past the failing instruction,
        // as in the full interpreter.
        macro_rules! tri {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(e) => {
                        self.pc = pc as i32 + 1;
                        return Err(e);
                    }
                }
            };
        }
        // `OP_Eq` .. `OP_Ge`: jump when `r[P3] OP r[P1]`; `iCompare` is
        // set only when not jumping (as in vdbe.c's integer case).
        macro_rules! cmp_int {
            ($op:expr, $cmp:tt) => {{
                let op = $op;
                let (m1, m3) = (&self.a_mem[op.p1 as usize], &self.a_mem[op.p3 as usize]);
                let jump = if m1.flags & m3.flags & MEM_INT != 0 {
                    let (a, b) = (m3.i, m1.i);
                    if a $cmp b {
                        true
                    } else {
                        self.i_compare = (a > b) as i32 - (a < b) as i32;
                        false
                    }
                } else {
                    self.compare_op(op)
                };
                if jump {
                    pc = op.p2 as usize;
                    continue;
                }
            }};
        }
        // `pOp->nExec++`, when compiled with scan status.
        let scan = self.scan_base();
        while let Some(op) = a_op.get(pc) {
            cov_op!(op.opcode, op.p5, pc);
            if let Some((s, base)) = scan {
                s.hit(base + pc);
            }
            match op.opcode {
                OP_Goto | OP_Init => {
                    pc = op.p2 as usize;
                    continue;
                }
                OP_Variable => self.op_variable(op, env),
                OP_Integer => self.a_mem[op.p2 as usize].set_int(op.p1 as i64),
                OP_Null | OP_BeginSubrtn => {
                    let f = if op.p1 != 0 {
                        MEM_NULL | MEM_CLEARED
                    } else {
                        MEM_NULL
                    };
                    let mut i = op.p2;
                    loop {
                        self.a_mem[i as usize].flags = f;
                        i += 1;
                        if i > op.p3 {
                            break;
                        }
                    }
                }
                OP_SCopy => {
                    let (a, b) = two(&mut self.a_mem, op.p1 as usize, op.p2 as usize);
                    b.copy_from(a);
                }
                OP_Copy => {
                    for k in 0..=op.p3.max(0) as usize {
                        let (from, to) = (op.p1 as usize + k, op.p2 as usize + k);
                        let (a, b) = two(&mut self.a_mem, from, to);
                        b.copy_from(a);
                        if op.p5 & 0x0002 != 0 {
                            b.flags &= !MEM_SUBTYPE;
                        }
                    }
                }
                OP_IntCopy => {
                    let v = self.a_mem[op.p1 as usize].i;
                    self.a_mem[op.p2 as usize].set_int(v);
                }
                OP_Gosub => {
                    self.a_mem[op.p1 as usize].set_int(pc as i64);
                    pc = op.p2 as usize;
                    continue;
                }
                OP_Return => {
                    let m = &self.a_mem[op.p1 as usize];
                    if m.flags & MEM_INT != 0 {
                        pc = m.i as usize + 1;
                        continue;
                    }
                }
                OP_Yield => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    m.flags = MEM_INT;
                    let dest = m.i;
                    m.i = pc as i64;
                    pc = (dest as i32 + 1) as usize;
                    continue;
                }
                OP_Add | OP_Subtract => {
                    let (m1, m2) = (&self.a_mem[op.p1 as usize], &self.a_mem[op.p2 as usize]);
                    let v = if m1.flags & m2.flags & MEM_INT != 0 {
                        if op.opcode == OP_Add {
                            m2.i.checked_add(m1.i)
                        } else {
                            m2.i.checked_sub(m1.i)
                        }
                    } else {
                        None
                    };
                    match v {
                        Some(v) => {
                            let out = &mut self.a_mem[op.p3 as usize];
                            out.i = v;
                            mem_set_type_flag(out, MEM_INT);
                        }
                        None => {
                            if !self.arith_fast(op) {
                                self.arith(op);
                            }
                        }
                    }
                }
                OP_Multiply | OP_Divide => {
                    if !self.arith_fast(op) {
                        self.arith(op);
                    }
                }
                OP_Remainder => self.arith(op),
                // The integer case of OP_BitAnd / OP_BitOr; any other
                // operand goes to the full interpreter.
                OP_BitAnd | OP_BitOr
                    if self.a_mem[op.p1 as usize].flags
                        & self.a_mem[op.p2 as usize].flags
                        & MEM_INT
                        != 0 =>
                {
                    let (a, b) = (self.a_mem[op.p2 as usize].i, self.a_mem[op.p1 as usize].i);
                    let v = if op.opcode == OP_BitAnd { a & b } else { a | b };
                    self.a_mem[op.p3 as usize].set_int(v);
                }
                // The integer case of compare_op inline, one arm per opcode.
                OP_Eq => cmp_int!(op, ==),
                OP_Ne => cmp_int!(op, !=),
                OP_Lt => cmp_int!(op, <),
                OP_Le => cmp_int!(op, <=),
                OP_Gt => cmp_int!(op, >),
                OP_Ge => cmp_int!(op, >=),
                OP_If => {
                    if self.a_mem[op.p1 as usize].boolean_value(op.p3 != 0) {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_IfNot => {
                    if !self.a_mem[op.p1 as usize].boolean_value(op.p3 == 0) {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_IsNull => {
                    if self.a_mem[op.p1 as usize].flags & MEM_NULL != 0 {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_NotNull => {
                    if self.a_mem[op.p1 as usize].flags & MEM_NULL == 0 {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_ZeroOrNull => {
                    if self.a_mem[op.p1 as usize].flags & MEM_NULL != 0
                        || self.a_mem[op.p3 as usize].flags & MEM_NULL != 0
                    {
                        self.a_mem[op.p2 as usize].set_null();
                    } else {
                        self.a_mem[op.p2 as usize].set_int(0);
                    }
                }
                OP_DecrJumpZero => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    if m.i > i64::MIN {
                        m.i -= 1;
                    }
                    if m.i == 0 {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_IfPos => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    if m.i > 0 {
                        m.i -= op.p3 as i64;
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_Column => {
                    if !self.column_fast(op) {
                        tri!(self.column_other(op, env));
                    }
                }
                OP_Rowid => {
                    if self.is_vtab_cursor(op.p1) {
                        tri!(self.ool_op_rowid_vtab(op, env));
                    } else {
                        tri!(self.op_rowid(op, env));
                    }
                }
                // A virtual table's row loop.
                OP_VColumn => tri!(self.op_vcolumn(op, env)),
                OP_VNext => {
                    if tri!(self.op_vnext(op, env)) {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_VOpen => tri!(self.ool_op_vopen(op)),
                OP_VFilter => {
                    if tri!(self.ool_op_vfilter(op, env)) {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_SorterNext | OP_Next | OP_Prev => {
                    // The common case of OP_Next first: the next cell of
                    // the same leaf.
                    if op.opcode == OP_Next
                        && let Some(c) = self
                            .cursors
                            .get_mut(op.p1 as usize)
                            .and_then(|c| c.as_deref_mut())
                        && c.e_cur_type != CURTYPE_SORTER
                        && c.bt.next_in_leaf()
                    {
                        c.cache_status = CACHE_STALE;
                        c.null_row = false;
                        pc = op.p2 as usize;
                        continue;
                    }
                    if tri!(self.op_next(op, env)) {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_SeekRowid | OP_NotExists => {
                    if tri!(self.op_seek_rowid(op, env)) {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_DeferredSeek | OP_IdxRowid => tri!(self.op_idx_rowid(op, env)),
                OP_IdxLE | OP_IdxGT | OP_IdxLT | OP_IdxGE => {
                    if tri!(self.op_idx_compare(op, env)) {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_SeekLT | OP_SeekLE | OP_SeekGE | OP_SeekGT => {
                    // op_seek may skip the next instruction (via self.pc).
                    self.pc = pc as i32 + 1;
                    pc = if tri!(self.op_seek(op, env)) {
                        op.p2
                    } else {
                        self.pc
                    } as usize;
                    continue;
                }
                OP_ResultRow => {
                    self.cache_ctr = (self.cache_ctr + 2) | 1;
                    self.result = (op.p1 as usize, op.p2 as usize);
                    self.pc = pc as i32 + 1;
                    return Ok(Some(StepResult::Row));
                }
                OP_AggStep | OP_AggStep1 | OP_AggInverse => {
                    if !self.agg_step_fast(op) {
                        // The step reads the OP_CollSeq before it via self.pc.
                        self.pc = pc as i32 + 1;
                        tri!(self.op_agg_step(op, env));
                    }
                }
                OP_Function | OP_PureFunc => {
                    // (A body on the registers reads nothing else.)
                    if !self.function_native(op, env) {
                        // The function reads the OP_CollSeq before it via
                        // self.pc.
                        self.pc = pc as i32 + 1;
                        if !tri!(self.function_hot(op, env)) {
                            break;
                        }
                    }
                }
                OP_IsType => {
                    if tri!(self.op_is_type(op)) {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_AddImm => self.op_add_imm(op),
                OP_IfNotZero => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    if m.i != 0 {
                        if m.i > 0 {
                            m.i -= 1;
                        }
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_Once => {
                    let tag = self.s.once_tag();
                    if self.s.once[pc] == tag {
                        pc = op.p2 as usize;
                        continue;
                    }
                    self.s.once[pc] = tag;
                }
                OP_IfNoHope | OP_NoConflict | OP_NotFound | OP_Found => {
                    if tri!(self.op_found_hot(op, env)) {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_MakeRecord => self.op_make_record(op),
                // The writes of an INSERT / UPDATE / DELETE row loop, so
                // that each row does not leave the inner loop and come back.
                OP_Insert => tri!(self.op_insert(op, env)),
                OP_Delete => tri!(self.op_delete(op, env)),
                OP_IdxInsert => tri!(self.op_idx_insert(op, env)),
                OP_IdxDelete => tri!(self.op_idx_delete(op, env)),
                OP_NewRowid => tri!(self.op_new_rowid(op, env)),
                OP_RowData => tri!(self.op_row_data(op, env)),
                OP_Compare => {
                    tri!(self.op_compare(op, pc.checked_sub(1).and_then(|i| a_op.get(i))))
                }
                OP_Jump => {
                    pc = if self.i_compare < 0 {
                        op.p1
                    } else if self.i_compare == 0 {
                        op.p2
                    } else {
                        op.p3
                    } as usize;
                    continue;
                }
                OP_Stale => match self.cursors.get_mut(op.p1 as usize) {
                    Some(Some(c)) => c.cache_status = CACHE_STALE,
                    _ => {
                        // The full interpreter reports the missing cursor.
                        if let Some((s, base)) = scan {
                            s.unhit(base + pc);
                        }
                        break;
                    }
                },
                OP_Affinity => self.op_affinity(op),
                OP_SorterData => tri!(self.op_sorter_data(op)),
                OP_SorterInsert => tri!(self.op_sorter_insert(op)),
                OP_Sequence => tri!(self.op_sequence(op)),
                OP_CollSeq => {
                    if op.p1 != 0 {
                        self.a_mem[op.p1 as usize].set_int(0);
                    }
                }
                OP_RealAffinity => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    if m.flags & (MEM_INT | MEM_INTREAL) != 0 {
                        m.realify();
                    }
                }
                OP_ColumnsUsed | OP_SeekScan | OP_CursorHint | OP_Noop | OP_Explain
                | OP_Abortable | OP_ReleaseReg | OP_Trace => {}
                // The statement prologue and epilogue, so that a short
                // statement does not leave the inner loop for each.
                OP_Transaction => tri!(self.ool_op_transaction(op, env)),
                OP_OpenRead | OP_OpenWrite if op.p3 == 0 => tri!(self.op_open_btree(op, env)),
                OP_SoftNull => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    m.flags = (m.flags & !(MEM_UNDEFINED | MEM_AFFMASK)) | MEM_NULL;
                }
                OP_MustBeInt if self.a_mem[op.p1 as usize].flags & MEM_INT != 0 => {
                    mem_set_type_flag(&mut self.a_mem[op.p1 as usize], MEM_INT);
                }
                OP_String8 | OP_String => self.op_string(op),
                OP_Int64 => {
                    let v = ((op.p3 as i64) << 32) | (op.p1 as u32 as i64);
                    self.a_mem[op.p2 as usize].set_int(v);
                }
                OP_Real => {
                    let v = ((op.p3 as u64) << 32) | (op.p1 as u32 as u64);
                    let m = &mut self.a_mem[op.p2 as usize];
                    m.r = f64::from_bits(v);
                    m.flags = MEM_REAL;
                }
                OP_HaltIfNull if self.a_mem[op.p3 as usize].flags & MEM_NULL == 0 => {}
                OP_Concat => self.op_concat(op),
                OP_AggValue | OP_AggFinal => tri!(self.ool_op_agg_final(op, env)),
                OP_FinishSeek => tri!(self.op_finish_seek(op, env)),
                OP_NullRow => tri!(self.op_null_row(op)),
                OP_Close => self.op_close(op),
                OP_SeekEnd | OP_Last => {
                    if tri!(self.op_last(op, env)) {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_SorterSort | OP_Sort | OP_Rewind => {
                    if tri!(self.op_rewind(op, env)) {
                        pc = op.p2 as usize;
                        continue;
                    }
                }
                OP_Halt if self.halt_plain(op) => {
                    self.halted = true;
                    self.rc = 0;
                    self.error_action = op.p2 as u8;
                    self.pc = pc as i32 + 1;
                    return Ok(Some(StepResult::Done));
                }
                _ => {
                    // Run by the full interpreter, which counts it.
                    if let Some((s, base)) = scan {
                        s.unhit(base + pc);
                    }
                    break;
                }
            }
            pc += 1;
        }
        self.pc = pc as i32;
        Ok(None)
    }

    /// `OP_Add` / `OP_Subtract` / `OP_Multiply` / `OP_Divide` of two
    /// integers that does not overflow (nor divide), or of two numbers
    /// at least one of which is a REAL (`fp_math` in vdbe.c), whose result
    /// is not a NaN. `false`, with nothing done, for every other case,
    /// which [`arith`](Self::arith) handles.
    #[inline(always)]
    fn arith_fast(&mut self, op: &VdbeOp) -> bool {
        let (Some(m1), Some(m2)) = (
            self.a_mem.get(op.p1 as usize),
            self.a_mem.get(op.p2 as usize),
        ) else {
            return false;
        };
        let (f1, f2) = (m1.flags, m2.flags);
        if f1 & f2 & MEM_INT != 0 {
            let (a, b) = (m1.i, m2.i);
            let v = match op.opcode {
                OP_Add => b.checked_add(a),
                OP_Subtract => b.checked_sub(a),
                OP_Multiply => b.checked_mul(a),
                _ => None,
            };
            let Some(v) = v else {
                return false;
            };
            let out = &mut self.a_mem[op.p3 as usize];
            out.i = v;
            mem_set_type_flag(out, MEM_INT);
            return true;
        }
        if (f1 | f2) & (MEM_NULL | MEM_STR | MEM_BLOB | MEM_INTREAL) != 0
            || f1 & (MEM_INT | MEM_REAL) == 0
            || f2 & (MEM_INT | MEM_REAL) == 0
        {
            return false;
        }
        let a = if f1 & MEM_REAL != 0 {
            m1.r
        } else {
            m1.i as f64
        };
        let b = if f2 & MEM_REAL != 0 {
            m2.r
        } else {
            m2.i as f64
        };
        let r = match op.opcode {
            OP_Add => b + a,
            OP_Subtract => b - a,
            OP_Multiply => b * a,
            _ if a != 0.0 => b / a,
            _ => return false,
        };
        if r.is_nan() {
            return false;
        }
        let out = &mut self.a_mem[op.p3 as usize];
        out.r = r;
        mem_set_type_flag(out, MEM_REAL);
        true
    }

    /// `OP_Column` on a b-tree cursor positioned on a row whose record is
    /// on its page, in a UTF-8 database: what [`op_column`](Self::op_column)
    /// does, with only the checks this case needs. Returns `false`, having
    /// changed nothing that `op_column` would not redo, for every other
    /// case (a NULL row, a deferred seek, a moved cursor, overflow pages,
    /// varint headers past a column's first byte, a column past the end of
    /// the record, a malformed record), which
    /// [`column_other`](Self::column_other) then handles.
    #[inline(always)]
    fn column_fast(&mut self, op: &VdbeOp) -> bool {
        self.column_at(op.p1 as usize, op.p2 as usize, op.p3 as usize, Some(&op.p4))
    }

    /// `OP_Column` on a pseudo cursor (`OP_OpenPseudo`: a sorter's output
    /// row, or the current row of a recursive CTE) whose record is the
    /// bytes of its register, read in place there (`aRow = pReg->z`) with
    /// a one-byte header size, one-byte serial types as far as `p2`, in a
    /// UTF-8 database. As in vdbe.c, the parsed header is kept while the
    /// cursor's `cacheStatus` is current (`OP_Stale`, `OP_SorterData` and
    /// `OP_ResultRow` end it); a register whose length changed since is
    /// parsed again by [`op_column`](Self::op_column). `false`, with
    /// nothing changed that `op_column` would not redo, for every other
    /// case.
    #[inline(always)]
    fn column_pseudo(&mut self, op: &VdbeOp) -> bool {
        let (p2, p3) = (op.p2 as usize, op.p3 as usize);
        let Some(Some(c)) = self.cursors.get_mut(op.p1 as usize) else {
            return false;
        };
        let c = &mut **c;
        let reg_ix = c.seek_result as usize;
        if c.e_cur_type != CURTYPE_PSEUDO || c.seek_result <= 0 || reg_ix == p3 {
            return false;
        }
        let a_mem = &mut self.a_mem[..];
        if reg_ix >= a_mem.len() || p3 >= a_mem.len() {
            return false;
        }
        let (reg, dest) = two(a_mem, reg_ix, p3);
        if reg.flags & MEM_ZERO != 0 {
            return false;
        }
        let row = &reg.z[..];
        if c.cache_status != self.cache_ctr {
            let Some(&b) = row.first() else {
                return false;
            };
            if b >= 0x80 || b as usize > row.len() || !c.null_row {
                return false;
            }
            let Some(off0) = c.a_offset.first_mut() else {
                return false;
            };
            *off0 = b as u32;
            c.payload_size = row.len() as u32;
            c.i_hdr_offset = 1;
            c.n_hdr_parsed = 0;
            c.col_memo.0 = usize::MAX;
            c.cache_status = self.cache_ctr;
        } else if row.len() != c.payload_size as usize {
            return false;
        }
        decode_cached_column(c, Some(row), dest, self.p.enc, p2, Some(&op.p4))
    }

    /// `OP_Column` when [`column_fast`](Self::column_fast) declined: a
    /// pseudo cursor ([`column_pseudo`](Self::column_pseudo)), a cursor
    /// with a deferred seek (`OP_DeferredSeek`: the column is read from the index
    /// cursor when the index has it, else the seek is finished first), a
    /// cursor that a write through another one saved (restored first), or
    /// anything else ([`op_column`](Self::op_column)).
    #[inline(never)]
    fn column_other(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let (ci, p2, p3) = (op.p1 as usize, op.p2 as usize, op.p3 as usize);
        let cache_ctr = self.cache_ctr;
        if self
            .cursors
            .get(ci)
            .is_some_and(|c| c.as_ref().is_some_and(|c| c.e_cur_type == CURTYPE_PSEUDO))
            && self.column_pseudo(op)
        {
            return Ok(());
        }
        if let Some(Some(c)) = self.cursors.get_mut(ci) {
            let c = &mut **c;
            if c.e_cur_type == CURTYPE_BTREE
                && c.cache_status != cache_ctr
                && !c.null_row
                && c.deferred_moveto
            {
                if let Some(&m) = c.a_alt_map.get(p2)
                    && m > 0
                {
                    if let Some(alt) = c.alt_cursor
                        && self.column_at(alt, m as usize - 1, p3, None)
                    {
                        return Ok(());
                    }
                } else {
                    finish_moveto(c, env)?;
                    if self.column_at(ci, p2, p3, Some(&op.p4)) {
                        return Ok(());
                    }
                }
            } else if c.e_cur_type == CURTYPE_BTREE
                && c.cache_status != cache_ctr
                && !c.null_row
                && c.bt.has_moved()
            {
                // A cursor saved by a write through another one
                // (`sqlite3VdbeHandleMovedCursor`, then the column again).
                handle_moved(c, env)?;
                if self.column_at(ci, p2, p3, Some(&op.p4)) {
                    return Ok(());
                }
            }
        }
        self.op_column(op, env)
    }

    /// [`column_fast`](Self::column_fast) of column `p2` of b-tree cursor
    /// `ci` into register `p3`.
    #[inline(always)]
    fn column_at(&mut self, ci: usize, p2: usize, p3: usize, p4: Option<&P4>) -> bool {
        let (Some(Some(c)), Some(dest)) = (self.cursors.get_mut(ci), self.a_mem.get_mut(p3)) else {
            return false;
        };
        column_btree(c, self.cache_ctr, dest, p2, self.p.enc, p4)
    }

    /// `OP_IfNoHope` / `OP_NoConflict` / `OP_NotFound` / `OP_Found`:
    /// returns whether to jump.
    #[inline(never)]
    fn op_found_hot(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        if op.opcode == OP_IfNoHope && cur!(self.cursors, op.p1).seek_hit as i32 >= p4_int(&op.p4) {
            return Ok(false);
        }
        self.op_found(op, env)
    }

    /// `OP_Sequence`.
    #[inline(never)]
    pub(super) fn op_sequence(&mut self, op: &VdbeOp) -> Result<()> {
        let c = cur!(self.cursors, op.p1);
        let v = c.seq_count;
        c.seq_count += 1;
        self.a_mem[op.p2 as usize].set_int(v);
        Ok(())
    }

    /// `OP_AddImm`.
    #[inline(never)]
    fn op_add_imm(&mut self, op: &VdbeOp) {
        let m = &mut self.a_mem[op.p1 as usize];
        m.integerify();
        m.i = m.i.wrapping_add(op.p2 as i64);
    }

    /// `OP_Function` / `OP_PureFunc` of a built-in scalar function or of
    /// ANALYZE's `stat_*` functions; `false` (nothing done) for the other
    /// internal functions, which the full interpreter runs.
    #[inline(never)]
    fn function_hot(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        if special_func(op) {
            let Some(func) = super::super::exec_analyze::stat_call(op) else {
                return Ok(false);
            };
            self.op_stat_call(op, func)?;
        } else if let P4::FuncCtx(def, call) = &op.p4
            && match super::super::exec_func::call_kind(def.fid) {
                super::super::exec_func::CallKind::Plain
                    if super::super::exec_func::plain_call(op, def, call.argc, self.p.enc) =>
                {
                    self.function_plain(op, env)?;
                    true
                }
                _ => false,
            }
        {
        } else {
            self.ool_op_function_general(op, env)?;
            if self.p.enc > SQLITE_UTF8 {
                self.a_mem[op.p3 as usize].text_round_trip(self.p.enc);
            }
        }
        Ok(true)
    }

    /// `OP_Affinity`.
    #[inline(never)]
    pub(super) fn op_affinity(&mut self, op: &VdbeOp) {
        let aff = p4_bytes(&op.p4).unwrap_or(b"");
        for (r, &a) in (op.p1 as usize..).zip(aff.iter()) {
            if a == 0 {
                break;
            }
            let m = &mut self.a_mem[r];
            m.apply_affinity(a);
            if a == SQLITE_AFF_REAL && m.flags & MEM_INT != 0 {
                // P5: an integer that fits in 6 bytes may stay an IntReal;
                // otherwise it becomes a true REAL.
                if op.p5 != 0 && (-140737488355328..=140737488355327).contains(&m.i) {
                    m.flags |= MEM_INTREAL;
                    m.flags &= !MEM_INT;
                } else {
                    m.r = m.i as f64;
                    m.flags |= MEM_REAL;
                    m.flags &= !(MEM_INT | MEM_STR);
                }
            }
        }
    }

    /// `OP_IsType`: returns whether to jump.
    #[inline(never)]
    pub(super) fn op_is_type(&mut self, op: &VdbeOp) -> Result<bool> {
        let type_mask: u16 = if op.p1 >= 0 {
            let c = cur!(self.cursors, op.p1);
            if (op.p3 as u32) < c.n_hdr_parsed as u32 {
                let t = c.a_type[op.p3 as usize];
                if t >= 12 {
                    if t & 1 != 0 { 0x04 } else { 0x08 }
                } else {
                    const MASK: [u16; 12] = [
                        0x10, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x2, 0x01, 0x01, 0x10, 0x10,
                    ];
                    MASK[t as usize]
                }
            } else {
                1 << (p4_int(&op.p4) - 1)
            }
        } else {
            1 << (self.a_mem[op.p3 as usize].value_type() - 1)
        };
        Ok(type_mask & op.p5 != 0)
    }

    /// `OP_MakeRecord`.
    #[inline(never)]
    pub(super) fn op_make_record(&mut self, op: &VdbeOp) {
        let (p1, n) = (op.p1 as usize, op.p2 as usize);
        if let Some(aff) = p4_bytes(&op.p4) {
            for (k, &a) in aff.iter().enumerate() {
                if a == 0 || k >= n {
                    break;
                }
                let m = &mut self.a_mem[p1 + k];
                // `applyAffinity` is a no-op on an integer given a numeric
                // affinity, and on a value without a number given TEXT.
                let noop = if a >= SQLITE_AFF_NUMERIC {
                    m.flags & MEM_INT != 0
                } else {
                    a != SQLITE_AFF_TEXT || m.flags & (MEM_REAL | MEM_INT | MEM_INTREAL) == 0
                };
                if !noop {
                    m.apply_affinity(a);
                }
                if a == SQLITE_AFF_REAL && m.flags & MEM_INT != 0 {
                    m.flags |= MEM_INTREAL;
                    m.flags &= !MEM_INT;
                }
            }
        }
        if self.p.enc > SQLITE_UTF8 {
            make_record_enc(
                &mut self.a_mem[p1..p1 + n],
                self.p.enc,
                self.min_write_file_format,
                &mut self.s.st_buf,
                &mut self.s.rec_buf,
            );
        } else {
            make_record(
                &mut self.a_mem[p1..p1 + n],
                self.min_write_file_format,
                &mut self.s.st_buf,
                &mut self.s.rec_buf,
            );
        }
        let out = &mut self.a_mem[op.p3 as usize];
        core::mem::swap(&mut out.z, &mut self.s.rec_buf);
        out.flags = MEM_BLOB;
    }

    /// `OP_SorterData`.
    #[inline(never)]
    pub(super) fn op_sorter_data(&mut self, op: &VdbeOp) -> Result<()> {
        let c = cur!(self.cursors, op.p1);
        let s = c.sorter.as_ref().ok_or_else(corrupt)?;
        let rec = s.get(s.pos).ok_or_else(corrupt)?;
        let out = &mut self.a_mem[op.p2 as usize];
        out.set_blob(rec);
        if let Some(Some(pc3)) = self.cursors.get_mut(op.p3 as usize) {
            pc3.cache_status = CACHE_STALE;
        }
        Ok(())
    }

    /// `OP_SorterInsert`.
    #[inline(never)]
    pub(super) fn op_sorter_insert(&mut self, op: &VdbeOp) -> Result<()> {
        let m = &mut self.a_mem[op.p2 as usize];
        m.expand_blob();
        let c = cur!(self.cursors, op.p1);
        c.sorter.as_mut().ok_or_else(corrupt)?.push(&m.z);
        Ok(())
    }

    /// `OP_Next` / `OP_Prev` / `OP_SorterNext`: returns whether to jump.
    #[inline]
    pub(super) fn op_next(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        let c = cur!(self.cursors, op.p1);
        let ok = if c.e_cur_type == CURTYPE_SORTER {
            let s = c.sorter.as_mut().ok_or_else(corrupt)?;
            s.pos += 1;
            s.pos < s.len()
        } else if op.opcode == OP_Next && c.bt.next_in_leaf() {
            true
        } else {
            let_pg!(pg, c, env);
            if op.opcode == OP_Prev {
                c.bt.previous(pg)?
            } else {
                c.bt.next(pg)?
            }
        };
        c.cache_status = CACHE_STALE;
        c.null_row = !ok;
        Ok(ok)
    }

    /// `OP_Rowid` on a b-tree, pseudo or sorter cursor.
    #[inline]
    pub(super) fn op_rowid(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let c = cur!(self.cursors, op.p1);
        let v = if c.null_row {
            None
        } else if c.deferred_moveto {
            Some(c.moveto_target)
        } else {
            cursor_restore(c, env)?;
            if c.null_row {
                None
            } else {
                Some(c.bt.integer_key()?)
            }
        };
        match v {
            Some(v) => self.a_mem[op.p2 as usize].set_int(v),
            None => self.a_mem[op.p2 as usize].set_null(),
        }
        Ok(())
    }

    /// `OP_SeekRowid` / `OP_NotExists`: returns whether to jump.
    #[inline]
    pub(super) fn op_seek_rowid(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        let m = &self.a_mem[op.p3 as usize];
        let key = if op.opcode == OP_SeekRowid && m.flags & (MEM_INT | MEM_INTREAL) == 0 {
            // 3.55: a text is given numeric affinity; an integral real
            // (including -0.0) is the key as is.
            let mut x = m.clone();
            if x.flags & (MEM_STR | MEM_INT | MEM_REAL | MEM_INTREAL) == MEM_STR {
                x.apply_numeric_affinity(true);
            }
            if x.flags & MEM_INT != 0 {
                x.i
            } else {
                let r = x.r;
                if x.flags & MEM_REAL == 0
                    || r < -9223372036854775808.0
                    || r > 9223372036854774784.0
                    || crate::vm::vdbe::mem::sqlite3_real_to_i64(r) as f64 != r
                {
                    return Ok(true);
                }
                crate::vm::vdbe::mem::sqlite3_real_to_i64(r)
            }
        } else {
            m.i
        };
        let c = cur!(self.cursors, op.p1);
        let_pg!(pg, c, env);
        let res = c.bt.table_moveto(pg, key, false)?;
        c.moveto_target = key;
        c.null_row = false;
        c.cache_status = CACHE_STALE;
        c.deferred_moveto = false;
        c.seek_result = res;
        if res != 0 {
            if op.p2 == 0 {
                return Err(corrupt());
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// `OP_DeferredSeek` / `OP_IdxRowid`.
    #[inline]
    pub(super) fn op_idx_rowid(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let c = cur!(self.cursors, op.p1);
        cursor_restore(c, env)?;
        if !c.null_row {
            // The record on the page (the common case) read in place.
            let local = c.bt.cur_entry().and_then(|(p, ix)| {
                let pl = p.local_payload(ix, c.bt.usable())?;
                p.data()
                    .get(pl.local_offset..pl.local_offset + pl.local_len)
            });
            let rowid = match local {
                Some(rec) => match idx_rowid(rec) {
                    Some(v) => v,
                    None => return sqlite3_vdbe_idx_rowid(rec).map(|_| ()),
                },
                None => {
                    let_pg!(pg, c, env);
                    c.bt.with_payload(pg, &mut self.s.rec_buf, sqlite3_vdbe_idx_rowid)??
                }
            };
            if op.opcode == OP_DeferredSeek {
                let t = cur!(self.cursors, op.p3);
                t.null_row = false;
                t.moveto_target = rowid;
                t.deferred_moveto = true;
                t.cache_status = CACHE_STALE;
                // aAltMap points at P4 in C: copy it only when it is not
                // already this instruction's.
                let src = match &op.p4 {
                    P4::IntArray(a) => (a.as_ptr() as usize, a.len()),
                    _ => (0, 0),
                };
                if t.alt_cursor != Some(op.p1 as usize) || t.alt_map_src != src {
                    t.a_alt_map.clear();
                    if let P4::IntArray(a) = &op.p4 {
                        t.a_alt_map.extend_from_slice(a);
                    }
                    t.alt_cursor = Some(op.p1 as usize);
                    t.alt_map_src = src;
                }
            } else {
                self.a_mem[op.p2 as usize].set_int(rowid);
            }
        } else {
            self.a_mem[op.p2 as usize].set_null();
        }
        Ok(())
    }

    /// `OP_IdxLE` / `OP_IdxGT` / `OP_IdxLT` / `OP_IdxGE`: returns whether to
    /// jump.
    #[inline]
    pub(super) fn op_idx_compare(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        let c = cur!(self.cursors, op.p1);
        cursor_restore(c, env)?;
        let ki = c.key_info.as_deref().ok_or_else(corrupt)?;
        let n = p4_int(&op.p4) as u16;
        let p3 = op.p3 as usize;
        let default_rc = if op.opcode < OP_IdxLT { -1 } else { 0 };
        let a_mem = &self.a_mem;
        // The record on the page (the common case) compared in place.
        let local = c.bt.cur_entry().and_then(|(p, ix)| {
            let pl = p.local_payload(ix, c.bt.usable())?;
            p.data()
                .get(pl.local_offset..pl.local_offset + pl.local_len)
        });
        let res = match local {
            Some(rec) if !rec.is_empty() => {
                let mut r = UnpackedRecord::new(ki, &a_mem[p3..], n, default_rc);
                Some(sqlite3_vdbe_record_compare(rec, &mut r))
            }
            Some(_) => None,
            None => {
                let_pg!(pg, c, env);
                c.bt.with_payload(pg, &mut self.s.rec_buf, |buf| {
                    if buf.is_empty() {
                        return None;
                    }
                    let mut r = UnpackedRecord::new(ki, &a_mem[p3..], n, default_rc);
                    Some(sqlite3_vdbe_record_compare(buf, &mut r))
                })?
            }
        };
        let mut res = res.ok_or_else(corrupt)?;
        if (op.opcode & 1) == (OP_IdxLT & 1) {
            res = -res;
        } else {
            res += 1;
        }
        Ok(res > 0)
    }
}

/// `OP_Column` of column `p2` of b-tree cursor `c` into `dest`, for a row
/// whose record lies wholly on its page, with a one-byte header size and
/// one-byte serial types as far as `p2`, in a UTF-8 database. `false`,
/// having changed nothing that `op_column` would not redo, otherwise.
#[inline(always)]
fn column_btree(
    c: &mut VdbeCursor,
    cache_ctr: u32,
    dest: &mut Mem,
    p2: usize,
    enc: u8,
    p4: Option<&P4>,
) -> bool {
    if c.e_cur_type != CURTYPE_BTREE || c.bt.e_state != CURSOR_VALID {
        return false;
    }
    if c.cache_status != cache_ctr {
        if c.null_row || c.deferred_moveto {
            return false;
        }
        let Some((page, ix)) = c.bt.cur_entry() else {
            return false;
        };
        // `None` for a cell with overflow pages (or a malformed one);
        // otherwise the payload lies within the page.
        let Some(pl) = page.local_payload(ix, c.bt.usable()) else {
            return false;
        };
        let hdr = match page.data().get(pl.local_offset) {
            Some(&b) if b < 0x80 => b as u32,
            _ => return false,
        };
        let Some(off0) = c.a_offset.first_mut() else {
            return false;
        };
        if hdr as usize > pl.local_len {
            return false;
        }
        *off0 = hdr;
        if !c.row.page.as_ref().is_some_and(|p| p.same_page(page)) {
            c.row.page = Some(page.clone());
        }
        c.row.start = pl.local_offset;
        c.row.len = pl.local_len;
        c.payload_size = pl.local_len as u32;
        c.i_hdr_offset = 1;
        c.n_hdr_parsed = 0;
        c.cache_status = cache_ctr;
        c.col_memo.0 = usize::MAX;
        return decode_cached_column(c, None, dest, enc, p2, p4);
    }
    // A row already read from: an integer column read again (an outer
    // loop's row in an inner loop) is remembered.
    if c.col_memo.0 == p2 {
        dest.set_int(c.col_memo.1);
        return true;
    }
    if !decode_cached_column(c, None, dest, enc, p2, p4) {
        return false;
    }
    if dest.flags == MEM_INT {
        c.col_memo = (p2, dest.i);
    }
    true
}

/// Column `p2` of the record `c` has cached (`cacheStatus` current) into
/// `dest`: the header parsed as far as `p2` (all of whose serial types
/// are single bytes) and the value decoded, in a UTF-8 database. The
/// record is `pseudo_row` (a pseudo cursor's register) when given, else
/// the cursor's cached row. `false`, with nothing changed that
/// `op_column` would not redo, for any other case.
#[inline(always)]
fn decode_cached_column(
    c: &mut VdbeCursor,
    pseudo_row: Option<&[u8]>,
    dest: &mut Mem,
    enc: u8,
    p2: usize,
    p4: Option<&P4>,
) -> bool {
    let row = match pseudo_row {
        Some(r) => r,
        None => c.row.row(),
    };
    // Column p2's serial type and offset: from the header parse below when
    // it reaches p2 (keeping them in registers), else from aType/aOffset.
    let (t, off);
    if (c.n_hdr_parsed as usize) <= p2 {
        let i0 = c.n_hdr_parsed as usize;
        let z0 = c.i_hdr_offset as usize;
        let Some(&end_hdr) = c.a_offset.first() else {
            return false;
        };
        let end_hdr = end_hdr as usize;
        // The whole header parsed already: a column the record does not
        // have (added by ALTER TABLE ADD COLUMN) is P4's default.
        if z0 == end_hdr
            && let Some(p4) = p4
            && c.a_offset.get(i0) == Some(&c.payload_size)
        {
            column_default(dest, p4);
            return true;
        }
        let (Some(hdr), Some(a_type), Some(a_off)) = (
            row.get(z0..end_hdr),
            c.a_type.get_mut(i0..=p2),
            c.a_offset.get_mut(i0..p2 + 2),
        ) else {
            return false;
        };
        let Some((first, rest)) = a_off.split_first_mut() else {
            return false;
        };
        let mut offset = *first;
        let mut n = 0usize;
        let mut last = (0u32, 0u32);
        for ((&b, ty), o) in hdr.iter().zip(a_type.iter_mut()).zip(rest.iter_mut()) {
            if b >= 0x80 {
                return false;
            }
            last = (b as u32, offset);
            offset += SMALL_SERIAL_LEN[b as usize] as u32;
            *ty = b as u32;
            *o = offset;
            n += 1;
        }
        let psz = c.payload_size;
        // Stopped short of p2 (a column past the end of the record), or a
        // header that ends here but does not describe the whole record.
        if n == 0 || offset > psz || (n == hdr.len() && offset != psz) {
            return false;
        }
        c.n_hdr_parsed = (i0 + n) as u16;
        c.i_hdr_offset = (z0 + n) as u32;
        if n <= p2 - i0 {
            // The header ended before column p2.
            return match p4 {
                Some(p4) => {
                    column_default(dest, p4);
                    true
                }
                None => false,
            };
        }
        (t, off) = last;
    } else {
        let (Some(&ty), Some(&o)) = (c.a_type.get(p2), c.a_offset.get(p2)) else {
            return false;
        };
        (t, off) = (ty, o);
    }
    let off = off as usize;
    if t < 12 {
        let len = SMALL_SERIAL_LEN[t as usize] as usize;
        let Some(b) = row.get(off..off + len) else {
            return false;
        };
        match t {
            1..=6 => dest.set_int(decode_int(t, b)),
            0 | 11 => dest.set_null(),
            8 | 9 => dest.set_int(t as i64 - 8),
            7 => serial_get(b, t, dest),
            _ => return false,
        }
    } else {
        if enc > SQLITE_UTF8 {
            return false;
        }
        let len = ((t - 12) / 2) as usize;
        let Some(b) = row.get(off..off + len) else {
            return false;
        };
        if t & 1 == 1 {
            dest.set_str(b);
        } else {
            dest.set_blob(b);
        }
    }
    true
}

/// `OP_Column` of a column past the end of the record: P4's default value
/// (`P4_MEM`) or NULL.
#[inline(never)]
fn column_default(dest: &mut Mem, p4: &P4) {
    match p4 {
        P4::Mem(m) => dest.copy_from(m),
        _ => dest.set_null(),
    }
}

/// `a == b`, with the short records of a pseudo cursor (a few columns)
/// compared inline rather than by a `memcmp` call.
#[inline(always)]
pub(crate) fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    let n = a.len();
    if n != b.len() {
        return false;
    }
    if n > 16 {
        return a == b;
    }
    if n >= 8 {
        let (Some(a0), Some(b0), Some(a1), Some(b1)) = (
            a.first_chunk::<8>(),
            b.first_chunk::<8>(),
            a.last_chunk::<8>(),
            b.last_chunk::<8>(),
        ) else {
            return a == b;
        };
        return u64::from_ne_bytes(*a0) == u64::from_ne_bytes(*b0)
            && u64::from_ne_bytes(*a1) == u64::from_ne_bytes(*b1);
    }
    if n >= 4 {
        let (Some(a0), Some(b0), Some(a1), Some(b1)) = (
            a.first_chunk::<4>(),
            b.first_chunk::<4>(),
            a.last_chunk::<4>(),
            b.last_chunk::<4>(),
        ) else {
            return a == b;
        };
        return u32::from_ne_bytes(*a0) == u32::from_ne_bytes(*b0)
            && u32::from_ne_bytes(*a1) == u32::from_ne_bytes(*b1);
    }
    let mut d = 0u8;
    for k in 0..n {
        d |= a[k] ^ b[k];
    }
    d == 0
}
