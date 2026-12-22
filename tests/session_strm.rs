//! The streaming session interfaces (`*_strm`): output handed to a callback
//! in chunks, input pulled through a callback.
//!
//! The pieces put together must equal the non-streaming result, and the
//! chunk boundaries must be SQLite's. The oracle is `tests/session_strm.c`,
//! built by this test against the SQLite amalgamation with
//! `SQLITE_ENABLE_SESSION` (`$GRAPHITESQL_ORACLE_CACHE`, default
//! `~/.cache/graphitesql-oracle`); it prints every `xOutput` chunk. Without
//! the amalgamation or a C compiler the oracle half is skipped.

#![cfg(feature = "std")]

use graphitesql::session::{STRM_CHUNK_SIZE, config_strm_size};
use graphitesql::{Changegroup, Changeset, ConflictAction, ConflictType, Connection, Rebaser};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

/// The chunk size is process-wide: tests that depend on it take this lock.
static CHUNK: Mutex<()> = Mutex::new(());

const SETUP: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c);\
    CREATE TABLE u(x TEXT PRIMARY KEY, y, z) WITHOUT ROWID;\
    CREATE TABLE w(p, q, r, PRIMARY KEY(q, p));\
    WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<120)\
    INSERT INTO t SELECT i, printf('row-%d-%s', i, hex(zeroblob(i%9))), i*1.5 FROM s;\
    WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<60)\
    INSERT INTO u SELECT printf('k%03d', i), i, zeroblob(2) FROM s;\
    INSERT INTO w VALUES(1,'a',NULL),(2,'b',x'00ff'),(3,'c',-7);";

const SQL: &str = "UPDATE t SET b = b || '!' WHERE a % 3 = 0;\
    DELETE FROM t WHERE a % 7 = 0;\
    WITH RECURSIVE s(i) AS (SELECT 200 UNION ALL SELECT i+1 FROM s WHERE i<260)\
    INSERT INTO t SELECT i, printf('new-%d', i), NULL FROM s;\
    UPDATE t SET c = 0.5 WHERE a BETWEEN 10 AND 20;\
    UPDATE u SET y = y * 2 WHERE y % 2 = 1;\
    DELETE FROM u WHERE y > 100;\
    INSERT INTO u VALUES('zz', 1, 2);\
    UPDATE w SET r = 'x' WHERE p = 2; DELETE FROM w WHERE p = 1;";

/// A changeset made of `sql` after `setup`, through the non-streaming API.
fn changesets(setup: &str, sql: &str) -> (Vec<u8>, Vec<u8>, Connection) {
    let mut conn = Connection::open_memory().unwrap();
    conn.execute_batch(setup).unwrap();
    let s = conn.create_session();
    s.attach();
    conn.execute_batch(sql).unwrap();
    let cs = conn.session_changeset(&s).unwrap();
    let ps = conn.session_patchset(&s).unwrap();
    (cs, ps, conn)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// An `xInput` over `data` that hands out at most `step` bytes per call.
fn reader(data: &[u8], step: usize) -> impl FnMut(&mut [u8]) -> graphitesql::Result<usize> + '_ {
    let mut pos = 0;
    move |buf: &mut [u8]| {
        let n = buf.len().min(step).min(data.len() - pos);
        buf[..n].copy_from_slice(&data[pos..pos + n]);
        pos += n;
        Ok(n)
    }
}

/// Collect the chunks a streaming call outputs, as the oracle prints them.
fn lines(label: &str, f: impl FnOnce(&mut dyn FnMut(&[u8]) -> graphitesql::Result<()>)) -> String {
    let mut out = String::new();
    let mut sink = |b: &[u8]| {
        assert!(!b.is_empty(), "an empty chunk was output");
        out.push_str(&format!("{label} {}\n", hex(b)));
        Ok(())
    };
    f(&mut sink);
    out.push_str(&format!("{label} end\n"));
    out
}

/// The chunks joined back together.
fn joined(s: &str) -> Vec<u8> {
    let mut v = Vec::new();
    for l in s.lines() {
        let h = l.split_once(' ').unwrap().1;
        if h == "end" {
            continue;
        }
        for i in (0..h.len()).step_by(2) {
            v.push(u8::from_str_radix(&h[i..i + 2], 16).unwrap());
        }
    }
    v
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
    let bin = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("session_strm_oracle");
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/session_strm.c");
    let fresh = |b: &PathBuf| {
        let (Ok(b), Ok(s)) = (std::fs::metadata(b), std::fs::metadata(&src)) else {
            return false;
        };
        b.modified().ok() >= s.modified().ok()
    };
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

fn oracle(args: &[&str]) -> Option<String> {
    let bin = oracle_bin()?;
    let out = Command::new(bin).args(args).output().ok()?;
    assert!(out.status.success(), "oracle failed: {args:?}");
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Compare with the oracle when there is one.
fn check(args: &[&str], got: &str) {
    match oracle(args) {
        Some(want) => assert_eq!(got, want, "vs SQLite: {} {}", args[0], args[1]),
        None => eprintln!("SQLite amalgamation or C compiler not found: oracle half skipped"),
    }
}

/// Every streaming interface at several chunk sizes, against the
/// non-streaming result and SQLite's chunks.
#[test]
fn streams_match_sqlite_chunks() {
    let _g = CHUNK.lock().unwrap();
    let (cs, ps, _) = changesets(SETUP, SQL);
    assert!(cs.len() > 4 * STRM_CHUNK_SIZE, "{}", cs.len());
    let inv = Changeset::invert(&cs).unwrap();
    let (cs2, _, _) = changesets(SETUP, "UPDATE t SET c = 'z' WHERE a < 50; DELETE FROM u;");
    // A rebase blob: a remote changeset applied over conflicting local rows.
    let (remote, _, _) = changesets(SETUP, "UPDATE t SET b = 'remote' WHERE a < 40;");
    let mut local = Connection::open_memory().unwrap();
    local.execute_batch(SETUP).unwrap();
    local
        .execute_batch("UPDATE t SET b = 'local' WHERE a < 30;")
        .unwrap();
    let rebase = local
        .changeset_apply_rebase(&remote, |_| ConflictAction::Replace)
        .unwrap();
    assert!(!rebase.is_empty());
    let mut rb = Rebaser::new();
    rb.configure(&rebase).unwrap();
    let (cs_hex, cs2_hex, rebase_hex) = (hex(&cs), hex(&cs2), hex(&rebase));

    for chunk in [1i32, 64, 333, 1024, 1_000_000] {
        assert_eq!(config_strm_size(chunk), chunk);
        let c = chunk.to_string();

        // sqlite3session_changeset_strm / _patchset_strm.
        let (_, _, conn) = changesets(SETUP, "");
        let s = conn.create_session();
        s.attach();
        let mut conn = conn;
        conn.execute_batch(SQL).unwrap();
        let mut got = lines("cs", |o| conn.session_changeset_strm(&s, o).unwrap());
        assert_eq!(joined(&got), cs, "changeset, chunk {chunk}");
        let p = lines("ps", |o| conn.session_patchset_strm(&s, o).unwrap());
        assert_eq!(joined(&p), ps, "patchset, chunk {chunk}");
        got.push_str(&p);
        check(&["gen", &c, SETUP, SQL], &got);

        // sqlite3changeset_invert_strm.
        let got = lines("out", |o| {
            Changeset::invert_strm(reader(&cs, 1), o).unwrap();
        });
        assert_eq!(joined(&got), inv, "invert, chunk {chunk}");
        check(&["invert", &c, &cs_hex], &got);

        // sqlite3changeset_concat_strm.
        let got = lines("out", |o| {
            Changeset::concat_strm(reader(&cs, 1), reader(&cs2, 3), o).unwrap();
        });
        assert_eq!(joined(&got), Changeset::concat(&cs, &cs2).unwrap());
        check(&["concat", &c, &cs_hex, &cs2_hex], &got);

        // sqlite3changegroup_add_strm + _output_strm.
        let mut g = Changegroup::new();
        g.add_strm(reader(&cs, 5)).unwrap();
        g.add_strm(reader(&inv, 5)).unwrap();
        g.add_strm(reader(&cs2, 5)).unwrap();
        let got = lines("out", |o| g.output_strm(o).unwrap());
        assert_eq!(joined(&got), g.output().unwrap());
        check(&["group", &c, &cs_hex, &hex(&inv), &cs2_hex], &got);

        // sqlite3rebaser_rebase_strm.
        let got = lines("out", |o| rb.rebase_strm(reader(&cs, 2), o).unwrap());
        assert_eq!(joined(&got), rb.rebase(&cs).unwrap());
        check(&["rebase", &c, &rebase_hex, &cs_hex], &got);
    }
    config_strm_size(STRM_CHUNK_SIZE as i32);
}

/// The tables, as text (`quote()`, so the oracle's `sqlite3_exec` prints
/// the same).
const DUMP: [&str; 3] = [
    "SELECT quote(a), quote(b), quote(c) FROM t ORDER BY a",
    "SELECT quote(x), quote(y), quote(z) FROM u ORDER BY x",
    "SELECT quote(p), quote(q), quote(r) FROM w ORDER BY p",
];

fn dump(conn: &Connection) -> String {
    let mut out = String::new();
    for q in DUMP {
        for row in conn.query(q).unwrap().rows {
            let f: Vec<String> = row
                .iter()
                .map(|v| match v {
                    graphitesql::Value::Text(t) => t.to_string(),
                    v => panic!("{v:?}"),
                })
                .collect();
            out.push_str(&format!("row {}\n", f.join("|")));
        }
    }
    out.push_str("apply end\n");
    out
}

/// `sqlite3changeset_apply_strm`, reading the input 1, 2, 7 and 4096 bytes
/// at a time, into a database whose rows partly conflict.
#[test]
fn apply_strm_any_read_size() {
    let _g = CHUNK.lock().unwrap();
    let (cs, ps, _) = changesets(SETUP, SQL);
    let base = format!("{SETUP} UPDATE t SET b = 'mine' WHERE a < 15; DELETE FROM t WHERE a = 30;");
    let handler = |k: ConflictType| match k {
        ConflictType::Conflict => ConflictAction::Replace,
        _ => ConflictAction::Omit,
    };
    for blob in [&cs, &ps] {
        let mut whole = Connection::open_memory().unwrap();
        whole.execute_batch(&base).unwrap();
        whole.changeset_apply_with(blob, handler).unwrap();
        let want = dump(&whole);
        for step in [1usize, 2, 7, 4096] {
            let mut conn = Connection::open_memory().unwrap();
            conn.execute_batch(&base).unwrap();
            conn.changeset_apply_with_strm(reader(blob, step), handler)
                .unwrap();
            let got = dump(&conn);
            assert_eq!(got, want, "read size {step}");
            check(
                &[
                    "apply",
                    "1024",
                    &step.to_string(),
                    &base,
                    &hex(blob),
                    &DUMP.join(";"),
                ],
                &got,
            );
        }
        // The default handler, and the rebase-capturing form.
        let mut a = Connection::open_memory().unwrap();
        a.execute_batch(SETUP).unwrap();
        a.changeset_apply_strm(reader(blob, 3)).unwrap();
        let mut b = Connection::open_memory().unwrap();
        b.execute_batch(SETUP).unwrap();
        b.changeset_apply(blob).unwrap();
        assert_eq!(dump(&a), dump(&b));
    }
    let mut a = Connection::open_memory().unwrap();
    a.execute_batch(&base).unwrap();
    let ra = a
        .changeset_apply_rebase_strm(reader(&cs, 1), handler)
        .unwrap();
    let mut b = Connection::open_memory().unwrap();
    b.execute_batch(&base).unwrap();
    let rb = b.changeset_apply_rebase(&cs, handler).unwrap();
    assert_eq!(ra, rb);
    assert_eq!(dump(&a), dump(&b));
}

/// Errors: a callback's error ends the call and is returned; a truncated
/// streamed changeset is as corrupt as the blob.
#[test]
fn strm_errors() {
    let (cs, _, _) = changesets(SETUP, SQL);
    let e = Changeset::invert_strm(
        |_b: &mut [u8]| Err(graphitesql::Error::Error("input failed".into())),
        |_b: &[u8]| Ok(()),
    )
    .unwrap_err();
    assert!(e.to_string().contains("input failed"), "{e}");
    let mut calls = 0;
    let e = Changeset::invert_strm(reader(&cs, 1000), |_b: &[u8]| {
        calls += 1;
        Err(graphitesql::Error::Error("output failed".into()))
    })
    .unwrap_err();
    assert!(e.to_string().contains("output failed"), "{e}");
    assert_eq!(calls, 1);
    let cut = &cs[..cs.len() - 3];
    assert!(Changeset::invert(cut).is_err());
    assert!(Changeset::invert_strm(reader(cut, 1), |_b: &[u8]| Ok(())).is_err());
    let mut conn = Connection::open_memory().unwrap();
    conn.execute_batch(SETUP).unwrap();
    assert!(conn.changeset_apply_strm(reader(cut, 1)).is_err());
    // An input that claims more bytes than it was asked for.
    let e = Changeset::invert_strm(|b: &mut [u8]| Ok(b.len() + 1), |_b: &[u8]| Ok(())).unwrap_err();
    assert!(e.to_string().contains("more bytes"), "{e}");
}
