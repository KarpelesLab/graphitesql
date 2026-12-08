//! `Connection::open_memory_with_page_size` (PR #28): every valid SQLite page
//! size yields a working in-memory database whose serialized image is a valid
//! SQLite file with that page size; invalid sizes are rejected up front.

use graphitesql::{Connection, Value};
use std::process::Command;

const VALID: [u32; 8] = [512, 1024, 2048, 4096, 8192, 16384, 32768, 65536];

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn int(c: &mut Connection, sql: &str) -> i64 {
    match c.query(sql).unwrap().rows[0][0] {
        Value::Integer(i) => i,
        ref v => panic!("{sql}: expected integer, got {v:?}"),
    }
}

/// Fill a table (with an index and some overflow-sized rows) so the b-trees
/// span several pages at every page size.
fn populate(c: &mut Connection) {
    c.execute("CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c BLOB)")
        .unwrap();
    c.execute("CREATE INDEX tb ON t(b)").unwrap();
    c.execute("BEGIN").unwrap();
    for i in 0..600 {
        // Every 50th row carries a 3000-byte blob: an overflow chain at the
        // small page sizes, inline at the large ones.
        let blob = if i % 50 == 0 { 3000 } else { 20 };
        c.execute(&format!(
            "INSERT INTO t VALUES({i}, 'row-{i:05}-' || hex(randomblob(8)), zeroblob({blob}))"
        ))
        .unwrap();
    }
    c.execute("COMMIT").unwrap();
    c.execute("DELETE FROM t WHERE a % 7 = 0").unwrap();
}

#[test]
fn valid_page_sizes_work_and_are_reported() {
    for ps in VALID {
        let mut c = Connection::open_memory_with_page_size(ps).unwrap();
        assert_eq!(
            int(&mut c, "PRAGMA page_size"),
            i64::from(ps),
            "page size {ps}"
        );
        populate(&mut c);
        assert_eq!(int(&mut c, "SELECT count(*) FROM t"), 514, "page size {ps}");
        assert_eq!(
            int(&mut c, "SELECT count(*) FROM t WHERE b >= 'row-00300'"),
            257,
            "index range at page size {ps}"
        );
        assert_eq!(
            int(&mut c, "SELECT sum(length(c)) FROM t"),
            // 10 overflow rows survive the delete (multiples of 50 that are
            // not also multiples of 7, i.e. all but rows 0 and 350).
            10 * 3000 + (514 - 10) * 20,
            "overflow payloads at page size {ps}"
        );
        let image = c.serialize().unwrap();
        assert_eq!(image.len() % ps as usize, 0, "image is whole pages at {ps}");
        // Header bytes 16..18: the page size, with 65536 stored as 1.
        let stored = u16::from_be_bytes([image[16], image[17]]);
        let expect = if ps == 65536 { 1 } else { ps as u16 };
        assert_eq!(stored, expect, "header page size at {ps}");
    }
}

#[test]
fn default_open_memory_uses_4096() {
    let mut c = Connection::open_memory().unwrap();
    assert_eq!(int(&mut c, "PRAGMA page_size"), 4096);
}

#[test]
fn invalid_page_sizes_are_rejected() {
    for ps in [0, 1, 256, 511, 513, 1000, 4097, 131072, 1 << 20, u32::MAX] {
        assert!(
            Connection::open_memory_with_page_size(ps).is_err(),
            "page size {ps} should be rejected"
        );
    }
}

#[test]
fn image_round_trips_through_deserialize() {
    for ps in [512, 65536] {
        let mut c = Connection::open_memory_with_page_size(ps).unwrap();
        populate(&mut c);
        let image = c.serialize().unwrap();
        let mut d = Connection::deserialize(&image).unwrap();
        assert_eq!(int(&mut d, "PRAGMA page_size"), i64::from(ps));
        assert_eq!(int(&mut d, "SELECT count(*) FROM t"), 514);
        d.execute("INSERT INTO t(b, c) VALUES('more', x'00')")
            .unwrap();
        assert_eq!(int(&mut d, "SELECT count(*) FROM t"), 515);
    }
}

#[test]
fn sqlite3_accepts_the_serialized_image() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let dir = std::env::temp_dir().join(format!("gsql-memps-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for ps in VALID {
        let mut c = Connection::open_memory_with_page_size(ps).unwrap();
        populate(&mut c);
        let path = dir.join(format!("p{ps}.db"));
        std::fs::write(&path, c.serialize().unwrap()).unwrap();
        let out = Command::new("sqlite3")
            .arg(&path)
            .arg("PRAGMA integrity_check; PRAGMA page_size; SELECT count(*) FROM t;")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("ok\n{ps}\n514\n"),
            "sqlite3 on the page-size-{ps} image; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
