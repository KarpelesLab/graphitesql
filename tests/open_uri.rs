//! The open path's SQLite behaviours through the Rust API: `file:` URI
//! filenames (`Connection::open_uri`, `ATTACH` on such a connection), the
//! read-only fallback for a file that cannot be written, a hot journal found
//! by a read-only connection (`SQLITE_READONLY_ROLLBACK`), and `PRAGMA
//! writable_schema = RESET` reloading the TEMP schema. The C API side is
//! checked against SQLite 3.55.0 by `tests/capi/api_diff.c` (`open_uri`);
//! here the `sqlite3` CLI checks what it can when it is available.

#![cfg(feature = "std")]

use graphitesql::vfs::OpenFlags;
use graphitesql::{Connection, Error, Value};
use std::process::Command;

fn temp_path(name: &str) -> String {
    let mut p = std::env::temp_dir();
    p.push(format!("graphitesql-openuri-{}-{name}", std::process::id()));
    let p = p.to_string_lossy().into_owned();
    cleanup(&p);
    p
}

fn cleanup(path: &str) {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let f = format!("{path}{suffix}");
        if let Ok(m) = std::fs::metadata(&f) {
            let mut perm = m.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            let _ = std::fs::set_permissions(&f, perm);
        }
        let _ = std::fs::remove_file(f);
    }
}

fn ints(c: &Connection, sql: &str) -> Vec<i64> {
    c.query(sql)
        .unwrap()
        .rows
        .iter()
        .map(|row| match row[0] {
            Value::Integer(v) => v,
            ref o => panic!("not int: {o:?}"),
        })
        .collect()
}

fn texts(c: &Connection, sql: &str) -> Vec<String> {
    c.query(sql)
        .unwrap()
        .rows
        .iter()
        .map(|row| match &row[0] {
            Value::Text(t) => t.to_string(),
            o => panic!("not text: {o:?}"),
        })
        .collect()
}

fn is_readonly(e: &Error) -> bool {
    e.code() == 8 || e.message() == "attempt to write a readonly database"
}

fn sqlite3(args: &[&str], script: &str) -> Option<String> {
    use std::io::Write;
    let mut child = Command::new("sqlite3")
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .ok()?;
    let out = child.wait_with_output().ok()?;
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    Some(s)
}

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("-version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55"))
}

#[test]
fn uri_modes_and_errors() {
    let path = temp_path("modes.db");
    let mut rw =
        Connection::open_uri(&format!("file:{path}"), OpenFlags::READ_WRITE_CREATE).unwrap();
    rw.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(1)")
        .unwrap();
    // mode=ro: the main database is read-only.
    let mut ro = Connection::open_uri(
        &format!("file:{path}?mode=ro"),
        OpenFlags::READ_WRITE_CREATE,
    )
    .unwrap();
    assert_eq!(ro.db_readonly("main"), Some(true));
    assert_eq!(ints(&ro, "SELECT a FROM t"), [1]);
    let e = ro.execute("INSERT INTO t VALUES(2)").unwrap_err();
    assert!(is_readonly(&e), "{e:?}");
    // ... but ATTACH follows the open's own flags (`db->openFlags`).
    let aux = temp_path("modes-aux.db");
    ro.execute(&format!("ATTACH '{aux}' AS aux")).unwrap();
    assert_eq!(ro.db_readonly("aux"), Some(false));
    ro.execute("CREATE TABLE aux.x(y)").unwrap();
    // Percent-decoding, and the localhost authority.
    let enc = path.replace('/', "%2F");
    let c = Connection::open_uri(&format!("file:{enc}?mode=rw"), OpenFlags::READ_WRITE).unwrap();
    assert_eq!(ints(&c, "SELECT a FROM t"), [1]);
    if path.starts_with('/') {
        let c = Connection::open_uri(&format!("file://localhost{path}"), OpenFlags::READ_WRITE)
            .unwrap();
        assert_eq!(ints(&c, "SELECT a FROM t"), [1]);
    }
    // SQLite's errors.
    let err = |name: &str, flags| match Connection::open_uri(name, flags) {
        Err(e) => e.message().to_string(),
        Ok(_) => panic!("{name} opened"),
    };
    assert_eq!(
        err(&format!("file:{path}?mode=x"), OpenFlags::READ_WRITE_CREATE),
        "no such access mode: x"
    );
    assert_eq!(
        err(&format!("file:{path}?mode=rwc"), OpenFlags::READ_WRITE),
        "access mode not allowed: rwc"
    );
    assert_eq!(
        err(
            &format!("file:{path}?cache=x"),
            OpenFlags::READ_WRITE_CREATE
        ),
        "no such cache mode: x"
    );
    assert_eq!(
        err(
            &format!("file:{path}?vfs=nope"),
            OpenFlags::READ_WRITE_CREATE
        ),
        "no such vfs: nope"
    );
    assert_eq!(
        err("file://host/x.db", OpenFlags::READ_WRITE_CREATE),
        "invalid uri authority: host"
    );
    // mode=ro of a missing file.
    let missing = temp_path("modes-missing.db");
    assert!(matches!(
        Connection::open_uri(
            &format!("file:{missing}?mode=ro"),
            OpenFlags::READ_WRITE_CREATE
        ),
        Err(Error::CantOpen(_))
    ));
    assert!(!std::path::Path::new(&missing).exists());
    drop(rw);
    cleanup(&path);
    cleanup(&aux);
}

#[test]
fn uri_memory_databases() {
    let flags = OpenFlags::READ_WRITE_CREATE;
    let name = format!(
        "file:openuri-shared-{}?mode=memory&cache=shared",
        std::process::id()
    );
    let mut a = Connection::open_uri(&name, flags).unwrap();
    let b = Connection::open_uri(&name, flags).unwrap();
    a.execute("CREATE TABLE t(x)").unwrap();
    assert_eq!(ints(&b, "SELECT count(*) FROM sqlite_schema"), [1]);
    // A private in-memory database, by mode=memory or by name.
    for name in [
        "file:openuri-private?mode=memory",
        "file::memory:",
        ":memory:",
    ] {
        let mut a = Connection::open_uri(name, flags).unwrap();
        let b = Connection::open_uri(name, flags).unwrap();
        a.execute("CREATE TABLE t(x)").unwrap();
        assert_eq!(
            ints(&b, "SELECT count(*) FROM sqlite_schema"),
            [0],
            "{name}"
        );
        assert_eq!(a.db_readonly("main"), Some(false));
    }
    // A read-only in-memory database.
    let mut c = Connection::open_uri("file::memory:?mode=ro", flags).unwrap();
    assert_eq!(c.db_readonly("main"), Some(true));
    assert!(is_readonly(&c.execute("CREATE TABLE t(x)").unwrap_err()));
    // ATTACH of URIs.
    let mut c = Connection::open_uri(":memory:", flags).unwrap();
    c.execute(&format!("ATTACH '{name}' AS s")).unwrap();
    c.execute("ATTACH 'file:m2?mode=memory' AS m").unwrap();
    c.execute("CREATE TABLE m.u(y)").unwrap();
    assert_eq!(
        c.execute("ATTACH 'file:x.db?mode=nope' AS q")
            .unwrap_err()
            .message(),
        "no such access mode: nope"
    );
}

#[test]
fn attach_reads_uris_only_with_uri_filenames() {
    let path = temp_path("att.db");
    let mut c = Connection::open_with_flags(&path, OpenFlags::READ_WRITE_CREATE).unwrap();
    c.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(1)")
        .unwrap();
    // A connection opened with URI filenames reads ATTACH's as URIs.
    let mut u = Connection::open_uri(&path, OpenFlags::READ_WRITE_CREATE).unwrap();
    u.execute(&format!("ATTACH 'file:{path}?mode=ro' AS r"))
        .unwrap();
    assert_eq!(u.db_readonly("r"), Some(true));
    assert_eq!(ints(&u, "SELECT a FROM r.t"), [1]);
    assert!(is_readonly(
        &u.execute("INSERT INTO r.t VALUES(2)").unwrap_err()
    ));
    u.execute(&format!("ATTACH 'file:{path}?immutable=1' AS im"))
        .unwrap();
    assert_eq!(u.db_readonly("im"), Some(true));
    assert_eq!(ints(&u, "SELECT a FROM im.t"), [1]);
    // A file that cannot be opened.
    let e = u
        .execute(&format!("ATTACH 'file:{path}-nodir/x.db?mode=rw' AS q"))
        .unwrap_err();
    assert_eq!(e.code(), 14);
    assert_eq!(
        e.message(),
        format!("unable to open database: file:{path}-nodir/x.db?mode=rw")
    );
    drop(c);
    drop(u);
    cleanup(&path);
}

#[test]
fn immutable_and_nolock() {
    let path = temp_path("imm.db");
    let mut rw = Connection::open_uri(&path, OpenFlags::READ_WRITE_CREATE).unwrap();
    rw.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(1),(2)")
        .unwrap();
    let mut imm = Connection::open_uri(
        &format!("file:{path}?immutable=1"),
        OpenFlags::READ_WRITE_CREATE,
    )
    .unwrap();
    assert_eq!(imm.db_readonly("main"), Some(true));
    assert_eq!(ints(&imm, "SELECT sum(a) FROM t"), [3]);
    assert!(is_readonly(
        &imm.execute("INSERT INTO t VALUES(3)").unwrap_err()
    ));
    // An immutable reader takes no lock: a writer holding EXCLUSIVE does
    // not stop it.
    rw.execute_batch("PRAGMA locking_mode=EXCLUSIVE; INSERT INTO t VALUES(3)")
        .unwrap();
    let imm2 = Connection::open_uri(
        &format!("file:{path}?immutable=1"),
        OpenFlags::READ_WRITE_CREATE,
    )
    .unwrap();
    assert_eq!(ints(&imm2, "SELECT sum(a) FROM t"), [6]);
    drop(rw);
    let mut nl = Connection::open_uri(
        &format!("file:{path}?nolock=1"),
        OpenFlags::READ_WRITE_CREATE,
    )
    .unwrap();
    assert_eq!(nl.db_readonly("main"), Some(false));
    nl.execute("INSERT INTO t VALUES(4)").unwrap();
    assert_eq!(ints(&nl, "SELECT sum(a) FROM t"), [10]);
    assert_eq!(texts(&nl, "PRAGMA integrity_check"), ["ok"]);
    drop(nl);
    drop(imm);
    drop(imm2);
    cleanup(&path);
}

/// Make `path`'s file read-only on disk (as `chmod 0444` would).
fn make_readonly(path: &str) {
    let mut perm = std::fs::metadata(path).unwrap().permissions();
    perm.set_readonly(true);
    std::fs::set_permissions(path, perm).unwrap();
}

/// Whether writing a read-only file fails for this user (not for root).
fn permissions_enforced(path: &str) -> bool {
    std::fs::OpenOptions::new().write(true).open(path).is_err()
}

#[test]
fn unwritable_file_opens_read_only() {
    let path = temp_path("perm.db");
    let mut rw = Connection::open_with_flags(&path, OpenFlags::READ_WRITE_CREATE).unwrap();
    rw.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(1)")
        .unwrap();
    drop(rw);
    make_readonly(&path);
    if !permissions_enforced(&path) {
        eprintln!("file permissions are not enforced for this user; skipping");
        cleanup(&path);
        return;
    }
    for open in [
        Connection::open(&path),
        Connection::open_with_flags(&path, OpenFlags::READ_WRITE),
        Connection::open_with_flags(&path, OpenFlags::READ_WRITE_CREATE),
        Connection::open_uri(&format!("file:{path}"), OpenFlags::READ_WRITE_CREATE),
    ] {
        let mut c = open.unwrap();
        assert_eq!(c.db_readonly("main"), Some(true));
        assert_eq!(ints(&c, "SELECT a FROM t"), [1]);
        for sql in [
            "INSERT INTO t VALUES(2)",
            "CREATE TABLE u(x)",
            "PRAGMA user_version=3",
            "PRAGMA journal_mode=wal",
        ] {
            let e = c.execute(sql).unwrap_err();
            assert!(is_readonly(&e), "{sql}: {e:?}");
        }
        // Read transactions and the TEMP database still work.
        c.execute_batch("BEGIN IMMEDIATE; COMMIT").unwrap();
        c.execute("CREATE TEMP TABLE x(a)").unwrap();
        assert_eq!(c.db_readonly("temp"), Some(false));
        // An attachment of the file is read-only too.
        c.execute(&format!("ATTACH '{path}' AS a2")).unwrap();
        assert_eq!(c.db_readonly("a2"), Some(true));
        assert!(is_readonly(
            &c.execute("INSERT INTO a2.t VALUES(1)").unwrap_err()
        ));
    }
    cleanup(&path);
}

fn put32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_be_bytes());
}

/// A hot journal, written by hand: the database is committed with `t`'s
/// rows changed (sum 23 instead of 3), and a journal holding pages 1 and 2
/// as they were before, as a writer that died mid-commit leaves it.
fn make_hot(path: &str) {
    cleanup(path);
    let mut c = Connection::open_with_flags(path, OpenFlags::READ_WRITE_CREATE).unwrap();
    c.execute_batch("CREATE TABLE t(a, b); INSERT INTO t VALUES(1, 0), (2, 0)")
        .unwrap();
    drop(c);
    let before = std::fs::read(path).unwrap();
    let mut c = Connection::open(path).unwrap();
    c.execute("UPDATE t SET a = a + 10").unwrap();
    drop(c);
    let mut j = Vec::new();
    j.extend_from_slice(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]);
    put32(&mut j, 2); // records
    put32(&mut j, 0x1234); // checksum nonce
    put32(&mut j, (before.len() / 4096) as u32);
    put32(&mut j, 512);
    put32(&mut j, 4096);
    j.resize(512, 0);
    for pg in 0..2 {
        let data = &before[pg * 4096..(pg + 1) * 4096];
        put32(&mut j, pg as u32 + 1);
        j.extend_from_slice(data);
        let mut ck = 0x1234u32;
        let mut i: isize = 4096 - 200;
        while i > 0 {
            ck = ck.wrapping_add(data[i as usize] as u32);
            i -= 200;
        }
        put32(&mut j, ck);
    }
    std::fs::write(format!("{path}-journal"), j).unwrap();
}

#[test]
fn read_only_connection_refuses_a_hot_journal() {
    let path = temp_path("hot.db");
    let journal = format!("{path}-journal");
    make_hot(&path);
    // SQLITE_OPEN_READONLY, and mode=ro through a URI.
    for ro in [
        Connection::open_with_flags(&path, OpenFlags::READ_ONLY).unwrap(),
        Connection::open_uri(
            &format!("file:{path}?mode=ro"),
            OpenFlags::READ_WRITE_CREATE,
        )
        .unwrap(),
    ] {
        for _ in 0..2 {
            let e = ro.query("SELECT sum(a) FROM t").unwrap_err();
            assert_eq!((e.code(), e.extended_code()), (8, 776), "{e:?}");
            assert_eq!(e.message(), "attempt to write a readonly database");
        }
        assert!(std::fs::metadata(&journal).unwrap().len() > 0);
    }
    // immutable=1 reads the file as it is, journal ignored.
    let imm = Connection::open_uri(
        &format!("file:{path}?immutable=1"),
        OpenFlags::READ_WRITE_CREATE,
    )
    .unwrap();
    assert_eq!(ints(&imm, "SELECT sum(a) FROM t"), [23]);
    drop(imm);
    // A read-write connection rolls it back.
    let rw = Connection::open(&path).unwrap();
    assert_eq!(ints(&rw, "SELECT sum(a) FROM t"), [3]);
    assert!(std::fs::metadata(&journal).map_or(true, |m| m.len() == 0));
    assert_eq!(texts(&rw, "PRAGMA integrity_check"), ["ok"]);
    drop(rw);

    // The file cannot be written: the fallback read-only connection
    // cannot roll the journal back either.
    make_hot(&path);
    make_readonly(&path);
    if permissions_enforced(&path) {
        let c = Connection::open(&path).unwrap();
        assert_eq!(c.db_readonly("main"), Some(true));
        let e = c.query("SELECT sum(a) FROM t").unwrap_err();
        assert_eq!(e.extended_code(), 776, "{e:?}");
        let mut c = Connection::open_memory().unwrap();
        let e = c.execute(&format!("ATTACH '{path}' AS h")).unwrap_err();
        assert_eq!(e.extended_code(), 776, "{e:?}");
    }
    cleanup(&path);

    if sqlite3_available() {
        // The same in SQLite: its read-only CLI refuses the hot journal.
        make_hot(&path);
        let out = sqlite3(&["-readonly", &path], "SELECT sum(a) FROM t;\n").unwrap();
        assert!(
            out.contains("attempt to write a readonly database"),
            "{out}"
        );
        let out = sqlite3(&[&path], "SELECT sum(a) FROM t;\n").unwrap();
        assert_eq!(out.trim(), "3");
        cleanup(&path);
    }
}

#[test]
fn writable_schema_reset_reloads_temp() {
    let script = [
        "CREATE TEMP TABLE tt(a)",
        "CREATE TABLE m(a)",
        "PRAGMA writable_schema=ON",
        "UPDATE sqlite_temp_master SET sql='CREATE TABLE tt(a,b)' WHERE name='tt'",
        "UPDATE sqlite_master SET sql='CREATE TABLE m(a,b)' WHERE name='m'",
    ];
    let cols = |c: &Connection, t: &str| {
        ints(c, &format!("SELECT count(*) FROM pragma_table_info('{t}')"))
    };
    for through_query in [false, true] {
        let mut c = Connection::open_memory().unwrap();
        for sql in script {
            c.execute(sql).unwrap();
        }
        // The edited catalogs are not loaded yet.
        assert_eq!((cols(&c, "tt"), cols(&c, "m")), (vec![1], vec![1]));
        if through_query {
            c.query("PRAGMA writable_schema=RESET").unwrap();
        } else {
            c.execute("PRAGMA writable_schema=RESET").unwrap();
        }
        assert_eq!(
            (cols(&c, "tt"), cols(&c, "m")),
            (vec![2], vec![2]),
            "query path: {through_query}"
        );
    }
    if sqlite3_available() {
        let mut s = String::from(".dbconfig defensive off\n");
        for sql in script {
            s.push_str(sql);
            s.push_str(";\n");
        }
        s.push_str(
            "PRAGMA writable_schema=RESET;\n\
             SELECT count(*) FROM pragma_table_info('tt');\n\
             SELECT count(*) FROM pragma_table_info('m');\n",
        );
        let out = sqlite3(&[":memory:"], &s).unwrap();
        assert!(out.ends_with("2\n2\n"), "{out}");
    }
}

#[test]
fn query_runs_pragmas_that_change_interior_state() {
    let c = Connection::open_memory().unwrap();
    // `PRAGMA secure_delete = N` (the connection's and the pager's flag)
    // runs through `query`.
    assert_eq!(ints(&c, "PRAGMA secure_delete=1"), [1]);
    assert_eq!(ints(&c, "PRAGMA secure_delete"), [1]);
    assert_eq!(ints(&c, "PRAGMA main.secure_delete=0"), [0]);
    assert_eq!(ints(&c, "PRAGMA secure_delete"), [0]);
    assert_eq!(ints(&c, "PRAGMA cache_size=-500"), Vec::<i64>::new());
    assert_eq!(ints(&c, "PRAGMA cache_size"), [-500]);
    // Pragmas that write a database file, or change state only a mutable
    // connection holds, are statements for `execute`.
    for sql in ["PRAGMA foreign_keys=1", "PRAGMA user_version=3"] {
        assert_eq!(
            c.query(sql).unwrap_err(),
            Error::Unsupported("PRAGMA modifies the connection; use execute()"),
            "{sql}"
        );
    }
}
