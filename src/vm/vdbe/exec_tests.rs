//! Interpreter tests: hand-built programs on in-memory and file databases.

use super::*;
use crate::vm::schema::KeyInfo;
use crate::vm::vdbe::{P4, Vdbe};
use alloc::string::ToString;
use alloc::vec;

fn mem_db() -> WritePager {
    use crate::vfs::Vfs;
    let vfs = crate::vfs::memory::MemoryVfs::new();
    let file = vfs
        .open("db", crate::vfs::OpenFlags::READ_WRITE_CREATE)
        .unwrap();
    WritePager::create(file, None, 4096).unwrap()
}

fn prog(n_mem: i32, n_cursor: i32) -> Vdbe {
    Vdbe {
        n_mem,
        n_cursor,
        ..Vdbe::default()
    }
}

fn run_vars(v: &Vdbe, wp: &mut WritePager, vars: &[Value]) -> Result<Vec<Vec<Value>>> {
    let last = Cell::new(0);
    let mut env = VdbeEnv {
        main: PagerRef::Write(wp),
        vars,
        last_insert_rowid: &last,
        func_host: None,
        row_changes: None,
        aux: Vec::new(),
    };
    let mut ex = VdbeExec::new(v);
    let mut rows = Vec::new();
    loop {
        match ex.step(&mut env)? {
            StepResult::Row => rows.push(ex.result_row().iter().map(|m| m.to_value()).collect()),
            StepResult::Done => return Ok(rows),
        }
    }
}

fn run(v: &Vdbe, wp: &mut WritePager) -> Vec<Vec<Value>> {
    run_vars(v, wp, &[]).unwrap()
}

fn kinfo(n: usize, x: usize) -> P4 {
    P4::KeyInfo(Rc::new(KeyInfo::alloc(n, x)))
}

#[test]
fn constants_and_arithmetic() {
    let mut v = prog(20, 0);
    v.add_op2(OP_Init, 0, 1);
    v.add_op2(OP_Integer, 1, 10);
    v.add_op2(OP_Integer, 2, 11);
    v.add_op3(OP_Add, 10, 11, 1);
    v.add_op4(OP_String8, 0, 12, 0, P4::Static("a"));
    v.add_op4(OP_String8, 0, 13, 0, P4::Static("b"));
    v.add_op3(OP_Concat, 13, 12, 2);
    v.add_double(14, 1.5);
    v.add_op3(OP_Multiply, 14, 11, 3); // 2 * 1.5
    v.add_op4(OP_String8, 0, 15, 0, P4::Static("7"));
    v.add_op3(OP_Divide, 11, 15, 4); // '7' / 2 = 3
    v.add_op3(OP_Remainder, 15, 10, 5); // 1 % '7'... r[5] = r[10] % r[15]
    v.add_int64(16, i64::MAX);
    v.add_op3(OP_Add, 10, 16, 6); // overflow -> real
    v.add_op2(OP_ResultRow, 1, 6);
    v.add_op2(OP_Halt, 0, 0);
    let mut wp = mem_db();
    let rows = run(&v, &mut wp);
    assert_eq!(
        rows,
        vec![vec![
            Value::Integer(3),
            Value::Text("ab".into()),
            Value::Real(3.0),
            Value::Integer(3),
            Value::Integer(1),
            Value::Real(9.223372036854776e18),
        ]]
    );
}

#[test]
fn comparisons_and_jumps() {
    // r1 = 5; r2 = '10'. With NUMERIC affinity 5 < 10; without, 5 < '10' too
    // (numbers sort before text). With TEXT affinity '5' > '10'.
    let mut v = prog(10, 0);
    v.add_op2(OP_Init, 0, 1);
    v.add_op2(OP_Integer, 5, 1);
    v.add_op4(OP_String8, 0, 2, 0, P4::Static("10"));
    v.add_op2(OP_Integer, 0, 3);
    let a = v.add_op3(OP_Lt, 2, 0, 1); // if r1 < r2 (text aff) jump
    v.get_op(a).p5 = crate::vm::schema::SQLITE_AFF_TEXT as u16;
    v.add_op2(OP_Integer, 1, 3); // not taken: r3 = 1
    let j = v.current_addr();
    v.change_p2(a, j);
    v.add_op3(OP_Null, 0, 4, 0);
    let b = v.add_op3(OP_Eq, 4, 0, 4); // NULL = NULL with NULLEQ
    v.get_op(b).p5 = crate::vm::schema::SQLITE_NULLEQ as u16;
    v.add_op2(OP_Integer, 7, 3);
    let k = v.current_addr();
    v.change_p2(b, k);
    v.add_op2(OP_ResultRow, 3, 1);
    v.add_op2(OP_Halt, 0, 0);
    let mut wp = mem_db();
    // '5' < '10' is false under TEXT affinity, so r3 = 1; NULL IS NULL jumps.
    assert_eq!(run(&v, &mut wp), vec![vec![Value::Integer(1)]]);
}

#[test]
fn halt_constraint_error() {
    let mut v = prog(4, 0);
    v.add_op2(OP_Init, 0, 1);
    let h = v.add_op4(OP_Halt, 1299, 2, 0, P4::Static("t.a"));
    v.get_op(h).p5 = 1;
    let mut wp = mem_db();
    let e = run_vars(&v, &mut wp, &[]).unwrap_err();
    assert_eq!(
        e,
        Error::ConstraintCode("NOT NULL constraint failed: t.a".to_string(), 1299)
    );
}

/// Create table `t(a,b)` + index `i ON t(b)` with schema rows; returns the
/// roots.
fn create_schema(wp: &mut WritePager) -> (i32, i32) {
    let mut v = prog(20, 1);
    v.add_op2(OP_Init, 0, 1);
    v.add_op2(OP_Transaction, 0, 1);
    v.add_op3(OP_CreateBtree, 0, 1, 1);
    v.add_op3(OP_CreateBtree, 0, 2, 2);
    v.add_op4(OP_OpenWrite, 0, 1, 0, P4::Int32(5));
    // ('table','t','t',r1,'CREATE TABLE t(a,b)')
    v.add_op4(OP_String8, 0, 5, 0, P4::Static("table"));
    v.add_op4(OP_String8, 0, 6, 0, P4::Static("t"));
    v.add_op4(OP_String8, 0, 7, 0, P4::Static("t"));
    v.add_op2(OP_SCopy, 1, 8);
    v.add_op4(OP_String8, 0, 9, 0, P4::Static("CREATE TABLE t(a,b)"));
    v.add_op3(OP_MakeRecord, 5, 5, 10);
    v.add_op2(OP_NewRowid, 0, 11);
    v.add_op3(OP_Insert, 0, 10, 11);
    v.add_op4(OP_String8, 0, 5, 0, P4::Static("index"));
    v.add_op4(OP_String8, 0, 6, 0, P4::Static("i"));
    v.add_op2(OP_SCopy, 2, 8);
    v.add_op4(OP_String8, 0, 9, 0, P4::Static("CREATE INDEX i ON t(b)"));
    v.add_op3(OP_MakeRecord, 5, 5, 10);
    v.add_op2(OP_NewRowid, 0, 11);
    v.add_op3(OP_Insert, 0, 10, 11);
    v.add_op3(OP_SetCookie, 0, 1, 1);
    v.add_op3(OP_SetCookie, 0, 2, 4);
    v.add_op2(OP_ResultRow, 1, 2);
    v.add_op2(OP_Halt, 0, 0);
    let rows = run(&v, wp);
    match (&rows[0][0], &rows[0][1]) {
        (Value::Integer(a), Value::Integer(b)) => (*a as i32, *b as i32),
        _ => panic!("roots"),
    }
}

/// INSERT INTO t VALUES(i, 'v'||i) for i in 1..=n, maintaining index i.
fn insert_rows(wp: &mut WritePager, troot: i32, iroot: i32, n: i64) -> i64 {
    let mut v = prog(20, 2);
    v.add_op2(OP_Init, 0, 1);
    v.add_op2(OP_Transaction, 0, 1);
    v.add_op4(OP_OpenWrite, 0, troot, 0, P4::Int32(2));
    v.add_op4(OP_OpenWrite, 1, iroot, 0, kinfo(1, 1));
    v.add_op2(OP_Integer, 1, 3);
    v.add_int64(13, n);
    v.add_op4(OP_String8, 0, 7, 0, P4::Static("v"));
    let top = v.add_op2(OP_NewRowid, 0, 4);
    v.add_op2(OP_SCopy, 3, 5);
    v.add_op3(OP_Concat, 3, 7, 6);
    v.add_op3(OP_MakeRecord, 5, 2, 8);
    let ins = v.add_op3(OP_Insert, 0, 8, 4);
    v.get_op(ins).p5 = OPFLAG_NCHANGE | OPFLAG_LASTROWID;
    v.add_op2(OP_SCopy, 6, 10);
    v.add_op2(OP_SCopy, 4, 11);
    v.add_op3(OP_MakeRecord, 10, 2, 12);
    v.add_op3(OP_IdxInsert, 1, 12, 10);
    v.add_op2(OP_AddImm, 3, 1);
    v.add_op3(OP_Le, 13, top, 3);
    v.add_op2(OP_Halt, 0, 0);
    let last = Cell::new(0);
    let mut env = VdbeEnv {
        main: PagerRef::Write(wp),
        vars: &[],
        last_insert_rowid: &last,
        func_host: None,
        row_changes: None,
        aux: Vec::new(),
    };
    let mut ex = VdbeExec::new(&v);
    assert_eq!(ex.step(&mut env).unwrap(), StepResult::Done);
    assert_eq!(last.get(), n);
    ex.n_change
}

fn scan(wp: &mut WritePager, troot: i32) -> Vec<Vec<Value>> {
    let mut v = prog(10, 1);
    v.add_op2(OP_Init, 0, 1);
    v.add_op2(OP_Transaction, 0, 0);
    v.add_op4(OP_OpenRead, 0, troot, 0, P4::Int32(2));
    let rw = v.add_op2(OP_Rewind, 0, 0);
    let top = v.add_op3(OP_Column, 0, 0, 1);
    v.add_op3(OP_Column, 0, 1, 2);
    v.add_op2(OP_Rowid, 0, 3);
    v.add_op2(OP_ResultRow, 1, 3);
    v.add_op2(OP_Next, 0, top);
    let end = v.add_op2(OP_Halt, 0, 0);
    v.change_p2(rw, end);
    run(&v, wp)
}

#[test]
fn table_and_index_write_read_delete() {
    let mut wp = mem_db();
    let (troot, iroot) = create_schema(&mut wp);
    assert_eq!(insert_rows(&mut wp, troot, iroot, 300), 300);
    let rows = scan(&mut wp, troot);
    assert_eq!(rows.len(), 300);
    assert_eq!(
        rows[149],
        vec![
            Value::Integer(150),
            Value::Text("v150".into()),
            Value::Integer(150)
        ]
    );

    // Index range: b >= 'v150' AND b <= 'v155' -> rowids (text order).
    let mut v = prog(30, 2);
    v.add_op2(OP_Init, 0, 1);
    v.add_op2(OP_Transaction, 0, 0);
    v.add_op4(OP_OpenRead, 0, troot, 0, P4::Int32(2));
    v.add_op4(OP_OpenRead, 1, iroot, 0, kinfo(1, 1));
    v.add_op4(OP_String8, 0, 1, 0, P4::Static("v150"));
    v.add_op4(OP_String8, 0, 2, 0, P4::Static("v155"));
    let sk = v.add_op4_int(OP_SeekGE, 1, 0, 1, 1);
    let top = v.add_op4_int(OP_IdxGT, 1, 0, 2, 1);
    v.add_op4(OP_DeferredSeek, 1, 0, 0, P4::IntArray(vec![0, 1]));
    v.add_op2(OP_IdxRowid, 1, 3);
    v.add_op3(OP_Column, 0, 0, 4);
    v.add_op3(OP_Column, 0, 1, 5);
    v.add_op2(OP_ResultRow, 3, 3);
    v.add_op2(OP_Next, 1, top);
    let end = v.add_op2(OP_Halt, 0, 0);
    v.change_p2(sk, end);
    v.change_p2(top, end);
    let rows = run(&v, &mut wp);
    let ids: Vec<i64> = rows
        .iter()
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            _ => 0,
        })
        .collect();
    assert_eq!(ids, vec![150, 151, 152, 153, 154, 155]);
    assert_eq!(rows[0][1], Value::Integer(150));
    assert_eq!(rows[0][2], Value::Text("v150".into()));

    // SeekRowid / NotExists.
    let mut v = prog(10, 1);
    v.add_op2(OP_Init, 0, 1);
    v.add_op2(OP_Transaction, 0, 0);
    v.add_op4(OP_OpenRead, 0, troot, 0, P4::Int32(2));
    v.add_op4(OP_String8, 0, 1, 0, P4::Static("42"));
    let sk = v.add_op3(OP_SeekRowid, 0, 0, 1);
    v.add_op3(OP_Column, 0, 1, 2);
    v.add_op2(OP_ResultRow, 2, 1);
    let end = v.add_op2(OP_Halt, 0, 0);
    v.change_p2(sk, end);
    assert_eq!(run(&v, &mut wp), vec![vec![Value::Text("v42".into())]]);

    // DELETE FROM t WHERE a % 2 = 0, maintaining the index, in one pass.
    let mut v = prog(20, 2);
    v.add_op2(OP_Init, 0, 1);
    v.add_op2(OP_Transaction, 0, 1);
    v.add_op4(OP_OpenWrite, 0, troot, 0, P4::Int32(2));
    v.add_op4(OP_OpenWrite, 1, iroot, 0, kinfo(1, 1));
    v.add_op2(OP_Integer, 2, 9);
    let rw = v.add_op2(OP_Rewind, 0, 0);
    let top = v.add_op2(OP_Rowid, 0, 1);
    v.add_op3(OP_Remainder, 9, 1, 2);
    let skip = v.add_op3(OP_If, 2, 0, 0);
    v.add_op3(OP_Column, 0, 1, 10);
    v.add_op2(OP_SCopy, 1, 11);
    v.add_op3(OP_IdxDelete, 1, 10, 2);
    v.add_op2(OP_Delete, 0, OPFLAG_NCHANGE as i32);
    let nx = v.add_op2(OP_Next, 0, top);
    let end = v.add_op2(OP_Halt, 0, 0);
    v.change_p2(rw, end);
    v.change_p2(skip, nx);
    let last = Cell::new(0);
    {
        let mut env = VdbeEnv {
            main: PagerRef::Write(&mut wp),
            vars: &[],
            last_insert_rowid: &last,
            func_host: None,
            row_changes: None,
            aux: Vec::new(),
        };
        let mut ex = VdbeExec::new(&v);
        assert_eq!(ex.step(&mut env).unwrap(), StepResult::Done);
        assert_eq!(ex.n_change, 150);
    }
    let rows = scan(&mut wp, troot);
    assert_eq!(rows.len(), 150);
    assert!(
        rows.iter()
            .all(|r| matches!(r[0], Value::Integer(i) if i % 2 == 1))
    );

    // Count on the index.
    let mut v = prog(10, 1);
    v.add_op2(OP_Init, 0, 1);
    v.add_op4(OP_OpenRead, 0, iroot, 0, kinfo(1, 1));
    v.add_op2(OP_Count, 0, 1);
    v.add_op2(OP_ResultRow, 1, 1);
    v.add_op2(OP_Halt, 0, 0);
    assert_eq!(run(&v, &mut wp), vec![vec![Value::Integer(150)]]);
}

#[test]
fn sorter_and_ephemeral() {
    let mut wp = mem_db();
    // Sort (x DESC) the values 3,1,2 carried with a payload column.
    let mut ki = KeyInfo::alloc(1, 1);
    ki.a_sort_flags[0] = crate::vm::schema::KEYINFO_ORDER_DESC;
    let mut v = prog(20, 3);
    v.add_op2(OP_Init, 0, 1);
    v.add_op4(OP_SorterOpen, 0, 2, 0, P4::KeyInfo(Rc::new(ki)));
    v.add_op3(OP_OpenPseudo, 1, 5, 2);
    v.add_op2(OP_OpenEphemeral, 2, 1);
    for x in [3, 1, 2, 2] {
        v.add_op2(OP_Integer, x, 1);
        v.add_op4(OP_String8, 0, 2, 0, P4::Static("p"));
        v.add_op3(OP_MakeRecord, 1, 2, 3);
        v.add_op2(OP_SorterInsert, 0, 3);
        v.add_op2(OP_NewRowid, 2, 4);
        v.add_op3(OP_Insert, 2, 3, 4);
    }
    v.add_op2(OP_Count, 2, 9);
    let srt = v.add_op2(OP_SorterSort, 0, 0);
    let top = v.add_op3(OP_SorterData, 0, 5, 1);
    v.add_op3(OP_Column, 1, 0, 6);
    v.add_op3(OP_Column, 1, 1, 7);
    v.add_op2(OP_SCopy, 9, 8);
    v.add_op2(OP_ResultRow, 6, 3);
    v.add_op2(OP_SorterNext, 0, top);
    let end = v.add_op2(OP_Halt, 0, 0);
    v.change_p2(srt, end);
    let rows = run(&v, &mut wp);
    let xs: Vec<Value> = rows.iter().map(|r| r[0].clone()).collect();
    assert_eq!(
        xs,
        vec![
            Value::Integer(3),
            Value::Integer(2),
            Value::Integer(2),
            Value::Integer(1)
        ]
    );
    assert_eq!(rows[0][1], Value::Text("p".into()));
    assert_eq!(rows[0][2], Value::Integer(4));
}

#[test]
fn coroutine_and_gosub() {
    // A coroutine yielding 1..=3, consumed by the main program.
    let mut v = prog(10, 0);
    v.add_op2(OP_Init, 0, 1);
    let init = v.add_op3(OP_InitCoroutine, 1, 0, 0);
    let co = v.current_addr();
    v.add_op2(OP_Integer, 1, 2);
    let l = v.add_op2(OP_Yield, 1, 0);
    v.add_op2(OP_AddImm, 2, 1);
    v.add_op2(OP_Integer, 3, 3);
    v.add_op3(OP_Le, 3, l, 2);
    v.add_op1(OP_EndCoroutine, 1);
    let main = v.current_addr();
    v.change_p2(init, main);
    v.change_p3(init, co);
    let y = v.add_op2(OP_Yield, 1, 0);
    v.add_op2(OP_ResultRow, 2, 1);
    v.add_op2(OP_Goto, 0, y);
    let end = v.add_op2(OP_Halt, 0, 0);
    v.change_p2(y, end);
    let mut wp = mem_db();
    assert_eq!(
        run(&v, &mut wp),
        vec![
            vec![Value::Integer(1)],
            vec![Value::Integer(2)],
            vec![Value::Integer(3)]
        ]
    );
}

/// A file database written by the interpreter passes sqlite3's
/// `PRAGMA integrity_check`.
#[cfg(feature = "std")]
#[test]
fn written_file_passes_integrity_check() {
    use crate::vfs::Vfs;
    extern crate std;
    let dir = std::env::temp_dir().join(alloc::format!(
        "graphitesql-vdbe-{}-{}",
        std::process::id(),
        line!()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.db");
    let _ = std::fs::remove_file(&path);
    let vfs = crate::vfs::std_file::StdVfs::new();
    let p = path.to_str().unwrap();
    let file = vfs
        .open(p, crate::vfs::OpenFlags::READ_WRITE_CREATE)
        .unwrap();
    let mut wp = WritePager::create(file, None, 4096).unwrap();
    let (troot, iroot) = create_schema(&mut wp);
    insert_rows(&mut wp, troot, iroot, 2000);
    wp.commit().unwrap();
    drop(wp);
    let out = std::process::Command::new("sqlite3")
        .arg(p)
        .arg("PRAGMA integrity_check; SELECT count(*), sum(a) FROM t; SELECT count(*) FROM t INDEXED BY i WHERE b > 'v5';")
        .output();
    let _ = std::fs::remove_dir_all(&dir);
    let Ok(out) = out else { return };
    let s = std::string::String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        s,
        "ok\n2000|2001000\n554\n",
        "stderr: {}",
        std::string::String::from_utf8_lossy(&out.stderr)
    );
}
