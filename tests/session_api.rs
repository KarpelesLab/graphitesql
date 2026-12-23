//! The changeset iterator, change groups (patchsets, schema, add_change, the
//! `change_*` builder), the rebaser and `changeset_apply_v2`/`_v3`, against
//! SQLite's session extension (`tests/session_api.c`, built from the
//! amalgamation in `$GRAPHITESQL_ORACLE_CACHE`, default
//! `~/.cache/graphitesql-oracle`; without it or a C compiler the oracle half
//! is skipped).
//!
//! Every streaming input logs its reads (`in <asked> <given>`) into the
//! same transcript as the output chunks and the callbacks, so the order of
//! the reads against them is compared too.

#![cfg(feature = "std")]

use graphitesql::session::{
    CHANGESETAPPLY_IGNORENOOP, CHANGESETAPPLY_INVERT, CHANGESETAPPLY_NOSAVEPOINT,
    CHANGESETAPPLY_NOUPDATELOOP, CHANGESETSTART_INVERT, config_strm_size,
};
use graphitesql::{
    ChangeOp, Changegroup, ChangesetIter, ConflictAction, ConflictType, Connection, Error, Rebaser,
    Value,
};
use std::cell::RefCell;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::Mutex;

/// The chunk size is process-wide.
static CHUNK: Mutex<()> = Mutex::new(());

type Log = Rc<RefCell<String>>;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// SQLite's result code for an error.
fn rc(e: &Error) -> i32 {
    match e {
        Error::Error(m) if m == "bad parameter or other API misuse" => 21,
        Error::Error(m) if m == "column index out of range" => 25,
        Error::Error(m) if m == "database schema has changed" => 17,
        e => e.code(),
    }
}

fn rc_of<T>(r: &graphitesql::Result<T>) -> i32 {
    r.as_ref().err().map_or(0, rc)
}

fn val(v: Option<Value>) -> String {
    match v {
        None => "-".into(),
        Some(Value::Null) => "n".into(),
        Some(Value::Integer(i)) => format!("i:{i}"),
        Some(Value::Real(r)) => format!("f:{:016x}", r.to_bits()),
        Some(Value::Text(t)) => format!("t:{}", hex(t.as_bytes())),
        Some(Value::Blob(b)) => format!("b:{}", hex(&b)),
    }
}

fn res_val(r: graphitesql::Result<Option<Value>>) -> String {
    match r {
        Ok(v) => val(v),
        Err(e) => format!("rc {}", rc(&e)),
    }
}

/// The oracle's `change()`.
fn change(out: &mut String, it: &ChangesetIter<'_>) {
    let info = it.op().unwrap();
    out.push_str(&format!(
        "op {} {} {} {} pk {}\n",
        info.table,
        info.column_count,
        info.op.code(),
        u8::from(info.indirect),
        hex(it.pk())
    ));
    for i in 0..=info.column_count {
        out.push_str(&format!(
            " old {i} {} new {i} {}\n",
            res_val(it.old_value(i)),
            res_val(it.new_value(i))
        ));
    }
    // The borrowed views agree with the owned values.
    for i in 0..info.column_count {
        if let (Ok(Some(r)), Ok(Some(v))) = (it.old(i), it.old_value(i)) {
            assert_eq!(r.to_owned(), v);
        }
        if let (Ok(Some(r)), Ok(Some(v))) = (it.new(i), it.new_value(i)) {
            assert_eq!(r.to_owned(), v);
        }
    }
}

/// An `xInput` over `data`, `step` bytes a call, logging each call.
fn reader(
    data: Vec<u8>,
    step: usize,
    log: Log,
) -> impl FnMut(&mut [u8]) -> graphitesql::Result<usize> {
    let mut pos = 0;
    move |buf: &mut [u8]| {
        let n = buf.len().min(step).min(data.len() - pos);
        buf[..n].copy_from_slice(&data[pos..pos + n]);
        pos += n;
        log.borrow_mut()
            .push_str(&format!("in {} {n}\n", buf.len()));
        Ok(n)
    }
}

fn writer(log: Log) -> impl FnMut(&[u8]) -> graphitesql::Result<()> {
    move |b: &[u8]| {
        log.borrow_mut().push_str(&format!("out {}\n", hex(b)));
        Ok(())
    }
}

fn oracle_bin() -> Option<PathBuf> {
    let cache = std::env::var_os("GRAPHITESQL_ORACLE_CACHE")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/graphitesql-oracle"))
        })?;
    let amalg = cache.join("sqlite-amalgamation-3550000");
    if !amalg.join("sqlite3.c").is_file() {
        return None;
    }
    let bin = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("session_api_oracle");
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/session_api.c");
    let fresh = |b: &PathBuf| {
        let (Ok(b), Ok(s)) = (std::fs::metadata(b), std::fs::metadata(&src)) else {
            return false;
        };
        b.modified().ok() >= s.modified().ok()
    };
    static BUILD: Mutex<()> = Mutex::new(());
    let _g = BUILD.lock().unwrap_or_else(|e| e.into_inner());
    if !fresh(&bin) {
        let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
        let tmp = bin.with_extension(format!("tmp{}", std::process::id()));
        let ok = Command::new(cc)
            .args([
                "-O0",
                "-DSQLITE_ENABLE_SESSION",
                "-DSQLITE_ENABLE_PREUPDATE_HOOK",
            ])
            .arg("-I")
            .arg(&amalg)
            .arg("-o")
            .arg(&tmp)
            .arg(&src)
            .arg(amalg.join("sqlite3.c"))
            .args(["-lpthread", "-lm"])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
        std::fs::rename(&tmp, &bin).ok()?;
    }
    Some(bin)
}

/// Compare with the oracle when there is one.
fn check(args: &[&str], got: &str) {
    let Some(bin) = oracle_bin() else {
        eprintln!("SQLite amalgamation or C compiler not found: oracle half skipped");
        return;
    };
    let out = Command::new(bin).args(args).output().unwrap();
    assert!(out.status.success(), "oracle failed: {args:?}");
    let want = String::from_utf8_lossy(&out.stdout);
    if std::env::var_os("SESSION_API_DEBUG").is_some() {
        eprintln!("{got}");
    }
    assert_eq!(got, want, "vs SQLite: {args:?}");
}

const SETUP: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c);\
    CREATE TABLE u(x TEXT PRIMARY KEY, y, z) WITHOUT ROWID;\
    CREATE TABLE w(p, q, r, PRIMARY KEY(q, p));\
    WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<40)\
    INSERT INTO t SELECT i, printf('row-%d-%s', i, hex(zeroblob(i%9))), i*1.5 FROM s;\
    WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<20)\
    INSERT INTO u SELECT printf('k%03d', i), i, zeroblob(2) FROM s;\
    INSERT INTO w VALUES(1,'a',NULL),(2,'b',x'00ff'),(3,'c',-7);";

const SQL: &str = "UPDATE t SET b = b || '!' WHERE a % 3 = 0;\
    DELETE FROM t WHERE a % 7 = 0;\
    WITH RECURSIVE s(i) AS (SELECT 200 UNION ALL SELECT i+1 FROM s WHERE i<215)\
    INSERT INTO t SELECT i, printf('new-%d', i), NULL FROM s;\
    UPDATE t SET c = 0.5 WHERE a BETWEEN 10 AND 20;\
    UPDATE u SET y = y * 2 WHERE y % 2 = 1;\
    DELETE FROM u WHERE y > 30;\
    INSERT INTO u VALUES('zz', 1, 2);\
    UPDATE w SET r = 'x' WHERE p = 2; DELETE FROM w WHERE p = 1;";

/// The changeset and patchset of `sql` run after `setup`.
fn record(setup: &str, sql: &str) -> (Vec<u8>, Vec<u8>) {
    let mut conn = Connection::open_memory().unwrap();
    conn.execute_batch(setup).unwrap();
    let s = conn.create_session();
    s.attach();
    conn.execute_batch(sql).unwrap();
    (
        conn.session_changeset(&s).unwrap(),
        conn.session_patchset(&s).unwrap(),
    )
}

// ---------------------------------------------------------------------------
// The iterator.
// ---------------------------------------------------------------------------

fn run_iter(data: &[u8], read: usize, flags: i32) -> String {
    let log: Log = Rc::default();
    let mut it = if read == 0 {
        ChangesetIter::start_v2(data, flags)
    } else {
        ChangesetIter::start_v2_strm(reader(data.to_vec(), read, log.clone()), flags)
    };
    let last = loop {
        match it.next() {
            Ok(true) => {
                let mut s = String::new();
                change(&mut s, &it);
                log.borrow_mut().push_str(&s);
            }
            Ok(false) => break 101,
            Err(e) => break rc(&e),
        }
    };
    let mut out = log.borrow().clone();
    out.push_str(&format!("next {last}\n"));
    out.push_str(&format!("finalize {}\n", rc_of(&it.finalize())));
    out
}

fn check_iter(data: &[u8], chunk: i32, read: usize, flags: i32) {
    config_strm_size(chunk);
    let got = run_iter(data, read, flags);
    check(
        &[
            "iter",
            &chunk.to_string(),
            &read.to_string(),
            &flags.to_string(),
            &hex(data),
        ],
        &got,
    );
}

#[test]
fn iterator_matches_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    let (cs, ps) = record(SETUP, SQL);
    for (chunk, read) in [
        (1024, 0),
        (64, 1),
        (333, 7),
        (1024, 1024),
        (1, 3),
        (100, 1000),
    ] {
        check_iter(&cs, chunk, read, 0);
        check_iter(&cs, chunk, read, CHANGESETSTART_INVERT);
        check_iter(&ps, chunk, read, 0);
        // A patchset cannot be inverted: corrupt at the first change.
        check_iter(&ps, chunk, read, CHANGESETSTART_INVERT);
    }
    config_strm_size(1024);
}

#[test]
fn iterator_corruption_matches_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    let (cs, ps) = record(SETUP, SQL);
    let mut cases: Vec<Vec<u8>> = vec![
        Vec::new(),
        cs[..cs.len() - 1].to_vec(),
        cs[..cs.len() / 2].to_vec(),
        cs[..3].to_vec(),
        // A change before any table header.
        cs[cs.iter().position(|b| *b == 0).unwrap() + 1..].to_vec(),
        // A zero-column table.
        vec![b'T', 0, b'x', 0, 18, 0],
        // An unknown op byte.
        {
            let mut v = cs.clone();
            let i = v.iter().position(|b| *b == 0).unwrap() + 1;
            v[i] = 7;
            v
        },
        // A changeset table followed by a patchset table.
        [&cs[..], &ps[..]].concat(),
        // An INSERT with an undefined field.
        vec![b'T', 2, 1, 0, b't', 0, 18, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0],
        // An unknown type byte reads as NULL in a decoded record.
        vec![b'T', 2, 1, 0, b't', 0, 18, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 9],
        // A huge text length.
        vec![b'T', 1, 1, b't', 0, 18, 0, 3, 0x8f, 0xff, 0xff, 0xff, 0x7f],
    ];
    for i in [10, 100, 400] {
        let mut v = cs.clone();
        v[i] ^= 0x5a;
        cases.push(v);
    }
    for data in &cases {
        for (chunk, read) in [(1024, 0), (16, 1), (1024, 5)] {
            check_iter(data, chunk, read, 0);
        }
    }
    config_strm_size(1024);
}

#[test]
fn iterator_api_misuse() {
    let (cs, _) = record(SETUP, SQL);
    let mut it = ChangesetIter::start(&cs);
    assert!(it.op().is_err());
    assert!(it.old(0).is_err());
    assert!(it.next().unwrap());
    let info = it.op().unwrap();
    assert_eq!(info.table, "t");
    assert!(it.conflict(0).is_err());
    assert!(it.fk_conflicts().is_err());
    assert_eq!(rc(&it.old(info.column_count).unwrap_err()), 25);
    while it.next().unwrap() {}
    assert!(it.finalize().is_ok());
    let mut it = ChangesetIter::start(&cs[..cs.len() - 2]);
    let e = loop {
        match it.next() {
            Ok(true) => {}
            Ok(false) => panic!("truncated changeset read to the end"),
            Err(e) => break e,
        }
    };
    assert!(matches!(e, Error::Corrupt(_)));
    assert!(it.next().is_err(), "the error is sticky");
    assert!(it.finalize().is_err());
}

/// A streaming iterator keeps only about a chunk of input, however long the
/// changeset.
#[test]
fn iterator_memory_is_bounded() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    config_strm_size(256);
    let (cs, _) = record(SETUP, SQL);
    let big: Vec<u8> = cs.iter().copied().cycle().take(cs.len() * 50).collect();
    let mut fed = 0usize;
    let mut pos = 0usize;
    let mut it = ChangesetIter::start_strm(|buf: &mut [u8]| {
        let n = buf.len().min(big.len() - pos);
        buf[..n].copy_from_slice(&big[pos..pos + n]);
        pos += n;
        fed += n;
        Ok(n)
    });
    let mut changes = 0;
    while it.next().unwrap() {
        changes += 1;
    }
    drop(it);
    assert_eq!(fed, big.len());
    assert!(changes > 1000);
    config_strm_size(1024);
}

// ---------------------------------------------------------------------------
// invert / rebase: input reads interleaved with output.
// ---------------------------------------------------------------------------

#[test]
fn invert_and_rebase_read_order_matches_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    let (cs, ps) = record(SETUP, SQL);
    let (remote, _) = record(
        SETUP,
        "UPDATE t SET b = 'remote' WHERE a < 30; DELETE FROM u;",
    );
    let mut local = Connection::open_memory().unwrap();
    local.execute_batch(SETUP).unwrap();
    local.execute_batch(SQL).unwrap();
    let rebase_blob = local
        .changeset_apply_rebase(&remote, |t| match t {
            ConflictType::Data | ConflictType::Conflict => ConflictAction::Replace,
            _ => ConflictAction::Omit,
        })
        .unwrap();
    for (chunk, read) in [(64, 1), (333, 7), (1024, 1024), (100, 50)] {
        config_strm_size(chunk);
        let c = chunk.to_string();
        let r = read.to_string();
        for data in [&cs, &ps] {
            let log: Log = Rc::default();
            let res = graphitesql::Changeset::invert_strm(
                reader(data.clone(), read, log.clone()),
                writer(log.clone()),
            );
            let got = format!("{}rc {}\n", log.borrow(), rc_of(&res));
            check(&["invert", &c, &r, &hex(data)], &got);
        }
        let mut rb = Rebaser::new();
        rb.configure(&rebase_blob).unwrap();
        for data in [&cs, &ps] {
            let log: Log = Rc::default();
            let res = rb.rebase_strm(reader(data.clone(), read, log.clone()), writer(log.clone()));
            let got = format!("configure 0\n{}rc {}\n", log.borrow(), rc_of(&res));
            check(&["rebase", &c, &r, &hex(&rebase_blob), &hex(data)], &got);
        }
    }
    config_strm_size(1024);
}

// ---------------------------------------------------------------------------
// Change groups.
// ---------------------------------------------------------------------------

/// Run the oracle's `group` command in graphitesql.
fn run_group(read: usize, cfg: i32, schema: &str, inputs: &[String]) -> String {
    let log: Log = Rc::default();
    let mut g = Changegroup::new();
    let p = g.config_patchset(cfg);
    log.borrow_mut()
        .push_str(&format!("config 0 {}\n", u8::from(p)));
    let mut db;
    if schema != "-" {
        db = Connection::open_memory().unwrap();
        db.execute_batch(schema).unwrap();
        let r = g.schema(&db, "main");
        log.borrow_mut()
            .push_str(&format!("schema {}\n", rc_of(&r)));
    }
    for inp in inputs {
        if let Some(h) = inp.strip_prefix('+') {
            let data = unhex(h);
            let mut it = ChangesetIter::start(&data);
            let r = g.add_change(&mut it);
            log.borrow_mut()
                .push_str(&format!("add_change before next {}\n", rc_of(&r)));
            let mut k = 0;
            while it.next().unwrap_or(false) {
                if k % 2 == 0 {
                    let r = g.add_change(&mut it);
                    log.borrow_mut()
                        .push_str(&format!("add_change {}\n", rc_of(&r)));
                }
                k += 1;
            }
        } else if read == 0 {
            let r = g.add(&unhex(inp));
            log.borrow_mut().push_str(&format!("add {}\n", rc_of(&r)));
        } else {
            let r = g.add_strm(reader(unhex(inp), read, log.clone()));
            log.borrow_mut().push_str(&format!("add {}\n", rc_of(&r)));
        }
    }
    let p = g.config_patchset(-1);
    log.borrow_mut()
        .push_str(&format!("patchset {}\n", u8::from(p)));
    let r = g.output_strm(writer(log.clone()));
    log.borrow_mut().push_str(&format!("rc {}\n", rc_of(&r)));

    log.borrow().clone()
}

fn check_group(chunk: i32, read: usize, cfg: i32, schema: &str, inputs: &[String]) {
    config_strm_size(chunk);
    let got = run_group(read, cfg, schema, inputs);
    let c = chunk.to_string();
    let r = read.to_string();
    let f = cfg.to_string();
    let mut args = vec!["group", &c, &r, &f, schema];
    args.extend(inputs.iter().map(String::as_str));
    check(&args, &got);
}

#[test]
fn changegroup_patchsets_match_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    let (cs1, ps1) = record(SETUP, SQL);
    let after = format!("{SETUP}{SQL}");
    let (cs2, ps2) = record(
        &after,
        "UPDATE t SET c = 'z' WHERE a < 25; DELETE FROM u WHERE x < 'k010';\
         INSERT INTO t VALUES(14, 'back', 1); DELETE FROM t WHERE a = 205;\
         UPDATE w SET r = 9 WHERE p = 2; INSERT INTO w VALUES(1, 'a', 'again');",
    );
    let (cs3, ps3) = record(SETUP, "DELETE FROM t WHERE a > 5; UPDATE u SET z = 1;");
    let (cs1, cs2, cs3) = (hex(&cs1), hex(&cs2), hex(&cs3));
    let (ps1, ps2, ps3) = (hex(&ps1), hex(&ps2), hex(&ps3));
    for (chunk, read) in [(1024, 0), (64, 3), (500, 1000)] {
        check_group(chunk, read, -1, "-", &[ps1.clone(), ps2.clone()]);
        check_group(
            chunk,
            read,
            -1,
            "-",
            &[ps2.clone(), ps1.clone(), ps3.clone()],
        );
        check_group(
            chunk,
            read,
            -1,
            "-",
            &[cs1.clone(), cs2.clone(), cs3.clone()],
        );
        // Mixing changesets and patchsets fails.
        check_group(chunk, read, -1, "-", &[cs1.clone(), ps2.clone()]);
        check_group(chunk, read, -1, "-", &[ps1.clone(), cs2.clone()]);
        // CONFIG_PATCHSET applies only while the group is empty.
        check_group(chunk, read, 1, "-", &[ps1.clone(), ps2.clone()]);
        check_group(chunk, read, 1, "-", std::slice::from_ref(&cs1));
        check_group(chunk, read, 0, "-", std::slice::from_ref(&ps1));
    }
    config_strm_size(1024);
}

#[test]
fn changegroup_add_change_matches_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    let (cs1, ps1) = record(SETUP, SQL);
    let (cs2, _) = record(SETUP, "UPDATE t SET c = 7 WHERE a < 9;");
    config_strm_size(1024);
    check_group(
        1024,
        0,
        -1,
        "-",
        &[
            format!("+{}", hex(&cs1)),
            hex(&cs2),
            format!("+{}", hex(&cs2)),
        ],
    );
    check_group(1024, 0, -1, "-", &[format!("+{}", hex(&ps1))]);
    // An inverting iterator cannot feed a group.
    let mut g = Changegroup::new();
    let mut it = ChangesetIter::start_v2(&cs1, CHANGESETSTART_INVERT);
    assert!(it.next().unwrap());
    assert!(g.add_change(&mut it).is_err());
}

#[test]
fn changegroup_schema_matches_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    // Changesets recorded before and after ALTER TABLE ADD COLUMN.
    let base = "CREATE TABLE t(a INTEGER PRIMARY KEY, b);\
        CREATE TABLE n(x, y);\
        INSERT INTO t VALUES(1, 'one'), (2, 'two'), (3, 'three');";
    let (old1, oldp) = record(
        base,
        "INSERT INTO t VALUES(4, 'four'); UPDATE t SET b = 'TWO' WHERE a = 2;\
         DELETE FROM t WHERE a = 3;",
    );
    let wide = format!(
        "{base} ALTER TABLE t ADD COLUMN c DEFAULT 'dflt';\
         ALTER TABLE t ADD COLUMN d DEFAULT 3.5; ALTER TABLE t ADD COLUMN e;"
    );
    let (new1, newp) = record(
        &wide,
        "INSERT INTO t VALUES(5, 'five', 'c5', 4, x'01'); UPDATE t SET c = 'x' WHERE a = 1;\
         DELETE FROM t WHERE a = 2;",
    );
    let (old1, new1, oldp, newp) = (hex(&old1), hex(&new1), hex(&oldp), hex(&newp));
    for read in [0, 5] {
        check_group(1024, read, -1, &wide, &[old1.clone(), new1.clone()]);
        check_group(1024, read, -1, &wide, &[new1.clone(), old1.clone()]);
        check_group(1024, read, -1, &wide, &[oldp.clone(), newp.clone()]);
        // Without the schema the shapes disagree.
        check_group(1024, read, -1, "-", &[old1.clone(), new1.clone()]);
        // A table the schema lacks, and a narrower schema.
        check_group(
            1024,
            read,
            -1,
            "CREATE TABLE z(a PRIMARY KEY);",
            std::slice::from_ref(&old1),
        );
        check_group(1024, read, -1, base, std::slice::from_ref(&new1));
        // A primary key in another column.
        check_group(
            1024,
            read,
            -1,
            "CREATE TABLE t(a, b PRIMARY KEY, c, d, e);",
            std::slice::from_ref(&old1),
        );
    }
    // schema() after changes were added, or twice, is a misuse.
    let mut db = Connection::open_memory().unwrap();
    db.execute_batch(&wide).unwrap();
    let mut g = Changegroup::new();
    g.schema(&db, "main").unwrap();
    assert_eq!(rc(&g.schema(&db, "main").unwrap_err()), 21);
    let mut g = Changegroup::new();
    g.add(&unhex(&old1)).unwrap();
    assert_eq!(rc(&g.schema(&db, "main").unwrap_err()), 21);
}

/// Run the oracle's `build` command in graphitesql.
fn run_build(cfg: i32, schema: &str, seed: &str, cmds: &[&str]) -> String {
    let mut out = String::new();
    let mut g = Changegroup::new();
    g.config_patchset(cfg);
    let mut db;
    if schema != "-" {
        db = Connection::open_memory().unwrap();
        db.execute_batch(schema).unwrap();
        out.push_str(&format!("schema {}\n", rc_of(&g.schema(&db, "main"))));
    }
    if seed != "-" {
        out.push_str(&format!("add {}\n", rc_of(&g.add(&unhex(seed)))));
    }
    for cmd in cmds {
        let f: Vec<&str> = cmd.splitn(4, ':').collect();
        let int = |i: usize| f[i].parse::<i64>().unwrap();
        let col = |i: usize| f[i].parse::<usize>().unwrap();
        let new = |i: usize| f[i] != "0";
        let r = match f[0] {
            "begin" => {
                let op = match int(1) {
                    18 => ChangeOp::Insert,
                    23 => ChangeOp::Update,
                    _ => ChangeOp::Delete,
                };
                g.change_begin(op, f[2], f[3] != "0")
            }
            "int" => g.change_int64(new(1), col(2), int(3)),
            "null" => g.change_null(new(1), col(2)),
            "real" => g.change_double(new(1), col(2), f[3].parse().unwrap()),
            "text" => g.change_text(new(1), col(2), f[3]),
            "blob" => g.change_blob(new(1), col(2), &unhex(f[3])),
            _ => g.change_finish(f[1] != "0"),
        };
        let msg = match &r {
            Err(Error::Error(m)) if m.starts_with("no such table") || m.starts_with("invalid") => {
                format!(" {m}")
            }
            _ => String::new(),
        };
        out.push_str(&format!("{} {}{msg}\n", f[0], rc_of(&r)));
    }
    match g.output() {
        Ok(b) => out.push_str(&format!("out {}\n", hex(&b))),
        Err(e) => out.push_str(&format!("rc {}\n", rc(&e))),
    }
    out
}

fn check_build(cfg: i32, schema: &str, seed: &str, cmds: &[&str]) {
    let got = run_build(cfg, schema, seed, cmds);
    let f = cfg.to_string();
    let mut args = vec!["build", &f, schema, seed];
    args.extend_from_slice(cmds);
    check(&args, &got);
}

#[test]
fn changegroup_change_builder_matches_sqlite() {
    let schema = "CREATE TABLE t(a INTEGER PRIMARY KEY, b, c);\
        CREATE TABLE k(x, y, z, PRIMARY KEY(z, x));\
        CREATE TABLE r(v, w);";
    let (seed, pseed) = record(
        schema,
        "INSERT INTO t VALUES(1, 2, 3); INSERT INTO k VALUES(1, 2, 3);",
    );
    let (seed, pseed) = (hex(&seed), hex(&pseed));
    let full = [
        "begin:18:t:0",
        "int:1:0:10",
        "text:1:1:hello",
        "real:1:2:2.5",
        "finish:0",
        "begin:23:t:1",
        "int:0:0:1",
        "int:0:1:2",
        "int:1:1:20",
        "finish:0",
        "begin:9:k:0",
        "int:0:0:1",
        "null:0:1",
        "blob:0:2:00ff",
        "finish:0",
        "begin:18:t:0",
        "int:1:0:11",
        "finish:0",
        "begin:18:t:0",
        "finish:1",
        "begin:23:t:0",
        "null:0:0",
        "finish:0",
        "begin:23:t:0",
        "int:0:0:5",
        "int:1:0:5",
        "finish:0",
        "begin:23:t:0",
        "int:0:0:5",
        "int:1:2:9",
        "finish:0",
        "begin:9:t:0",
        "int:0:0:6",
        "finish:0",
        "begin:18:nosuch:0",
        "int:1:0:1",
        "begin:18:t:0",
        "begin:18:t:0",
        "int:0:0:1",
        "int:1:3:1",
        "finish:1",
        "finish:0",
        "begin:18:r:0",
        "int:1:0:1",
        "int:1:1:2",
        "int:1:2:3",
        "finish:0",
    ];
    check_build(-1, "-", &seed, &full);
    check_build(-1, schema, "-", &full);
    check_build(-1, schema, &seed, &full);
    check_build(1, schema, "-", &full);
    check_build(1, "-", &pseed, &full);
    check_build(-1, "-", "-", &full);
}

// ---------------------------------------------------------------------------
// changeset_apply_v2 / _v3.
// ---------------------------------------------------------------------------

const DUMP: &str = "SELECT 't', quote(a), quote(b), quote(c) FROM t ORDER BY a;\
    SELECT 'u', quote(x), quote(y), quote(z) FROM u ORDER BY x;\
    SELECT 'w', quote(p), quote(q), quote(r) FROM w ORDER BY p, q;";

fn dump(conn: &Connection, sql: &str) -> String {
    let mut out = String::new();
    for q in sql.split(';').filter(|q| !q.trim().is_empty()) {
        let Ok(res) = conn.query(q) else {
            out.push_str("dump 1\n");
            return out;
        };
        for row in res.rows {
            let f: Vec<String> = row
                .iter()
                .map(|v| match v {
                    Value::Text(t) => t.to_string(),
                    v => panic!("{v:?}"),
                })
                .collect();
            out.push_str(&format!("row {}\n", f.join("|")));
        }
    }
    out.push_str("dump 0\n");
    out
}

struct Apply<'a> {
    chunk: i32,
    read: usize,
    flags: i32,
    setup: &'a str,
    data: &'a [u8],
    dump: &'a str,
    policy: &'a str,
    skip: &'a str,
    v3: bool,
}

fn run_apply(a: &Apply<'_>) -> String {
    config_strm_size(a.chunk);
    let log: Log = Rc::default();
    let mut conn = Connection::open_memory().unwrap();
    if a.setup != "-" {
        conn.execute_batch(a.setup).unwrap();
    }
    let pol: Vec<char> = a.policy.chars().collect();
    let conflict = |t: ConflictType, it: &ChangesetIter<'_>| {
        let mut s = format!("conflict {}\n", t.code());
        if t == ConflictType::ForeignKey {
            let r = it.fk_conflicts();
            s.push_str(&format!(" fk {} {}\n", rc_of(&r), r.unwrap_or(-1)));
        } else {
            change(&mut s, it);
            s.push_str(" row");
            for i in 0..it.op().unwrap().column_count {
                s.push(' ');
                match it.conflict(i) {
                    Ok(v) => s.push_str(&val(Some(v.clone()))),
                    Err(e) => s.push_str(&format!("rc {}", rc(&e))),
                }
            }
            s.push('\n');
        }
        log.borrow_mut().push_str(&s);
        match pol[t.code() as usize - 1] {
            'R' => ConflictAction::Replace,
            'A' => ConflictAction::Abort,
            _ => ConflictAction::Omit,
        }
    };
    let skip: Vec<&str> = a.skip.split(',').collect();
    let filter2 = |tab: &str| {
        log.borrow_mut().push_str(&format!("filter {tab}\n"));
        !skip.contains(&tab)
    };
    let mut ncall = 0;
    let filter3 = |it: &ChangesetIter<'_>| {
        let info = it.op().unwrap();
        ncall += 1;
        log.borrow_mut()
            .push_str(&format!("filter3 {} {}\n", info.table, info.op.code()));
        match a.skip.strip_prefix('#') {
            Some(n) => ncall % n.parse::<i32>().unwrap() != 0,
            None => true,
        }
    };
    let res = match (a.read, a.v3) {
        (0, false) => conn.changeset_apply_v2(a.data, filter2, conflict, a.flags),
        (0, true) => conn.changeset_apply_v3(a.data, filter3, conflict, a.flags),
        (n, false) => conn.changeset_apply_v2_strm(
            reader(a.data.to_vec(), n, log.clone()),
            filter2,
            conflict,
            a.flags,
        ),
        (n, true) => conn.changeset_apply_v3_strm(
            reader(a.data.to_vec(), n, log.clone()),
            filter3,
            conflict,
            a.flags,
        ),
    };
    let mut out = log.borrow().clone();
    out.push_str(&format!("rc {}\n", rc_of(&res)));
    if let Ok(r) = &res {
        out.push_str(&format!("rebase {}\n", hex(r)));
    }
    out.push_str(&dump(&conn, a.dump));
    let ok = conn
        .query("PRAGMA integrity_check")
        .unwrap()
        .rows
        .first()
        .map(|r| r[0].clone());
    assert_eq!(ok, Some(Value::Text("ok".into())));
    out
}

fn check_apply(a: Apply<'_>) {
    let got = run_apply(&a);
    check(
        &[
            "apply",
            &a.chunk.to_string(),
            &a.read.to_string(),
            &a.flags.to_string(),
            a.setup,
            &hex(a.data),
            a.dump,
            a.policy,
            a.skip,
            if a.v3 { "1" } else { "0" },
        ],
        &got,
    );
}

fn apply(setup: &str, data: &[u8], policy: &str) -> Apply<'static> {
    Apply {
        chunk: 1024,
        read: 0,
        flags: 0,
        setup: Box::leak(setup.to_string().into_boxed_str()),
        data: Box::leak(data.to_vec().into_boxed_slice()),
        dump: DUMP,
        policy: Box::leak(policy.to_string().into_boxed_str()),
        skip: "-",
        v3: false,
    }
}

#[test]
fn apply_v2_matches_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    let (cs, ps) = record(SETUP, SQL);
    let conflicting = format!(
        "{SETUP} UPDATE t SET b = 'mine' WHERE a < 15; DELETE FROM t WHERE a = 30;\
         INSERT INTO t VALUES(203, 'clash', 0); UPDATE u SET y = -1 WHERE x = 'k003';\
         DELETE FROM w WHERE p = 2;"
    );
    for data in [&cs, &ps] {
        for policy in [
            "OOAAA", "OOOOO", "ROROO", "RORAA", "AOOOO", "OOAOO", "RRRRR",
        ] {
            check_apply(apply(&conflicting, data, policy));
        }
        for (chunk, read) in [(64, 1), (333, 7), (1024, 4096)] {
            let mut a = apply(&conflicting, data, "ROROO");
            a.chunk = chunk;
            a.read = read;
            check_apply(a);
        }
        // Filters.
        let mut a = apply(&conflicting, data, "ROROO");
        a.skip = "u,w";
        check_apply(a);
        let mut a = apply(&conflicting, data, "ROROO");
        a.v3 = true;
        a.skip = "#3";
        check_apply(a);
        let mut a = apply(&conflicting, data, "ROROO");
        a.v3 = true;
        a.read = 5;
        a.chunk = 100;
        a.skip = "#2";
        check_apply(a);
    }
    // Flags: INVERT (applying the inverse onto the changed database),
    // IGNORENOOP, NOSAVEPOINT with an abort part way.
    let after = format!("{SETUP}{SQL} UPDATE t SET b = 'later' WHERE a = 3;");
    for flags in [
        CHANGESETAPPLY_INVERT,
        CHANGESETAPPLY_INVERT | CHANGESETAPPLY_IGNORENOOP,
    ] {
        let mut a = apply(&after, &cs, "ROROO");
        a.flags = flags;
        check_apply(a);
    }
    let mut a = apply(&after, &cs, "OOOOO");
    a.flags = CHANGESETAPPLY_IGNORENOOP;
    check_apply(a);
    let mut a = apply(&conflicting, &cs, "OOAAA");
    a.flags = CHANGESETAPPLY_NOSAVEPOINT;
    check_apply(a);
    // Tables missing, narrower, wider or keyed differently.
    let shapes = "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c, extra DEFAULT 5);\
        CREATE TABLE u(x TEXT, y, z, PRIMARY KEY(x, y));\
        CREATE TABLE w(p, q);";
    check_apply(apply(shapes, &cs, "ROROO"));
    check_apply(apply("-", &cs, "ROROO"));
    config_strm_size(1024);
}

#[test]
fn apply_constraint_retries_match_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    // Swapping UNIQUE values between rows needs the random-value loop.
    let setup = "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT UNIQUE, c);\
        CREATE TABLE u(x TEXT PRIMARY KEY, y UNIQUE, z) WITHOUT ROWID;\
        CREATE TABLE w(p, q, r, PRIMARY KEY(q, p));\
        INSERT INTO t VALUES(1, 'one', 1), (2, 'two', 2), (3, 'three', 3), (4, 'four', 4);\
        INSERT INTO u VALUES('a', 1, 0), ('b', 2, 0), ('c', 3, 0);";
    let (cs, ps) = record(
        setup,
        "UPDATE t SET b = 'tmp' WHERE a = 1; UPDATE t SET b = 'one' WHERE a = 2;\
         UPDATE t SET b = 'two' WHERE a = 1;\
         DELETE FROM t WHERE a = 3; INSERT INTO t VALUES(5, 'three', 5);\
         UPDATE u SET y = 9 WHERE x = 'a'; UPDATE u SET y = 1 WHERE x = 'b';\
         UPDATE u SET y = 2 WHERE x = 'a';",
    );
    for data in [&cs, &ps] {
        for flags in [0, CHANGESETAPPLY_NOUPDATELOOP] {
            for policy in ["OOOOO", "OOAAA", "OORRO"] {
                let mut a = apply(setup, data, policy);
                a.flags = flags;
                check_apply(a);
            }
        }
    }
    // A constraint no retry can fix: reported as CONSTRAINT at the end.
    let blocked =
        format!("{setup} INSERT INTO t VALUES(9, 'tmp', 0); INSERT INTO t VALUES(8, 'four2', 0);");
    let (cs2, _) = record(
        setup,
        "UPDATE t SET b = 'four2' WHERE a = 4; INSERT INTO t VALUES(10, 'tmp', 1);",
    );
    for policy in ["OOOOO", "OOOAO"] {
        check_apply(apply(&blocked, &cs2, policy));
    }
    config_strm_size(1024);
}

#[test]
fn apply_foreign_keys_match_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    let schema = "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c);\
        CREATE TABLE u(x TEXT PRIMARY KEY, y, z REFERENCES t(a)) WITHOUT ROWID;\
        CREATE TABLE w(p, q, r, PRIMARY KEY(q, p));";
    let base = format!("{schema} INSERT INTO t VALUES(1, 'x', 0);");
    let (cs, _) = record(
        &base,
        "INSERT INTO t VALUES(2, 'y', 0); INSERT INTO u VALUES('k', 1, 2);",
    );
    let target = format!("PRAGMA foreign_keys = ON; {schema} INSERT INTO t VALUES(1, 'x', 0);");
    // The parent row is filtered out: the child violates its key.
    for policy in ["OOOOO", "OOOOA"] {
        let mut a = apply(&target, &cs, policy);
        a.v3 = true;
        a.skip = "#2";
        check_apply(a);
        let mut a = apply(&target, &cs, policy);
        a.skip = "t";
        check_apply(a);
    }
    check_apply(apply(&target, &cs, "OOOOA"));
    config_strm_size(1024);
}

/// `SQLITE_CHANGESETAPPLY_FKNOACTION`: while the changeset is applied the
/// foreign-key actions (CASCADE, SET NULL, SET DEFAULT, RESTRICT) behave as
/// NO ACTION, so the orphaned children are left in place and counted as
/// violations for the FOREIGN_KEY conflict.
#[test]
fn apply_fknoaction_matches_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    let parent = "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c);";
    let base = format!("{parent} INSERT INTO t VALUES(1, 'x', 0), (2, 'y', 0), (3, 'z', 0);");
    let (del, _) = record(&base, "DELETE FROM t WHERE a < 3;");
    let (upd, _) = record(
        &base,
        "UPDATE t SET a = 10 WHERE a = 1; UPDATE t SET b = 'q';",
    );
    let dump_sql = "SELECT 't', quote(a), quote(b), quote(c) FROM t ORDER BY a;\
        SELECT 'u', quote(x), quote(y), quote(z) FROM u ORDER BY x;\
        SELECT 'f', quote(foreign_keys) FROM pragma_foreign_keys;\
        SELECT 'd', quote(defer_foreign_keys) FROM pragma_defer_foreign_keys;";
    for action in [
        "ON DELETE CASCADE ON UPDATE CASCADE",
        "ON DELETE SET NULL ON UPDATE SET NULL",
        "ON DELETE SET DEFAULT ON UPDATE SET DEFAULT",
        "ON DELETE RESTRICT ON UPDATE RESTRICT",
        "",
        "ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED",
    ] {
        let target = format!(
            "PRAGMA foreign_keys = ON; {parent}\
             CREATE TABLE u(x TEXT PRIMARY KEY, y, z DEFAULT 3 REFERENCES t(a) {action}) WITHOUT ROWID;\
             INSERT INTO t VALUES(1, 'x', 0), (2, 'y', 0), (3, 'z', 0);\
             INSERT INTO u VALUES('k', 1, 1), ('l', 2, 1), ('m', 3, 2), ('n', 4, 3);"
        );
        for cs in [&del, &upd] {
            for flags in [0, 8, 8 | 1] {
                for policy in ["OOOOO", "OOOOA"] {
                    check_apply(Apply {
                        flags,
                        dump: dump_sql,
                        ..apply(&target, cs, policy)
                    });
                }
            }
        }
    }
    // The switch only lasts for the apply: a later DELETE cascades again.
    let target = format!(
        "PRAGMA foreign_keys = ON; {parent}\
         CREATE TABLE u(x TEXT PRIMARY KEY, y, z REFERENCES t(a) ON DELETE CASCADE) WITHOUT ROWID;\
         INSERT INTO t VALUES(1, 'x', 0), (2, 'y', 0), (3, 'z', 0);\
         INSERT INTO u VALUES('k', 1, 1), ('m', 3, 3);"
    );
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(&target).unwrap();
    c.changeset_apply_v2(&del, |_| true, |_, _| ConflictAction::Omit, 8)
        .unwrap();
    c.execute_batch("DELETE FROM t WHERE a = 3").unwrap();
    assert_eq!(
        dump(&c, "SELECT x FROM u ORDER BY x"),
        dump(&c, "SELECT 'k'")
    );
    config_strm_size(1024);
}

/// The old one-argument handler forms still work, as wrappers of the port.
#[test]
fn apply_wrappers_agree() {
    let (cs, _) = record(SETUP, SQL);
    let base = format!("{SETUP} UPDATE t SET b = 'mine' WHERE a < 15;");
    let mut a = Connection::open_memory().unwrap();
    a.execute_batch(&base).unwrap();
    let ra = a
        .changeset_apply_rebase(&cs, |_| ConflictAction::Replace)
        .unwrap();
    let mut b = Connection::open_memory().unwrap();
    b.execute_batch(&base).unwrap();
    let rb = b
        .changeset_apply_v2(&cs, |_| true, |_, _| ConflictAction::Replace, 0)
        .unwrap();
    assert_eq!(ra, rb);
    assert_eq!(dump(&a, DUMP), dump(&b, DUMP));
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(&base).unwrap();
    c.changeset_apply(&cs).unwrap();
}

// ---------------------------------------------------------------------------
// The session object: attach order, filters, enable, indirect,
// OBJCONFIG_SIZE / _ROWID, changeset_size, several sessions, diff.
// ---------------------------------------------------------------------------

fn run_session(cmds: &[&str]) -> String {
    let log: Log = Rc::default();
    let mut conn = Connection::open_memory().unwrap();
    let mut sessions: Vec<Option<graphitesql::Session>> = (0..10).map(|_| None).collect();
    let push = |s: String| log.borrow_mut().push_str(&s);
    for cmd in cmds {
        let (op, rest) = cmd.split_once(':').unwrap_or((cmd, ""));
        if op == "sql" {
            let r = conn.execute_batch(rest);
            push(format!("sql {}\n", rc_of(&r)));
            continue;
        }
        let (n, arg) = rest.split_once(':').unwrap_or((rest, ""));
        let n: usize = n.parse().unwrap();
        match op {
            "create" => {
                sessions[n] = Some(if arg.is_empty() {
                    conn.create_session()
                } else {
                    conn.create_session_db(arg)
                });
                push("create 0\n".into());
            }
            "delete" => sessions[n] = None,
            _ => {
                let s = sessions[n].as_ref().unwrap();
                match op {
                    "attach" => {
                        if arg == "*" {
                            s.attach();
                        } else {
                            s.attach_table(arg);
                        }
                        push("attach 0\n".into());
                    }
                    "filter" => {
                        let allow: Vec<String> = arg.split(',').map(String::from).collect();
                        let log = log.clone();
                        s.table_filter(move |t| {
                            log.borrow_mut().push_str(&format!("tfilter {t}\n"));
                            allow.iter().any(|a| a == t)
                        });
                    }
                    "enable" => {
                        let v = s.enable(arg.parse().unwrap());
                        push(format!("enable {}\n", u8::from(v)));
                    }
                    "indirect" => {
                        let v: i32 = arg.parse().unwrap();
                        let r = if v >= 0 {
                            s.set_indirect(v != 0)
                        } else {
                            s.is_indirect()
                        };
                        push(format!("indirect {}\n", u8::from(r)));
                    }
                    "size" | "rowid" => {
                        let v: i32 = arg.parse().unwrap();
                        let f = |v| {
                            if op == "size" {
                                s.config_size(v)
                            } else {
                                s.config_rowid(v)
                            }
                        };
                        let r = f(v);
                        let cur = f(-1).unwrap();
                        push(format!("{op} {} {}\n", rc_of(&r), u8::from(cur)));
                    }
                    "cs" => {
                        let c = conn.session_changeset(s);
                        push(format!(
                            "changeset {} {}\n",
                            rc_of(&c),
                            hex(&c.unwrap_or_default())
                        ));
                        let p = conn.session_patchset(s);
                        push(format!(
                            "patchset {} {}\n",
                            rc_of(&p),
                            hex(&p.unwrap_or_default())
                        ));
                        push(format!("isempty {}\n", u8::from(s.is_empty())));
                        push(format!("changeset_size {}\n", s.changeset_size()));
                        // Streaming gives the same bytes.
                        let mut v = Vec::new();
                        let r = conn.session_changeset_strm(s, |b| {
                            v.extend_from_slice(b);
                            Ok(())
                        });
                        match conn.session_changeset(s) {
                            Ok(c) => assert_eq!((r.unwrap(), v), ((), c)),
                            Err(e) => assert_eq!(rc_of(&r), rc(&e)),
                        }
                    }
                    "diff" => {
                        let (db, tab) = arg.split_once(':').unwrap();
                        let r = conn.session_diff(s, db, tab);
                        let line = match &r {
                            Ok(()) => "diff 0\n".to_string(),
                            Err(Error::Error(m)) => format!("diff 17 {m}\n"),
                            Err(e) => format!("diff {}\n", rc(e)),
                        };
                        push(line);
                    }
                    other => panic!("{other}"),
                }
            }
        }
    }

    log.borrow().clone()
}

fn check_session(cmds: &[&str]) {
    let got = run_session(cmds);
    let mut args = vec!["session"];
    args.extend_from_slice(cmds);
    check(&args, &got);
}

const SCHEMA3: &str = "sql:CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c);\
    CREATE TABLE u(x TEXT PRIMARY KEY, y, z) WITHOUT ROWID;\
    CREATE TABLE w(p, q, r, PRIMARY KEY(q, p));\
    CREATE TABLE n(v, w);\
    INSERT INTO t VALUES(1, 'one', 1.5), (2, 'two', NULL), (3, 'three', x'01');\
    INSERT INTO u VALUES('a', 1, 2), ('b', 3, 4);\
    INSERT INTO w VALUES(1, 'x', 0), (2, 'y', 0);\
    INSERT INTO n VALUES(1, 2), (3, 4);";

const WRITES: &str = "sql:INSERT INTO t VALUES(4, 'four', 4); UPDATE t SET b = 'TWO' WHERE a = 2;\
    DELETE FROM t WHERE a = 3; INSERT INTO u VALUES('c', 5, 6); UPDATE u SET z = 0 WHERE x = 'a';\
    DELETE FROM w WHERE p = 1; UPDATE w SET r = 'r' WHERE p = 2;\
    INSERT INTO n VALUES(5, 6); UPDATE n SET w = 0 WHERE v = 1; DELETE FROM n WHERE v = 3;";

#[test]
fn session_attach_order_filter_enable_match_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    config_strm_size(1024);
    // Named tables come in attach order, then auto-attached ones.
    check_session(&[
        SCHEMA3,
        "create:0",
        "attach:0:W",
        "attach:0:*",
        "attach:0:w",
        WRITES,
        "cs:0",
    ]);
    check_session(&[
        SCHEMA3,
        "create:0",
        "attach:0:u",
        "attach:0:t",
        WRITES,
        "cs:0",
    ]);
    // A filter decides on each table's first write.
    check_session(&[SCHEMA3, "create:0", "filter:0:t,w", WRITES, WRITES, "cs:0"]);
    check_session(&[
        SCHEMA3,
        "create:0",
        "attach:0:u",
        "filter:0:t",
        WRITES,
        "cs:0",
    ]);
    // Disabled while some writes run; indirect mode for others.
    check_session(&[
        SCHEMA3,
        "create:0",
        "attach:0:*",
        "enable:0:-1",
        "sql:INSERT INTO t VALUES(10, 'ten', 0)",
        "enable:0:0",
        "sql:INSERT INTO t VALUES(11, 'eleven', 0); UPDATE t SET c = 9 WHERE a = 1",
        "enable:0:1",
        "indirect:0:-1",
        "indirect:0:1",
        "sql:INSERT INTO t VALUES(12, 'twelve', 0); UPDATE t SET c = 8 WHERE a = 1",
        "indirect:0:0",
        "sql:UPDATE t SET c = 7 WHERE a = 12",
        "cs:0",
    ]);
    // Two sessions at once, and one deleted part way.
    check_session(&[
        SCHEMA3,
        "create:0",
        "create:1",
        "attach:0:t",
        "attach:1:*",
        WRITES,
        "create:2",
        "attach:2:*",
        "delete:1",
        "sql:UPDATE t SET b = 'again' WHERE a = 1",
        "cs:0",
        "cs:2",
    ]);
}

#[test]
fn session_size_and_rowid_match_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    config_strm_size(1024);
    check_session(&[
        SCHEMA3,
        "create:0",
        "size:0:-1",
        "size:0:1",
        "rowid:0:1",
        "attach:0:*",
        WRITES,
        "size:0:0",
        "rowid:0:0",
        "cs:0",
        "sql:UPDATE t SET b = 'four!' WHERE a = 4; UPDATE t SET c = x'00ff' WHERE a = 2;\
         UPDATE t SET a = 40 WHERE a = 4; DELETE FROM t WHERE a = 1;\
         UPDATE n SET v = 'text' WHERE rowid = 1; UPDATE n SET rowid = 9 WHERE v = 5;",
        "cs:0",
    ]);
    // Size without rowid keys; tables without a key still count their
    // header once written.
    check_session(&[
        SCHEMA3,
        "create:0",
        "size:0:1",
        "attach:0:*",
        WRITES,
        "cs:0",
        "sql:UPDATE u SET y = 'yy' WHERE x = 'c'; UPDATE u SET y = 5 WHERE x = 'c';\
         DELETE FROM u WHERE x = 'b'; INSERT INTO u VALUES('b', 1, 1); UPDATE w SET p = 9 WHERE p = 2;",
        "cs:0",
    ]);
    // Rowid keys alone.
    check_session(&[
        SCHEMA3,
        "create:0",
        "rowid:0:1",
        "attach:0:n",
        WRITES,
        "sql:INSERT INTO n(rowid, v, w) VALUES(100, 'a', 'b'); DELETE FROM n WHERE rowid = 100",
        "cs:0",
    ]);
}

#[test]
fn session_diff_matches_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    config_strm_size(1024);
    let aux = "sql:ATTACH ':memory:' AS aux;\
        CREATE TABLE aux.t(a INTEGER PRIMARY KEY, b TEXT, c);\
        CREATE TABLE aux.u(x TEXT PRIMARY KEY, y, z) WITHOUT ROWID;\
        CREATE TABLE aux.w(p, q, r, PRIMARY KEY(q, p));\
        CREATE TABLE aux.n(v, w);\
        CREATE TABLE aux.bad(a PRIMARY KEY, b);\
        CREATE TABLE aux.bad2(a, b PRIMARY KEY);\
        INSERT INTO aux.t VALUES(1, 'one', 1.5), (2, 'deux', NULL), (9, 'nine', 9);\
        INSERT INTO aux.u VALUES('a', 1, 2), ('z', 0, 0);\
        INSERT INTO aux.w VALUES(2, 'y', 1), (7, 'q', 7);\
        INSERT INTO aux.n VALUES(1, 2), (8, 8);";
    let more = "sql:CREATE TABLE bad(a PRIMARY KEY, b, c); CREATE TABLE bad2(a PRIMARY KEY, b);";
    check_session(&[
        SCHEMA3,
        more,
        aux,
        "create:0",
        "diff:0:aux:t",
        "diff:0:aux:u",
        "diff:0:aux:w",
        "diff:0:aux:n",
        "diff:0:aux:bad",
        "diff:0:aux:bad2",
        "diff:0:aux:missing",
        "diff:0:nosuchdb:t",
        "cs:0",
        "sql:UPDATE t SET b = 'later' WHERE a = 2",
        "cs:0",
    ]);
    check_session(&[
        SCHEMA3,
        aux,
        "create:0",
        "rowid:0:1",
        "size:0:1",
        "attach:0:w",
        "diff:0:aux:n",
        "diff:0:aux:t",
        "cs:0",
    ]);
    check_session(&[
        SCHEMA3,
        aux,
        "create:0",
        "filter:0:u",
        "diff:0:aux:t",
        "diff:0:aux:u",
        "cs:0",
    ]);
}

/// `sqlite_stat1` is recorded with (tbl, idx) as its key, a NULL idx as a
/// zero-length blob, and applied through its special statements; written
/// with plain DML and by ANALYZE (whose inserts reach the pre-update hook,
/// and whose whole-database clear through OP_Clear does not).
#[test]
fn session_stat1_matches_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    config_strm_size(1024);
    let setup = "sql:CREATE TABLE t(a INTEGER PRIMARY KEY, b); CREATE INDEX tb ON t(b);\
        CREATE TABLE n(x); INSERT INTO t VALUES(1,2),(3,4); INSERT INTO n VALUES(1); ANALYZE;\
        DELETE FROM sqlite_stat1";
    let dml = "sql:INSERT INTO sqlite_stat1 VALUES('t', 'tb', '2 1'), ('n', NULL, '1');\
        INSERT INTO sqlite_stat1 VALUES('x', NULL, '5')";
    check_session(&[
        setup,
        "create:0",
        "attach:0:*",
        dml,
        "cs:0",
        "sql:UPDATE sqlite_stat1 SET stat = '3 1' WHERE tbl = 't'; DELETE FROM sqlite_stat1 WHERE tbl = 'x'",
        "cs:0",
    ]);
    check_session(&[
        setup,
        "sql:INSERT INTO sqlite_stat1 VALUES('t', 'tb', '2 1'), ('n', NULL, '1')",
        "create:0",
        "attach:0:sqlite_stat1",
        "sql:UPDATE sqlite_stat1 SET stat = '7' WHERE idx IS NULL; DELETE FROM sqlite_stat1 WHERE tbl = 't'",
        "cs:0",
    ]);
    // ANALYZE itself: creating sqlite_stat1, refreshing all of it, one
    // table, one index, and in an attached database.
    let fresh = "sql:CREATE TABLE t(a INTEGER PRIMARY KEY, b); CREATE INDEX tb ON t(b);\
        CREATE TABLE n(x); CREATE TABLE e(y); CREATE INDEX ey ON e(y);\
        CREATE TABLE u(x TEXT PRIMARY KEY, y, z) WITHOUT ROWID; CREATE INDEX uz ON u(z);\
        INSERT INTO t VALUES(1,2),(3,4),(5,4); INSERT INTO n VALUES(1);\
        INSERT INTO u VALUES('a',1,1),('b',2,1)";
    check_session(&[
        fresh,
        "create:0",
        "attach:0:*",
        "sql:ANALYZE",
        "cs:0",
        "sql:INSERT INTO t VALUES(7,8); INSERT INTO n VALUES(2); ANALYZE",
        "cs:0",
        "create:1",
        "attach:1:*",
        "sql:INSERT INTO t VALUES(9,8); ANALYZE t",
        "cs:1",
        "sql:INSERT INTO t VALUES(11,8); ANALYZE tb",
        "cs:1",
        "sql:ANALYZE main",
        "cs:1",
        "cs:0",
    ]);
    check_session(&[
        fresh,
        "sql:ATTACH ':memory:' AS aux; CREATE TABLE aux.t(a INTEGER PRIMARY KEY, b);\
         CREATE INDEX aux.tb ON t(b); INSERT INTO aux.t VALUES(1, 1), (2, 1)",
        "create:0:aux",
        "attach:0:*",
        "create:1",
        "attach:1:*",
        "sql:ANALYZE aux",
        "cs:0",
        "cs:1",
        "sql:ANALYZE",
        "cs:0",
        "cs:1",
        "sql:INSERT INTO aux.t VALUES(3, 2); ANALYZE aux.t",
        "cs:0",
        "cs:1",
    ]);
    // Apply SQLite's own ANALYZE changeset elsewhere: inserted, then
    // conflicting.
    let cs = unhex(
        "540301020073716c6974655f7374617431001200030174030274620303322031120003016e0400030131",
    );
    let target = "CREATE TABLE t(a INTEGER PRIMARY KEY, b); CREATE INDEX tb ON t(b);\
        CREATE TABLE n(x); ANALYZE; INSERT INTO sqlite_stat1 VALUES('n', NULL, '9');";
    let dump = "SELECT 't', quote(tbl), quote(idx), quote(stat) FROM sqlite_stat1 ORDER BY 2, 3";
    for policy in ["OOOOO", "OORRO", "RORRO", "OOAAA"] {
        check_apply(Apply {
            dump,
            ..apply(target, &cs, policy)
        });
    }
    let inv = graphitesql::Changeset::invert(&cs).unwrap();
    check_apply(Apply {
        dump,
        ..apply(target, &inv, "ROROO")
    });
}

/// A session records its own database only (`sqlite3session_create(db,
/// zDb)`): `main`, an attached database or TEMP, each matched
/// case-insensitively; a session on a database that is not open records
/// nothing, and one whose database was detached fails to make a changeset.
#[test]
fn session_on_attached_and_temp_databases_matches_sqlite() {
    let _g = CHUNK.lock().unwrap_or_else(|e| e.into_inner());
    config_strm_size(1024);
    let setup = "sql:ATTACH ':memory:' AS aux; CREATE TABLE t(a INTEGER PRIMARY KEY, b);\
        CREATE TABLE aux.t(a INTEGER PRIMARY KEY, b);\
        CREATE TABLE aux.u(x TEXT PRIMARY KEY, y, z) WITHOUT ROWID;\
        CREATE TABLE aux.w(p, q, r, PRIMARY KEY(q, p));\
        CREATE TEMP TABLE t(a INTEGER PRIMARY KEY, b)";
    check_session(&[
        setup,
        "create:0",
        "attach:0:*",
        "create:1:aux",
        "attach:1:*",
        "create:2:temp",
        "attach:2:*",
        "create:3:AUX",
        "attach:3:t",
        "create:4:nosuch",
        "attach:4:*",
        "sql:INSERT INTO main.t VALUES(1, 'm'); INSERT INTO aux.t VALUES(2, 'a');\
         INSERT INTO temp.t VALUES(3, 't'); UPDATE aux.t SET b = 'A'; DELETE FROM main.t;\
         INSERT INTO aux.u VALUES('k', 1, 2), ('l', 3, 4); INSERT INTO aux.w VALUES(1, 2, 3);",
        "cs:0",
        "cs:1",
        "cs:2",
        "cs:3",
        "cs:4",
        "sql:UPDATE aux.u SET z = 9 WHERE x = 'k'; DELETE FROM aux.u WHERE x = 'l';\
         UPDATE aux.w SET r = 7; UPDATE temp.t SET a = 30; DELETE FROM aux.t",
        "cs:1",
        "cs:2",
        "sql:DETACH aux",
        "cs:1",
        "cs:0",
    ]);
    // Triggers in the attached database: indirect changes; the
    // session's diff compares against its own database.
    check_session(&[
        setup,
        "sql:CREATE TABLE aux.log(id INTEGER PRIMARY KEY, v);\
         CREATE TRIGGER aux.tr AFTER INSERT ON t BEGIN INSERT INTO log(v) VALUES(new.b); END;\
         ATTACH ':memory:' AS other; CREATE TABLE other.t(a INTEGER PRIMARY KEY, b);\
         INSERT INTO other.t VALUES(5, 'five'), (2, 'deux')",
        "create:0:aux",
        "attach:0:*",
        "sql:INSERT INTO aux.t VALUES(2, 'two'), (4, 'four')",
        "cs:0",
        "create:1:aux",
        "diff:1:other:t",
        "cs:1",
    ]);
}
