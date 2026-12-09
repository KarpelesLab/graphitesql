//! `bytecode` and `tables_used` (src/vdbevtab.c,
//! `SQLITE_ENABLE_BYTECODE_VTAB`): the eponymous virtual tables that list
//! the VDBE program of a statement, and the tables and indexes it opens.
//!
//! `xFilter` prepares the statement on the connection
//! (`Subqueries::vtab_prepare`, `sqlite3_prepare_v2`) without running it;
//! the rows are `sqlite3VdbeNextOpcode`'s walk of the program and of its
//! trigger sub-programs, rendered as `EXPLAIN` renders them
//! (`sqlite3VdbeDisplayP4` / `sqlite3VdbeDisplayComment`).

#![allow(non_upper_case_globals)]

use crate::error::{Error, Result};
use crate::value::Value;
use crate::vm::codegen::vtab::*;
use crate::vm::opcodes::{
    OP_Clear, OP_Destroy, OP_OpenRead, OP_OpenWrite, OP_ReopenIdx, sqlite3_opcode_name,
};
use crate::vm::vdbe::mem::Mem;
use crate::vm::vdbe::vdbeaux::{sqlite3_vdbe_display_comment, sqlite3_vdbe_display_p4};
use crate::vm::vdbe::{P4, Vdbe, VdbeOp};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// `OPFLAG_P2ISREG`.
const OPFLAG_P2ISREG: u16 = 0x10;

/// The `xConnect` of `bytecode` (`tables_used` when `tables_used`).
pub(crate) fn bytecode_connect(tables_used: bool) -> VtabConnect {
    let decl = if tables_used {
        "CREATE TABLE x(type TEXT,schema TEXT,name TEXT,wr INT,subprog TEXT,stmt HIDDEN);"
    } else {
        "CREATE TABLE x(addr INT,opcode TEXT,p1 INT,p2 INT,p3 INT,p4 TEXT,p5 INT,\
         comment TEXT,subprog TEXT,nexec INT,ncycle INT,stmt HIDDEN);"
    };
    VtabConnect {
        decl: String::from(decl),
        module: Box::new(BytecodeVtab { tables_used }),
        b_all_schemas: false,
    }
}

/// `bytecodevtab`.
#[derive(Debug)]
struct BytecodeVtab {
    /// `bTablesUsed`.
    tables_used: bool,
}

impl VtabModule for BytecodeVtab {
    /// `bytecodevtabBestIndex`: a `stmt=?` constraint is required.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let i_subprog_col = if self.tables_used { 4 } else { 8 };
        let i_stmt_col = if self.tables_used { 5 } else { 11 };
        let mut ok = false;
        info.estimated_cost = 100.0;
        info.estimated_rows = 100;
        info.idx_num = 0;
        for (i, c) in info.a_constraint.iter().enumerate() {
            if !c.usable {
                continue;
            }
            if c.op == SQLITE_INDEX_CONSTRAINT_EQ && c.i_column == i_stmt_col && !ok {
                ok = true;
                let u = &mut info.a_constraint_usage[i];
                u.omit = true;
                u.argv_index = 1;
            }
            if c.op == SQLITE_INDEX_CONSTRAINT_ISNULL && c.i_column == i_subprog_col {
                info.a_constraint_usage[i].omit = true;
                info.idx_num = 1;
            }
        }
        Ok(if ok {
            BEST_INDEX_OK
        } else {
            BEST_INDEX_CONSTRAINT
        })
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(BytecodeCursor {
            tables_used: self.tables_used,
            prog: None,
            rows: Vec::new(),
            order: Vec::new(),
            k: 0,
            arg: Value::Null,
            schemas: None,
        }))
    }
}

/// One output row: the program (0 the main one, `j + 1` the `j`-th
/// sub-program listed), the address, and `iRowid`.
type OpRow = (usize, usize, i64);

/// The tables and indexes of one database for `tables_used`: its name,
/// then `(root page, type, name)` of each b-tree.
type DbRoots = (String, Vec<(i64, &'static str, String)>);

/// `bytecodevtab_cursor`.
struct BytecodeCursor {
    tables_used: bool,
    /// `pStmt`.
    prog: Option<Vdbe>,
    /// The rows `sqlite3VdbeNextOpcode` yields.
    rows: Vec<OpRow>,
    /// The sub-programs listed, in order (indexes into `a_sub`).
    order: Vec<usize>,
    /// The current row.
    k: usize,
    /// `pArg`: the `stmt` argument.
    arg: Value,
    /// The schemas `tables_used` resolves root pages in, by `iDb` (read on
    /// first use).
    schemas: Option<Vec<Option<DbRoots>>>,
}

impl BytecodeCursor {
    /// The sub-programs in listing order (indexes into `a_sub`).
    fn sub_order(prog: &Vdbe, show_sub: bool) -> Vec<usize> {
        let mut order: Vec<usize> = Vec::new();
        if !show_sub {
            return order;
        }
        let mut k = 0;
        let mut ops: &[VdbeOp] = &prog.a_op;
        loop {
            for op in ops {
                if let P4::SubProgram(i) = op.p4
                    && i < prog.a_sub.len()
                    && !order.contains(&i)
                {
                    order.push(i);
                }
            }
            match order.get(k) {
                Some(&i) => ops = &prog.a_sub[i].a_op,
                None => break,
            }
            k += 1;
        }
        order
    }

    /// The operation of row `r`.
    fn op<'a>(prog: &'a Vdbe, order: &[usize], r: &OpRow) -> &'a VdbeOp {
        if r.0 == 0 {
            &prog.a_op[r.1]
        } else {
            &prog.a_sub[order[r.0 - 1]].a_op[r.1]
        }
    }

    /// `db->aDb[]` with the root pages of each schema's tables and indexes.
    fn load_schemas(ctx: &VtabCtx<'_, '_>) -> Vec<Option<DbRoots>> {
        let Some(host) = ctx.env.func_host else {
            return Vec::new();
        };
        let mut out: Vec<Option<DbRoots>> = Vec::new();
        let dbs = host
            .vtab_query("PRAGMA database_list")
            .and_then(Result::ok)
            .unwrap_or_default();
        for row in dbs {
            let (Some(Value::Integer(seq)), Some(Value::Text(name))) = (row.first(), row.get(1))
            else {
                continue;
            };
            let name = String::from(name.as_str());
            let i_db = *seq as usize;
            let master = if i_db == 1 {
                "sqlite_temp_master"
            } else {
                "sqlite_master"
            };
            let mut roots: Vec<(i64, &'static str, String)> =
                alloc::vec![(1, "table", String::from(master))];
            let q = format!(
                "SELECT type, name, rootpage FROM \"{}\".sqlite_schema \
                 WHERE type IN ('table','index') AND rootpage>0",
                name.replace('"', "\"\"")
            );
            for r in host.vtab_query(&q).and_then(Result::ok).unwrap_or_default() {
                let ty = match r.first() {
                    Some(Value::Text(t)) if t.as_str() == "index" => "index",
                    _ => "table",
                };
                let n = match r.get(1) {
                    Some(Value::Text(t)) => String::from(t.as_str()),
                    _ => continue,
                };
                let Some(Value::Integer(root)) = r.get(2) else {
                    continue;
                };
                roots.push((*root, ty, n));
            }
            if out.len() <= i_db {
                out.resize(i_db + 1, None);
            }
            out[i_db] = Some((name, roots));
        }
        out
    }
}

impl VtabCursor for BytecodeCursor {
    /// `bytecodevtabFilter`.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        self.prog = None;
        self.rows.clear();
        self.k = 0;
        self.arg = argv.first().map_or(Value::Null, Mem::to_value);
        let prog = match (&self.arg, ctx.env.func_host) {
            (Value::Text(t), Some(host)) => host.vtab_prepare(t.as_str()).and_then(Result::ok),
            _ => None,
        };
        let Some(prog) = prog else {
            return Err(Error::Error(format!(
                "argument to {}() is not a valid SQL statement",
                if self.tables_used {
                    "tables_used"
                } else {
                    "bytecode"
                }
            )));
        };
        // sqlite3VdbeNextOpcode, run to the end.
        let order = Self::sub_order(&prog, idx_num == 0);
        let mut i_pc = 0i64;
        let progs = core::iter::once(&prog.a_op[..])
            .chain(order.iter().map(|&i| &prog.a_sub[i].a_op[..]))
            .enumerate();
        for (j, ops) in progs {
            for (addr, op) in ops.iter().enumerate() {
                i_pc += 1;
                if self.tables_used {
                    let keep = match op.opcode {
                        OP_OpenRead | OP_ReopenIdx | OP_Clear | OP_Destroy => true,
                        OP_OpenWrite => op.p5 & OPFLAG_P2ISREG == 0,
                        _ => false,
                    };
                    if !keep {
                        continue;
                    }
                }
                self.rows.push((j, addr, i_pc));
            }
        }
        self.schemas = None;
        self.order = order;
        self.prog = Some(prog);
        Ok(())
    }
    fn next(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.k += 1;
        Ok(())
    }
    fn eof(&self) -> bool {
        self.k >= self.rows.len()
    }
    /// `bytecodevtabColumn`.
    fn column(&mut self, ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        let Some(prog) = self.prog.as_ref() else {
            return Ok(());
        };
        let Some(row) = self.rows.get(self.k) else {
            return Ok(());
        };
        let order = &self.order;
        let op = Self::op(prog, order, row);
        let mut i = i;
        if self.tables_used {
            if i == 4 {
                i = 8;
            } else if i <= 3 {
                if i <= 2 && self.schemas.is_none() {
                    self.schemas = Some(Self::load_schemas(ctx));
                }
                let (i_root, i_db) = match op.opcode {
                    OP_Clear => (op.p1, op.p2),
                    OP_Destroy => (op.p1, op.p3),
                    _ => (op.p2, op.p3),
                };
                let db = self
                    .schemas
                    .as_ref()
                    .and_then(|s| s.get(i_db.max(0) as usize))
                    .and_then(Option::as_ref);
                let hit = db.and_then(|(_, roots)| {
                    roots
                        .iter()
                        .find(|r| r.1 == "table" && r.0 == i64::from(i_root))
                        .or_else(|| {
                            roots
                                .iter()
                                .rfind(|r| r.1 == "index" && r.0 == i64::from(i_root))
                        })
                });
                match i {
                    0 => {
                        if let Some(h) = hit {
                            out.set_str(h.1.as_bytes());
                        }
                    }
                    1 => match db {
                        Some((name, _)) => out.set_str(name.as_bytes()),
                        None => out.set_str(ctx.db_name(i_db).as_bytes()),
                    },
                    2 => {
                        if let Some(h) = hit {
                            out.set_str(h.2.as_bytes());
                        }
                    }
                    _ => out.set_int(i64::from(matches!(
                        op.opcode,
                        OP_OpenWrite | OP_Clear | OP_Destroy
                    ))),
                }
                return Ok(());
            } else {
                // The stmt column.
                out.set_value(&self.arg);
                return Ok(());
            }
        }
        match i {
            0 => out.set_int(row.1 as i64),
            1 => out.set_str(sqlite3_opcode_name(op.opcode).as_bytes()),
            2 => out.set_int(i64::from(op.p1)),
            3 => out.set_int(i64::from(op.p2)),
            4 => out.set_int(i64::from(op.p3)),
            5 | 7 => {
                let p4 = sqlite3_vdbe_display_p4(op);
                if i == 5 {
                    if !p4.is_empty() {
                        out.set_str(&p4);
                    }
                } else {
                    let c = sqlite3_vdbe_display_comment(op, &p4);
                    if !c.is_empty() {
                        out.set_str(&c);
                    }
                }
            }
            6 => out.set_int(i64::from(op.p5)),
            8 => {
                // The main program's rows have no sub-program.
                if row.0 != 0 {
                    let init = &prog.a_sub[order[row.0 - 1]].a_op[0];
                    let p4 = sqlite3_vdbe_display_p4(init);
                    match p4.strip_prefix(b"-- ") {
                        Some(z) => out.set_str(z),
                        None => out.set_str(b"(FK)"),
                    }
                }
            }
            9 | 10 => out.set_int(0),
            _ => out.set_value(&self.arg),
        }
        Ok(())
    }
    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(self.rows.get(self.k).map_or(0, |r| r.2))
    }
}
