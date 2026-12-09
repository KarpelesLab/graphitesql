//! SQLite's collation model: collating sequences are registered **per
//! connection** (`Connection::create_collation`, `sqlite3_create_collation`),
//! carry their comparator into the prepared program (`P4_COLLSEQ` /
//! `KeyInfo`), are resolved lazily (an unknown name fails only the statements
//! that need it, after the collation-needed callback had its chance), and are
//! called with text in the encoding they were registered for.
//!
//! The `sqlite3` CLI oracle cannot register a collation, so the differential
//! checks are: (1) on a database whose schema names a collation neither
//! engine has, both must accept and refuse exactly the same statements with
//! the same message; (2) an index built by graphitesql under a custom
//! collation *equivalent to a built-in* must pass sqlite3's
//! `PRAGMA integrity_check` once the schema is renamed to that built-in.

#![cfg(feature = "std")]

use graphitesql::{Collations, Connection, TextEncoding, Value};
use std::cell::RefCell;
use std::process::Command;
use std::rc::Rc;

fn have_sqlite3() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// `sqlite3 <path> <sql>`: `Ok(stdout)` or `Err(stderr)`.
fn sqlite3(path: &str, sql: &str) -> Result<String, String> {
    let out = Command::new("sqlite3")
        .arg(path)
        .arg(sql)
        .output()
        .expect("spawn sqlite3");
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn tmp_path(tag: &str) -> String {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphitesql-collpc-{}-{}.db",
        tag,
        std::process::id()
    ));
    let path = p.to_string_lossy().into_owned();
    cleanup(&path);
    path
}

fn cleanup(path: &str) {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
}

fn col0(conn: &Connection, sql: &str) -> Vec<String> {
    conn.query(sql)
        .unwrap()
        .rows
        .into_iter()
        .map(|r| match &r[0] {
            Value::Text(s) => String::from(s.as_str()),
            Value::Integer(i) => i.to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

/// The text of a query result as the CLI prints it (`|`-separated).
fn cli_text(conn: &Connection, sql: &str) -> Result<String, String> {
    match conn.query(sql) {
        Ok(r) => Ok(r
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|v| match v {
                        Value::Null => String::new(),
                        Value::Integer(i) => i.to_string(),
                        Value::Text(s) => String::from(s.as_str()),
                        other => format!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect::<Vec<_>>()
            .join("\n")),
        Err(e) => Err(e.to_string()),
    }
}

#[test]
fn two_connections_same_name_different_collations() {
    let path = tmp_path("two");
    {
        let mut c = Connection::create(&path).unwrap();
        c.execute("CREATE TABLE t(s TEXT)").unwrap();
        c.execute("INSERT INTO t VALUES ('b'),('C'),('a')").unwrap();
    }
    let a = Connection::open(&path).unwrap();
    let b = Connection::open(&path).unwrap();
    let plain = Connection::open(&path).unwrap();
    // Same name, different comparators.
    a.create_collation("ord", |x, y| x.cmp(y).reverse());
    b.create_collation("ord", |x, y| {
        x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase())
    });
    let q = "SELECT s FROM t ORDER BY s COLLATE ord";
    assert_eq!(col0(&a, q), ["b", "a", "C"]);
    assert_eq!(col0(&b, q), ["a", "b", "C"]);
    // A connection without it: only the statements needing it fail.
    let e = plain.query(q).unwrap_err().to_string();
    assert!(e.contains("no such collation sequence: ord"), "{e}");
    assert_eq!(col0(&plain, "SELECT count(*) FROM t"), ["3"]);
    // Equality uses the connection's own comparator.
    let eq = "SELECT count(*) FROM t WHERE s = 'c' COLLATE ord";
    assert_eq!(col0(&a, eq), ["0"]);
    assert_eq!(col0(&b, eq), ["1"]);
    drop((a, b, plain));
    cleanup(&path);
}

#[test]
fn collation_needed_callback_supplies_on_demand() {
    let mut conn = Connection::open_memory().unwrap();
    let asked: Rc<RefCell<Vec<String>>> = Rc::default();
    let log = Rc::clone(&asked);
    conn.collation_needed(move |colls: &Collations, enc, name: &str| {
        assert_eq!(enc, TextEncoding::Utf8);
        log.borrow_mut().push(name.to_string());
        if name.eq_ignore_ascii_case("len") {
            colls.create_collation(name, |x, y| x.len().cmp(&y.len()));
        }
    });
    conn.execute("CREATE TABLE t(s TEXT)").unwrap();
    conn.execute("INSERT INTO t VALUES ('ccc'),('a'),('bb')")
        .unwrap();
    // Built-ins never reach the callback.
    assert_eq!(
        col0(&conn, "SELECT s FROM t ORDER BY s COLLATE nocase"),
        ["a", "bb", "ccc"]
    );
    assert!(asked.borrow().is_empty());
    assert_eq!(
        col0(&conn, "SELECT s FROM t ORDER BY s COLLATE LEN DESC"),
        ["ccc", "bb", "a"]
    );
    assert_eq!(asked.borrow().as_slice(), ["LEN"]);
    // Once registered it is not asked for again.
    col0(&conn, "SELECT s FROM t ORDER BY s COLLATE len");
    assert_eq!(asked.borrow().len(), 1);
    // A name the callback does not supply still fails.
    let e = conn
        .query("SELECT s FROM t ORDER BY s COLLATE nope")
        .unwrap_err()
        .to_string();
    assert!(e.contains("no such collation sequence: nope"), "{e}");
    assert_eq!(asked.borrow().last().unwrap(), "nope");
    // A column collation is looked up when a statement needs it.
    conn.execute("CREATE TABLE u(k TEXT COLLATE len)").unwrap();
    conn.execute("CREATE INDEX u_k ON u(k)").unwrap();
    conn.execute("INSERT INTO u VALUES ('xx'),('y'),('zzz')")
        .unwrap();
    assert_eq!(col0(&conn, "SELECT k FROM u WHERE k = 'qq'"), ["xx"]);
    let ic = conn.query("PRAGMA integrity_check").unwrap();
    assert_eq!(ic.rows[0][0], Value::Text("ok".into()));
}

#[test]
fn remove_and_replace() {
    let mut conn = Connection::open_memory().unwrap();
    conn.create_collation("c1", |x, y| x.cmp(y));
    conn.execute("CREATE TABLE t(s TEXT)").unwrap();
    conn.execute("INSERT INTO t VALUES ('a'),('b')").unwrap();
    let q = "SELECT s FROM t ORDER BY s COLLATE c1";
    assert_eq!(col0(&conn, q), ["a", "b"]);
    // Replacing expires the cached program.
    conn.create_collation("C1", |x, y| y.cmp(x));
    assert_eq!(col0(&conn, q), ["b", "a"]);
    assert!(conn.remove_collation("c1"));
    assert!(!conn.remove_collation("c1"));
    let e = conn.query(q).unwrap_err().to_string();
    assert!(e.contains("no such collation sequence: c1"), "{e}");
    // The built-ins cannot be removed.
    assert!(!conn.remove_collation("nocase"));
    assert_eq!(
        col0(&conn, "SELECT s FROM t ORDER BY s COLLATE nocase DESC"),
        ["b", "a"]
    );
}

/// A database whose schema names a collation neither engine has: the same
/// statements succeed (with the same output) and fail (with the same
/// message) under graphitesql and sqlite3.
#[test]
fn missing_collation_matches_sqlite() {
    if !have_sqlite3() {
        return;
    }
    let path = tmp_path("missing");
    {
        let mut c = Connection::create(&path).unwrap();
        c.create_collation("rev", |x, y| y.cmp(x));
        c.execute("CREATE TABLE t(a TEXT COLLATE rev, b INTEGER)")
            .unwrap();
        c.execute("CREATE INDEX i1 ON t(a)").unwrap();
        c.execute("CREATE TABLE plain(x)").unwrap();
        c.execute("INSERT INTO t VALUES ('apple',1),('cherry',2),('banana',3)")
            .unwrap();
        c.execute("INSERT INTO plain VALUES (1),(2)").unwrap();
        assert_eq!(
            col0(&c, "SELECT a FROM t ORDER BY a"),
            ["cherry", "banana", "apple"]
        );
        let ic = c.query("PRAGMA integrity_check").unwrap();
        assert_eq!(ic.rows[0][0], Value::Text("ok".into()));
    }
    let conn = Connection::open(&path).unwrap();
    for sql in [
        "SELECT b FROM t",
        "SELECT b FROM t ORDER BY b",
        "SELECT x FROM plain",
        "SELECT a FROM t ORDER BY a",
        "SELECT b FROM t WHERE a = 'apple'",
        "SELECT a = 'x' FROM t",
        "PRAGMA integrity_check",
        "PRAGMA quick_check",
        "SELECT count(*) FROM t",
    ] {
        let ours = cli_text(&conn, sql);
        let theirs = sqlite3(&path, sql);
        match (&ours, &theirs) {
            (Ok(o), Ok(t)) => assert_eq!(o, t, "{sql}"),
            (Err(o), Err(t)) => {
                assert!(
                    o.contains("no such collation sequence: rev")
                        && t.contains("no such collation sequence: rev"),
                    "{sql}: ours {o:?}, sqlite3 {t:?}"
                );
            }
            _ => panic!("{sql}: ours {ours:?}, sqlite3 {theirs:?}"),
        }
    }
    drop(conn);
    // Writes that need the index fail in both, and leave the file intact.
    let ours = Connection::open(&path)
        .unwrap()
        .execute("INSERT INTO t VALUES ('date', 4)")
        .map(|_| ())
        .map_err(|e| e.to_string());
    let theirs = sqlite3(&path, "INSERT INTO t VALUES ('date', 4)").map(|_| ());
    assert!(ours.is_err() && theirs.is_err(), "{ours:?} / {theirs:?}");
    assert_eq!(sqlite3(&path, "SELECT count(*) FROM plain").unwrap(), "2");
    cleanup(&path);
}

/// Rename `from` to `to` in every schema entry with sqlite3, then return
/// sqlite3's `PRAGMA integrity_check`.
fn sqlite3_integrity_after_rename(path: &str, from: &str, to: &str) -> String {
    let out = Command::new("sqlite3")
        .args(["-cmd", ".dbconfig defensive off", path])
        .arg(format!(
            "PRAGMA writable_schema=ON; \
             UPDATE sqlite_schema SET sql = replace(sql, '{from}', '{to}'); \
             PRAGMA writable_schema=OFF;"
        ))
        .output()
        .expect("spawn sqlite3");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    sqlite3(path, "PRAGMA integrity_check").unwrap()
}

/// An index ordered by a custom comparator equivalent to `NOCASE` is exactly
/// the index sqlite3 builds with `NOCASE`.
#[test]
fn custom_index_order_passes_sqlite_integrity_check() {
    if !have_sqlite3() {
        return;
    }
    let path = tmp_path("idx");
    {
        let mut c = Connection::create(&path).unwrap();
        // NOCASE folds ASCII to lower case (so '_' sorts after letters).
        c.create_collation("mynocase", |x, y| {
            x.bytes()
                .map(|b| b.to_ascii_lowercase())
                .cmp(y.bytes().map(|b| b.to_ascii_lowercase()))
        });
        c.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, k TEXT COLLATE mynocase, v)")
            .unwrap();
        c.execute("CREATE INDEX t_k ON t(k)").unwrap();
        c.execute("CREATE INDEX t_vk ON t(v COLLATE mynocase DESC, k)")
            .unwrap();
        c.execute("BEGIN").unwrap();
        for i in 0..600 {
            let k = match i % 6 {
                0 => format!("Key_{i}"),
                1 => format!("key[{i}]"),
                2 => format!("KEY^{}", i * 7 % 101),
                3 => format!("_k{i}"),
                4 => format!("kÉy{i}"),
                _ => format!("Zz{}", 600 - i),
            };
            c.execute(&format!(
                "INSERT INTO t(k, v) VALUES ('{k}', '{}')",
                k.to_uppercase()
            ))
            .unwrap();
        }
        c.execute("DELETE FROM t WHERE id % 7 = 0").unwrap();
        c.execute("COMMIT").unwrap();
        let ic = c.query("PRAGMA integrity_check").unwrap();
        assert_eq!(ic.rows[0][0], Value::Text("ok".into()));
    }
    assert_eq!(
        sqlite3_integrity_after_rename(&path, "mynocase", "nocase"),
        "ok"
    );
    cleanup(&path);
}

/// A UTF-16 database: a comparator registered for UTF-16LE receives
/// UTF-16LE bytes. `memcmp` on them is SQLite's `BINARY` of a UTF-16LE
/// database (which orders differently from UTF-8: 'Ā' = 00 01 < 'a' = 61 00).
#[test]
fn utf16_comparator_receives_utf16() {
    if !have_sqlite3() {
        return;
    }
    let path = tmp_path("utf16");
    let calls = Rc::new(RefCell::new(0usize));
    {
        let mut c = Connection::create(&path).unwrap();
        c.execute("PRAGMA encoding = 'UTF-16le'").unwrap();
        let n = Rc::clone(&calls);
        c.create_collation_with_encoding("mybin", TextEncoding::Utf16Le, move |x, y| {
            assert!(x.len() % 2 == 0 && y.len() % 2 == 0, "UTF-16 input");
            *n.borrow_mut() += 1;
            x.cmp(y)
        });
        c.execute("CREATE TABLE t(k TEXT COLLATE mybin)").unwrap();
        c.execute("CREATE INDEX t_k ON t(k)").unwrap();
        for k in ["a", "Ā", "b", "\u{e000}", "😀", "ab", "Āa", "z"] {
            c.execute(&format!("INSERT INTO t VALUES ('{k}')")).unwrap();
        }
        let got = col0(&c, "SELECT k FROM t ORDER BY k");
        // UTF-16LE memcmp order (the first byte is the low byte).
        let mut want: Vec<&str> = vec!["a", "Ā", "b", "\u{e000}", "😀", "ab", "Āa", "z"];
        want.sort_by(|x, y| {
            let e = |s: &str| {
                s.encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<u8>>()
            };
            e(x).cmp(&e(y))
        });
        assert_eq!(got, want);
        let ic = c.query("PRAGMA integrity_check").unwrap();
        assert_eq!(ic.rows[0][0], Value::Text("ok".into()));
    }
    assert!(*calls.borrow() > 0);
    assert_eq!(
        sqlite3_integrity_after_rename(&path, "mybin", "binary"),
        "ok"
    );
    cleanup(&path);
}

/// A UTF-8 comparator in a UTF-16 database gets UTF-8 (SQLite's
/// `synthCollSeq` uses the registration of another encoding).
#[test]
fn utf8_comparator_in_utf16_database() {
    let mut c = Connection::open_memory().unwrap();
    c.execute("PRAGMA encoding = 'UTF-16be'").unwrap();
    c.create_collation("ulen", |x, y| x.chars().count().cmp(&y.chars().count()));
    c.execute("CREATE TABLE t(k TEXT)").unwrap();
    c.execute("INSERT INTO t VALUES ('ééé'),('a'),('😀😀')")
        .unwrap();
    assert_eq!(
        col0(&c, "SELECT k FROM t ORDER BY k COLLATE ulen"),
        ["a", "😀😀", "ééé"]
    );
}

/// The deprecated-style `register_collation` keeps working (now per
/// connection).
#[test]
fn register_collation_is_per_connection() {
    let mut a = Connection::open_memory().unwrap();
    a.register_collation("legacy_rev", |x: &str, y: &str| y.cmp(x));
    a.execute("CREATE TABLE t(s)").unwrap();
    a.execute("INSERT INTO t VALUES ('x'),('y')").unwrap();
    assert_eq!(
        col0(&a, "SELECT s FROM t ORDER BY s COLLATE legacy_rev"),
        ["y", "x"]
    );
    let b = Connection::open_memory().unwrap();
    assert!(b.query("SELECT 'a' < 'b' COLLATE legacy_rev").is_err());
}
