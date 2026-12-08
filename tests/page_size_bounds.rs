//! Page sizes above SQLite's `SQLITE_MAX_PAGE_SIZE` (65536) must be rejected
//! when creating a database, rather than producing a file that fails on its
//! first write.

use graphitesql::Connection;

#[test]
fn create_rejects_page_size_above_65536() {
    let dir = std::env::temp_dir().join(format!("gsql-pgsz-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (ps, ok) in [
        (256u32, false),
        (512, true),
        (1000, false),
        (65536, true),
        (131072, false),
        (1 << 20, false),
    ] {
        let path = dir.join(format!("p{ps}.db"));
        let path = path.to_str().unwrap();
        let _ = std::fs::remove_file(path);
        let r = Connection::create_vfs(&graphitesql::vfs::std_file::StdVfs::new(), path, ps);
        assert_eq!(r.is_ok(), ok, "page size {ps}");
        if let Ok(mut c) = r {
            c.execute("CREATE TABLE t(a)").unwrap();
            c.execute("INSERT INTO t VALUES(1)").unwrap();
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
