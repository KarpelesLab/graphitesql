//! Program construction and listing — the vdbeaux.c half that the code
//! generator and `EXPLAIN` use.
//!
//! * builder: `sqlite3VdbeAddOp0..4`, `sqlite3VdbeAddOp4Int`,
//!   `sqlite3VdbeChangeP*`, `sqlite3VdbeJumpHere`, `sqlite3VdbeComment`, …
//! * labels: `sqlite3VdbeMakeLabel` / `sqlite3VdbeResolveLabel` /
//!   `resolveP2Values` (labels are negative numbers, resolved once);
//! * listing: `sqlite3VdbeList` rows with `sqlite3VdbeDisplayP4` and
//!   `sqlite3VdbeDisplayComment` (SQLITE_ENABLE_EXPLAIN_COMMENTS) rendering.

use super::{FuncCall, P4, Vdbe, VdbeOp};
use crate::vm::opcodes::*;
use crate::vm::schema::KEYINFO_ORDER_BIGNULL;
use crate::vm::schema::KEYINFO_ORDER_DESC;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Label bookkeeping (`Parse.nLabel` / `Parse.aLabel`).
///
/// Kept beside the op array so `resolveP2Values` can run without the `Parse`.
#[derive(Debug, Clone, Default)]
pub struct Labels {
    /// `-nLabel`: number of labels issued.
    pub n_label: i32,
    /// `aLabel[]`: resolved address of each label (`-1` until resolved).
    pub a_label: Vec<i32>,
}

impl Labels {
    /// `sqlite3VdbeMakeLabel`: a new unresolved label (a negative number).
    pub fn make_label(&mut self) -> i32 {
        self.n_label += 1;
        self.a_label.push(-1);
        -self.n_label
    }

    /// `sqlite3VdbeResolveLabel`: label `x` resolves to `addr` (the address of
    /// the next instruction to be coded).
    pub fn resolve_label(&mut self, x: i32, addr: i32) {
        let j = !x; // ADDR(x)
        debug_assert!(j >= 0 && (j as usize) < self.a_label.len());
        self.a_label[j as usize] = addr;
    }
}

impl Vdbe {
    /// `sqlite3VdbeAddOp3`.
    pub fn add_op3(&mut self, op: u8, p1: i32, p2: i32, p3: i32) -> i32 {
        let i = self.a_op.len() as i32;
        self.a_op.push(VdbeOp {
            opcode: op,
            p5: 0,
            p1,
            p2,
            p3,
            p4: P4::NotUsed,
            comment: None,
        });
        i
    }
    /// `sqlite3VdbeAddOp0`.
    pub fn add_op0(&mut self, op: u8) -> i32 {
        self.add_op3(op, 0, 0, 0)
    }
    /// `sqlite3VdbeAddOp1`.
    pub fn add_op1(&mut self, op: u8, p1: i32) -> i32 {
        self.add_op3(op, p1, 0, 0)
    }
    /// `sqlite3VdbeAddOp2`.
    pub fn add_op2(&mut self, op: u8, p1: i32, p2: i32) -> i32 {
        self.add_op3(op, p1, p2, 0)
    }
    /// `sqlite3VdbeAddOp4`: add an op with a P4 operand.
    pub fn add_op4(&mut self, op: u8, p1: i32, p2: i32, p3: i32, p4: P4) -> i32 {
        let addr = self.add_op3(op, p1, p2, p3);
        self.a_op[addr as usize].p4 = p4;
        addr
    }
    /// `sqlite3VdbeAddOp4Int`.
    pub fn add_op4_int(&mut self, op: u8, p1: i32, p2: i32, p3: i32, p4: i32) -> i32 {
        self.add_op4(op, p1, p2, p3, P4::Int32(p4))
    }
    /// `sqlite3VdbeAddOp4` with a `P4_DYNAMIC`/`P4_TRANSIENT` string.
    pub fn add_op4_str(&mut self, op: u8, p1: i32, p2: i32, p3: i32, z: &str) -> i32 {
        self.add_op4(op, p1, p2, p3, P4::Dynamic(z.as_bytes().to_vec()))
    }
    /// `sqlite3VdbeAddInt64`: `OP_Int64` with the value split over p1/p3.
    pub fn add_int64(&mut self, i_dest: i32, i_val: i64) -> i32 {
        self.add_op3(OP_Int64, i_val as i32, i_dest, (i_val >> 32) as i32)
    }
    /// `sqlite3VdbeAddDouble`: `OP_Real` with the bits split over p1/p3.
    pub fn add_double(&mut self, i_dest: i32, r_val: f64) -> i32 {
        let i_val = r_val.to_bits() as i64;
        self.add_op3(OP_Real, i_val as i32, i_dest, (i_val >> 32) as i32)
    }
    /// `sqlite3VdbeGoto`.
    pub fn goto(&mut self, i_dest: i32) -> i32 {
        self.add_op3(OP_Goto, 0, i_dest, 0)
    }
    /// `sqlite3VdbeLoadString`.
    pub fn load_string(&mut self, i_dest: i32, z: &str) -> i32 {
        self.add_op4_str(OP_String8, 0, i_dest, 0, z)
    }
    /// `sqlite3VdbeCurrentAddr`.
    pub fn current_addr(&self) -> i32 {
        self.a_op.len() as i32
    }
    /// `sqlite3VdbeGetOp` (`addr < 0` means the last op).
    pub fn get_op(&mut self, addr: i32) -> &mut VdbeOp {
        let a = if addr < 0 {
            self.a_op.len() - 1
        } else {
            addr as usize
        };
        &mut self.a_op[a]
    }
    /// `sqlite3VdbeGetLastOp`.
    pub fn get_last_op(&mut self) -> &mut VdbeOp {
        self.a_op.last_mut().expect("program has an op")
    }
    /// `sqlite3VdbeChangeOpcode`.
    pub fn change_opcode(&mut self, addr: i32, op: u8) {
        self.a_op[addr as usize].opcode = op;
    }
    /// `sqlite3VdbeChangeP1`.
    pub fn change_p1(&mut self, addr: i32, val: i32) {
        self.a_op[addr as usize].p1 = val;
    }
    /// `sqlite3VdbeChangeP2`.
    pub fn change_p2(&mut self, addr: i32, val: i32) {
        self.a_op[addr as usize].p2 = val;
    }
    /// `sqlite3VdbeChangeP3`.
    pub fn change_p3(&mut self, addr: i32, val: i32) {
        self.a_op[addr as usize].p3 = val;
    }
    /// `sqlite3VdbeChangeP5`: set P5 of the most recently added op.
    pub fn change_p5(&mut self, p5: u16) {
        if let Some(op) = self.a_op.last_mut() {
            op.p5 = p5;
        }
    }
    /// `sqlite3VdbeChangeP4` (`addr < 0` means the last op).
    pub fn change_p4(&mut self, addr: i32, p4: P4) {
        self.get_op(addr).p4 = p4;
    }
    /// `sqlite3VdbeAppendP4`: set P4 of the most recently added op.
    pub fn append_p4(&mut self, p4: P4) {
        self.get_last_op().p4 = p4;
    }
    /// `sqlite3VdbeJumpHere`: make the jump at `addr` land on the next op.
    pub fn jump_here(&mut self, addr: i32) {
        let n = self.current_addr();
        self.change_p2(addr, n);
    }
    /// `sqlite3VdbeJumpHereOrPopInst`.
    pub fn jump_here_or_pop_inst(&mut self, addr: i32) {
        if addr == self.current_addr() - 1 {
            self.a_op.pop();
        } else {
            self.jump_here(addr);
        }
    }
    /// `sqlite3VdbeChangeToNoop`.
    pub fn change_to_noop(&mut self, addr: i32) -> bool {
        let op = &mut self.a_op[addr as usize];
        op.p4 = P4::NotUsed;
        op.opcode = OP_Noop;
        true
    }
    /// `sqlite3VdbeDeletePriorOpcode`.
    pub fn delete_prior_opcode(&mut self, op: u8) -> bool {
        match self.a_op.last() {
            Some(last) if last.opcode == op => self.change_to_noop(self.current_addr() - 1),
            _ => false,
        }
    }
    /// `sqlite3VdbeComment`: set the comment of the most recent op.
    pub fn comment(&mut self, z: impl Into<String>) {
        if let Some(op) = self.a_op.last_mut() {
            op.comment = Some(alloc::boxed::Box::new(z.into()));
        }
    }
    /// `sqlite3VdbeNoopComment`: add an `OP_Noop` carrying a comment.
    pub fn noop_comment(&mut self, z: impl Into<String>) {
        self.add_op0(OP_Noop);
        self.comment(z);
    }
    /// `sqlite3VdbeEndCoroutine` (the register-cache reset is the caller's,
    /// see `Parse::end_coroutine`).
    pub fn end_coroutine_op(&mut self, reg_yield: i32) {
        self.add_op1(OP_EndCoroutine, reg_yield);
    }

    /// `resolveP2Values` + the flag computation of `sqlite3VdbeMakeReady`:
    /// replace every label in a jump's P2 with its address and compute
    /// `readOnly` / `bIsReader`.
    pub fn resolve_p2_values(&mut self, labels: &Labels) {
        self.read_only = true;
        self.b_is_reader = false;
        for op in self.a_op.iter_mut().rev() {
            if op.opcode > SQLITE_MX_JUMP_OPCODE {
                continue;
            }
            match op.opcode {
                OP_Transaction => {
                    if op.p2 != 0 {
                        self.read_only = false;
                    }
                    self.b_is_reader = true;
                }
                OP_AutoCommit | OP_Savepoint => self.b_is_reader = true,
                OP_Checkpoint | OP_Vacuum | OP_JournalMode => {
                    self.read_only = false;
                    self.b_is_reader = true;
                }
                OP_Init => break,
                _ => {
                    if op.p2 < 0 {
                        debug_assert!(OPCODE_PROPERTY[op.opcode as usize] & OPFLG_JUMP != 0);
                        op.p2 = labels.a_label[(!op.p2) as usize];
                    }
                }
            }
        }
    }

    /// `sqlite3VdbeList` (explain==1): the eight EXPLAIN columns of every
    /// instruction — `addr, opcode, p1, p2, p3, p4, p5, comment` — with `p4`
    /// and `comment` `None` when empty (SQL NULL).
    pub fn list(&self) -> Vec<ExplainRow> {
        // sqlite3VdbeNextOpcode: the main program, then every sub-program
        // in the order its first OP_Program is listed (triggers area).
        let mut progs: Vec<&[VdbeOp]> = alloc::vec![&self.a_op];
        let mut seen: Vec<usize> = Vec::new();
        let mut k = 0;
        while k < progs.len() {
            for op in progs[k] {
                if let P4::SubProgram(i) = op.p4
                    && !seen.contains(&i)
                    && let Some(sp) = self.a_sub.get(i)
                {
                    seen.push(i);
                    progs.push(&sp.a_op);
                }
            }
            k += 1;
        }
        progs
            .into_iter()
            .flat_map(|ops| ops.iter().enumerate())
            .map(|(i, op)| {
                let p4 = sqlite3_vdbe_display_p4(op);
                let comment = sqlite3_vdbe_display_comment(op, &p4);
                ExplainRow {
                    addr: i as i64,
                    opcode: sqlite3_opcode_name(op.opcode),
                    p1: op.p1 as i64,
                    p2: op.p2 as i64,
                    p3: op.p3 as i64,
                    p4: if p4.is_empty() { None } else { Some(p4) },
                    p5: op.p5 as i64,
                    comment: if comment.is_empty() {
                        None
                    } else {
                        Some(comment)
                    },
                }
            })
            .collect()
    }
}

/// One `EXPLAIN` row (`sqlite3VdbeList`).
#[derive(Debug, Clone, PartialEq)]
pub struct ExplainRow {
    /// Instruction address.
    pub addr: i64,
    /// Opcode name.
    pub opcode: &'static str,
    /// P1.
    pub p1: i64,
    /// P2.
    pub p2: i64,
    /// P3.
    pub p3: i64,
    /// Rendered P4 (raw bytes: a blob operand need not be UTF-8).
    pub p4: Option<Vec<u8>>,
    /// P5.
    pub p5: i64,
    /// Rendered comment.
    pub comment: Option<Vec<u8>>,
}

/// `INT32_TO_64(lo, hi)`.
fn int32_to_64(lo: i32, hi: i32) -> i64 {
    ((hi as i64) << 32) | (lo as u32 as i64)
}

/// `sqlite3VdbeDisplayP4`.
pub fn sqlite3_vdbe_display_p4(op: &VdbeOp) -> Vec<u8> {
    match &op.p4 {
        P4::KeyInfo(k) => {
            let mut x = format!("k({}", k.n_key_field);
            for j in 0..k.n_key_field as usize {
                let z = match k.a_coll.get(j).and_then(|c| c.as_ref()) {
                    Some(c) if c.name == "BINARY" => "B",
                    Some(c) => c.name.as_str(),
                    None => "",
                };
                let f = k.a_sort_flags.get(j).copied().unwrap_or(0);
                x.push(',');
                if f & KEYINFO_ORDER_DESC != 0 {
                    x.push('-');
                }
                if f & KEYINFO_ORDER_BIGNULL != 0 {
                    x.push_str("N.");
                }
                x.push_str(z);
            }
            x.push(')');
            x.into_bytes()
        }
        P4::CollSeq(c) => {
            let enc = ["?", "8", "16LE", "16BE"][c.enc.min(3) as usize];
            let name: String = c.name.chars().take(18).collect();
            format!("{name}-{enc}").into_bytes()
        }
        P4::FuncDef(f) => format!("{}({})", f.name, f.n_arg).into_bytes(),
        P4::FuncCtx(f, _) => format!("{}({})", f.name, f.n_arg).into_bytes(),
        P4::Int32(i) => format!("{i}").into_bytes(),
        P4::Mem(m) => m.display_p4(),
        P4::IntArray(a) => {
            let mut x = String::new();
            for (i, v) in a.iter().enumerate() {
                x.push(if i == 0 { '[' } else { ',' });
                x.push_str(&format!("{v}"));
            }
            x.push(']');
            x.into_bytes()
        }
        P4::SubProgram(_) => b"program".to_vec(),
        P4::Table(t) => t.name.as_bytes().to_vec(),
        // `vtab:%p`: the address of the `sqlite3_vtab`.
        P4::Vtab(v) => {
            format!("vtab:{:X}", alloc::rc::Rc::as_ptr(v) as *const () as usize).into_bytes()
        }
        P4::Index(i) => i.name.as_bytes().to_vec(),
        P4::Static(s) => s.as_bytes().to_vec(),
        // `p4.z` is a C string: it ends at the first NUL byte.
        P4::Dynamic(z) => z[..z.iter().position(|&b| b == 0).unwrap_or(z.len())].to_vec(),
        P4::NotUsed => Vec::new(),
    }
}

/// `translateP`.
fn translate_p(c: u8, op: &VdbeOp, p4: &[u8]) -> i32 {
    match c {
        b'1' => op.p1,
        b'2' => op.p2,
        b'3' => op.p3,
        b'4' => match op.p4 {
            P4::Int32(i) => i,
            _ => {
                let _ = p4;
                0
            }
        },
        _ => op.p5 as i32,
    }
}

/// `sqlite3VdbeDisplayComment`: render the comment column from the opcode's
/// synopsis (`OpHelp`) and the instruction's own comment.
pub fn sqlite3_vdbe_display_comment(op: &VdbeOp, z_p4: &[u8]) -> Vec<u8> {
    let mut x: Vec<u8> = Vec::new();
    let syn = OPCODE_SYNOPSIS[op.opcode as usize];
    if !syn.is_empty() {
        let alt;
        let z: &[u8] = if let Some(rest) = syn.strip_prefix("IF ") {
            alt = format!("if {rest} goto P2");
            alt.as_bytes()
        } else {
            syn.as_bytes()
        };
        let mut seen_com = false;
        let mut ii = 0usize;
        let at = |i: usize| -> u8 { z.get(i).copied().unwrap_or(0) };
        while ii < z.len() {
            let mut c = z[ii];
            if c == b'P' {
                ii += 1;
                c = at(ii);
                if c == b'4' {
                    x.extend_from_slice(z_p4);
                } else if c == b'X' {
                    if let Some(com) = op.comment.as_deref().filter(|s| !s.is_empty()) {
                        x.extend_from_slice(com.as_bytes());
                        seen_com = true;
                        break;
                    }
                } else if z[ii..].starts_with(b"INT13") {
                    x.extend_from_slice(format!("{}", int32_to_64(op.p1, op.p3)).as_bytes());
                    ii += 4;
                } else if z[ii..].starts_with(b"HEX23") {
                    // SQLITE_ENABLE_COLUMN_USED_MASK is off in the oracle build:
                    // the synopsis prints literally.
                    x.extend_from_slice(b"PHEX23");
                    ii += 4;
                } else if z[ii..].starts_with(b"DBL13") {
                    let r = f64::from_bits(int32_to_64(op.p1, op.p3) as u64);
                    x.extend_from_slice(
                        crate::util::fpdecode::format(
                            r,
                            17,
                            crate::util::fpdecode::XType::Generic,
                            false,
                            false,
                        )
                        .as_bytes(),
                    );
                    ii += 4;
                } else {
                    let v1 = translate_p(c, op, z_p4);
                    if z[ii + 1..].starts_with(b"@P") {
                        ii += 3;
                        let mut v2 = translate_p(at(ii), op, z_p4);
                        if z[ii + 1..].starts_with(b"+1") {
                            ii += 2;
                            v2 += 1;
                        }
                        if v2 < 2 {
                            x.extend_from_slice(format!("{v1}").as_bytes());
                        } else {
                            x.extend_from_slice(format!("{}..{}", v1, v1 + v2 - 1).as_bytes());
                        }
                    } else if z[ii + 1..].starts_with(b"@NP") {
                        match op.p4 {
                            P4::FuncCtx(_, FuncCall { argc, .. }) if argc != 1 => {
                                if argc > 1 {
                                    x.extend_from_slice(
                                        format!("{}..{}", v1, v1 + argc - 1).as_bytes(),
                                    );
                                } else {
                                    // `x.nChar -= 2; ii++`: drop the "r[" and
                                    // skip the closing "]".
                                    x.truncate(x.len().saturating_sub(2));
                                    ii += 1;
                                }
                            }
                            _ => x.extend_from_slice(format!("{v1}").as_bytes()),
                        }
                        ii += 3;
                    } else {
                        x.extend_from_slice(format!("{v1}").as_bytes());
                        if z[ii + 1..].starts_with(b"..P3") && op.p3 == 0 {
                            ii += 4;
                        }
                    }
                }
            } else {
                x.push(c);
            }
            ii += 1;
        }
        if !seen_com && let Some(com) = &op.comment {
            x.extend_from_slice(b"; ");
            x.extend_from_slice(com.as_bytes());
        }
    } else if let Some(com) = &op.comment {
        x.extend_from_slice(com.as_bytes());
    }
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_synopsis() {
        let mut v = Vdbe::default();
        v.add_op2(OP_Init, 0, 6);
        v.add_op2(OP_Integer, 1, 1);
        v.add_op3(OP_ResultRow, 1, 3, 0);
        v.add_op3(OP_Le, 2, 9, 1);
        v.add_double(3, 2.5);
        v.add_op3(OP_Column, 0, 1, 2);
        let rows = v.list();
        let c = |i: usize| String::from_utf8(rows[i].comment.clone().unwrap_or_default()).unwrap();
        assert_eq!(c(0), "Start at 6");
        assert_eq!(c(1), "r[1]=1");
        assert_eq!(c(2), "output=r[1..3]");
        assert_eq!(c(3), "if r[1]<=r[2] goto 9");
        assert_eq!(c(4), "r[3]=2.5");
        assert_eq!(c(5), "r[2]= cursor 0 column 1");
    }
}
