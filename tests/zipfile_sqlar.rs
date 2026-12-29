//! The `sqlite3` shell's zlib extensions — the `zipfile` virtual table, the
//! `zipfile()` aggregate, `zipfile_cds()`, `sqlar_compress()` /
//! `sqlar_uncompress()` and `.archive` — differentially against the `sqlite3`
//! CLI (3.55 or later, skipped otherwise): the same input runs through both
//! shells in two fresh directories, and stdout, stderr, the exit status and
//! every file left behind (the ZIP archives, byte for byte) must match. The
//! compressed bytes come from `util::deflate`, so these also check it against
//! the oracle's zlib.

#![cfg(feature = "std")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn sqlite3_355() -> bool {
    let Ok(out) = Command::new("sqlite3").arg("--version").output() else {
        return false;
    };
    let v = String::from_utf8_lossy(&out.stdout);
    let mut it = v
        .split_whitespace()
        .next()
        .unwrap_or("")
        .split('.')
        .map(|p| p.parse::<u32>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0)) >= (3, 55)
}

/// A fresh, empty directory under the temp dir.
fn fresh_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("gsql_zip_{}_{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Every file under `dir` (relative path, contents), sorted.
fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    fn walk(base: &Path, d: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let mut ents: Vec<_> = std::fs::read_dir(d).unwrap().flatten().collect();
        ents.sort_by_key(|e| e.file_name());
        for e in ents {
            let p = e.path();
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().into_owned();
            // graphitesql leaves an empty `-wal` companion next to a database
            // it opened for writing (the engine's, not the archive code's).
            if rel.ends_with("-wal") && p.metadata().is_ok_and(|m| m.len() == 0) {
                continue;
            }
            if p.is_dir() {
                out.push((format!("{rel}/"), Vec::new()));
                walk(base, &p, out);
            } else {
                out.push((rel, std::fs::read(&p).unwrap_or_default()));
            }
        }
    }
    walk(dir, dir, &mut out);
    out
}

type Outcome = (String, String, i32, Vec<(String, Vec<u8>)>);

/// Run `bin args` in `dir` (after `setup` populated it).
fn run_in(bin: &str, dir: &Path, args: &[&str]) -> Outcome {
    let out = Command::new(bin)
        .args(args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
        tree(dir),
    )
}

/// Run `args` through both shells, each in its own copy of the directory
/// `setup` builds, and compare everything.
fn check(tag: &str, setup: &dyn Fn(&Path), args: &[&str]) {
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let ds = fresh_dir(&format!("{tag}_s"));
    let dg = fresh_dir(&format!("{tag}_g"));
    setup(&ds);
    setup(&dg);
    let s = run_in("sqlite3", &ds, args);
    let r = run_in(g, &dg, args);
    assert_eq!(s.0, r.0, "stdout mismatch for `{tag}`: {args:?}");
    assert_eq!(s.1, r.1, "stderr mismatch for `{tag}`: {args:?}");
    assert_eq!(s.2, r.2, "exit status mismatch for `{tag}`: {args:?}");
    let names = |t: &[(String, Vec<u8>)]| t.iter().map(|x| x.0.clone()).collect::<Vec<_>>();
    assert_eq!(names(&s.3), names(&r.3), "files mismatch for `{tag}`");
    for ((n, a), (_, b)) in s.3.iter().zip(r.3.iter()) {
        if n.ends_with(".sqlar") {
            // An SQL archive: compare the archived rows (the database pages
            // need not be identical).
            let rows = |d: &Path| {
                Command::new("sqlite3")
                    .arg(d.join(n))
                    .arg("SELECT name, mode, mtime, sz, hex(data) FROM sqlar ORDER BY name")
                    .output()
                    .map(|o| o.stdout)
                    .unwrap_or_default()
            };
            assert_eq!(rows(&ds), rows(&dg), "archive `{n}` differs for `{tag}`");
            continue;
        }
        assert!(a == b, "file `{n}` differs for `{tag}`");
    }
    let _ = std::fs::remove_dir_all(&ds);
    let _ = std::fs::remove_dir_all(&dg);
}

fn nothing(_: &Path) {}

/// Some files to archive: text, repetitive, random-ish binary, empty, a
/// subdirectory. Fixed mtimes, so the archives are reproducible.
fn files(d: &Path) {
    let src = d.join("src");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    let mut text = String::new();
    for i in 0..2000 {
        text.push_str(&format!(
            "line {i}: the quick brown fox {}\n",
            i * 7919 % 1013
        ));
    }
    std::fs::write(src.join("a.txt"), &text).unwrap();
    std::fs::write(src.join("zeros.bin"), vec![0u8; 70_000]).unwrap();
    let mut x: u32 = 12345;
    let rnd: Vec<u8> = (0..5000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    std::fs::write(src.join("sub/rnd.bin"), rnd).unwrap();
    std::fs::write(src.join("sub/empty"), b"").unwrap();
    for p in ["a.txt", "zeros.bin", "sub/rnd.bin", "sub/empty", "sub", ""] {
        let f = src.join(p);
        let t = std::fs::File::options()
            .read(true)
            .open(&f)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000));
        let _ = t;
    }
}

#[test]
fn zipfile_table_writes_identical_archives() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let base = "CREATE VIRTUAL TABLE z USING zipfile('t.zip');\
        INSERT INTO z(name,mode,mtime,data) VALUES\
          ('hello.txt',NULL,1700000000,'hello hello hello hello world'),\
          ('dir/',NULL,1700000000,NULL),\
          ('big.bin',NULL,1700000000,zeroblob(100000)),\
          ('s.txt','-rw-------',1700000001,'x'),\
          ('m8',NULL,5,'abc'),('l','lrwxrwxrwx',6,'target');\
        INSERT INTO z(name,mtime,data,method) VALUES('stored',7,'aaaaaaaaaaaaaaaaaaaa',0),('deflated',8,'ab',8);";
    let cases: &[(&str, String)] = &[
        (
            "read",
            format!(
                "{base} SELECT name,mode,mtime,sz,length(rawdata),hex(data),method FROM z;\
                 SELECT name,sz,method FROM zipfile('t.zip');"
            ),
        ),
        ("cds", format!("{base} SELECT name, zipfile_cds(z) FROM z;")),
        (
            "dml",
            format!(
                "{base} UPDATE z SET name='renamed.txt' WHERE name='hello.txt';\
                 DELETE FROM z WHERE name='s.txt'; UPDATE z SET mtime=1600000000 WHERE name='dir/';\
                 UPDATE z SET data='new data new data new data' WHERE name='m8';\
                 UPDATE z SET method=0 WHERE name='deflated';\
                 SELECT name,mode,mtime,sz,method,data FROM z;"
            ),
        ),
        (
            "txn",
            "CREATE VIRTUAL TABLE z USING zipfile('b.zip'); BEGIN;\
             INSERT INTO z(name,mtime,data) VALUES('a',1,'x');\
             INSERT INTO z(name,mtime,data) VALUES('b',5,'yyyyyyyyyyyyyyyyyyyyyyyyyyy'); ROLLBACK;\
             SELECT name,sz FROM z; BEGIN; INSERT INTO z(name,mtime,data) VALUES('c',7,'zz');\
             COMMIT; SELECT name, sz, method FROM z;"
                .to_string(),
        ),
        (
            "conflicts",
            "CREATE VIRTUAL TABLE z USING zipfile('c.zip');\
             INSERT INTO z(name,mtime,data) VALUES('a',1,'x');\
             INSERT OR IGNORE INTO z(name,mtime,data) VALUES('a',3,'z');\
             INSERT OR REPLACE INTO z(name,mtime,data) VALUES('a/',4,'w');\
             INSERT INTO z(name,mtime,data) VALUES('b',1,'x'),('c',1,'y');\
             UPDATE OR REPLACE z SET name='c' WHERE name='b';\
             SELECT name,mtime,data FROM z; INSERT INTO z(name,mtime,data) VALUES('c',2,'y');"
                .to_string(),
        ),
    ];
    for (tag, sql) in cases {
        check(tag, &nothing, &[":memory:", sql]);
    }
    // Each error on its own (the command-line SQL stops at the first).
    let errs = [
        "INSERT INTO z(name,mtime,data,method) VALUES('o',5,'abc',3);",
        "INSERT INTO z(name,sz,data) VALUES('p',1,'x');",
        "INSERT INTO z(name,rawdata,data) VALUES('p',1,'x');",
        "INSERT INTO z(name,mtime,mode,data) VALUES('q',1,'drwxr-xr-x','x');",
        "INSERT INTO z(name,mtime,mode) VALUES('r',1,'-rw-r--r--');",
        "INSERT INTO z(name,mtime,mode) VALUES('s',1,'-rw-r--rZ-');",
        "INSERT INTO z(name,mtime,data) VALUES(printf('%.300c','x'),1,'y');",
        "UPDATE z SET rawdata=x'00';",
        "UPDATE z SET sz=4;",
    ];
    for (i, e) in errs.iter().enumerate() {
        let sql = format!(
            "CREATE VIRTUAL TABLE z USING zipfile('e.zip'); \
             INSERT INTO z(name,mtime,data) VALUES('a',1,'x'); {e}"
        );
        check(&format!("err{i}"), &nothing, &[":memory:", &sql]);
    }
    for (i, sql) in [
        "CREATE VIRTUAL TABLE z USING zipfile;",
        "CREATE VIRTUAL TABLE z USING zipfile('a','b');",
        "CREATE VIRTUAL TABLE zipfile USING zipfile; INSERT INTO zipfile(name,data) VALUES('a','b');",
        "SELECT * FROM zipfile;",
        "SELECT * FROM zipfile(NULL);",
        "SELECT * FROM zipfile('nonexistent.zip');",
        "SELECT * FROM zipfile(x'');",
        "SELECT * FROM zipfile(x'504b0506000000000100010030000000000000000000');",
        "SELECT zipfile_cds(1);",
    ]
    .iter()
    .enumerate()
    {
        check(&format!("misc{i}"), &nothing, &[":memory:", sql]);
    }
}

#[test]
fn zipfile_aggregate_and_sqlar() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let cases = [
        "SELECT hex(zipfile(name, mode, mtime, data)) FROM (\
           SELECT 'a.txt' name, NULL mode, 1700000000 mtime, \
             'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' data \
           UNION ALL SELECT 'd', 'drwxr-xr-x', 1600000000, NULL \
           UNION ALL SELECT 'e//', NULL, 1, NULL \
           UNION ALL SELECT 'b.bin', 420, 1700000000, x'' \
           UNION ALL SELECT 'c.txt', '-rw-r--r--', 1700000000, 'abc');",
        // Without an mtime the entry is stamped with the current time, so
        // only its length is compared (the two shells can straddle a second).
        "SELECT length(zipfile('x', 'hello world hello world hello world')), \
           hex(zipfile('y', NULL, 5, 'hello world hello world hello world', 0)), \
           hex(zipfile('z', NULL, 5, 'hi', 8));",
        "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<300) \
           SELECT hex(zipfile('f' || i, NULL, 1700000000 + i, \
             printf('%.*c', i * 37 % 5000, char(65 + i % 26)) || randomblob(0) IS NULL)) FROM c;",
        "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<50) \
           SELECT length(zipfile('f' || i, NULL, 1, printf('%.*c', i*1000, 'q'))) FROM c;",
        "CREATE TABLE t(z); INSERT INTO t SELECT zipfile(name, NULL, 1700000000, data) FROM \
           (SELECT 'a.txt' name, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' data \
            UNION ALL SELECT 'b', 'b'); \
           SELECT name, mode, mtime, sz, method, data, zipfile_cds(f.z) FROM t, zipfile(t.z) f;",
        "SELECT name, mode, mtime, sz, method, data FROM zipfile((SELECT zipfile(name, mode, \
           mtime, data) FROM (SELECT 'a.txt' name, NULL mode, 1700000000 mtime, \
           'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' data \
           UNION ALL SELECT 'd', 'drwxr-xr-x', 1600000000, NULL)));",
        "SELECT zipfile('a');",
        "SELECT zipfile(NULL, 'x');",
        "SELECT zipfile('a/', 'x');",
        "SELECT zipfile('a', NULL, 1, 'x', 3);",
        "SELECT zipfile('a', 'zzz', 1, 'x');",
        "SELECT zipfile('a', 'drwxr-xr-x', 1, 'x');",
        "SELECT zipfile(name, data) FROM (SELECT 1 name, 2 data WHERE 0);",
        "SELECT hex(sqlar_compress(x'')), hex(sqlar_compress(zeroblob(1000))), \
           hex(sqlar_compress('text text text text text text text')), sqlar_compress(NULL), \
           sqlar_compress(12), hex(sqlar_compress(CAST(printf('%.5000c','a') AS BLOB)));",
        "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM c WHERE i<200) \
           SELECT hex(sqlar_compress(CAST(printf('%d %.*c %d', i, i*131 % 9000, 'x', i*i) AS BLOB))) FROM c;",
        "SELECT hex(sqlar_uncompress(sqlar_compress(zeroblob(1000)), 1000)), \
           sqlar_uncompress('abc', 3), sqlar_uncompress('abc', 0), sqlar_uncompress('abc', -1), \
           length(sqlar_uncompress(sqlar_compress(zeroblob(1000)), 2000));",
        "SELECT sqlar_uncompress(x'0102', 10);",
        "SELECT sqlar_uncompress(sqlar_compress(zeroblob(1000)), 500);",
        "SELECT sqlar_compress(1,2);",
        "SELECT * FROM pragma_function_list WHERE name LIKE '%zip%' OR name LIKE 'sqlar%' \
           ORDER BY 1,2,3,4,5,6;",
        "SELECT name FROM pragma_module_list WHERE name='zipfile';",
    ];
    for (i, sql) in cases.iter().enumerate() {
        check(&format!("agg{i}"), &nothing, &[":memory:", sql]);
    }
    // Under --safe none of it exists.
    check(
        "safe",
        &nothing,
        &["-safe", ":memory:", "SELECT sqlar_compress(x'00');"],
    );
}

#[test]
fn archive_command() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let cases: &[&[&str]] = &[
        &["-A", "-cf", "out.zip", "src"],
        &["-A", "-cvf", "out.sqlar", "src"],
        // (A ZIP dry run names a random temp table.)
        &["-A", "-cf", "out.sqlar", "-n", "src"],
        &["-A", "-tvf", "missing.sqlar"],
        &["-A", "-tf", "src/a.txt"],
        &["-A", "--help"],
        &["-A"],
        &["-A", "-q"],
        &["-A", "-cx"],
    ];
    for (i, args) in cases.iter().enumerate() {
        check(&format!("ar{i}"), &files, args);
    }
    // Create, then list / extract / update / remove.
    for (i, (fmt, then)) in [
        ("zip", &["-tvf", "a.zip"][..]),
        ("zip", &["-tf", "a.zip", "src/a.txt"][..]),
        ("zip", &["-tf", "a.zip", "nope"][..]),
        ("zip", &["-xvf", "a.zip", "-C", "out"][..]),
        ("zip", &["-rf", "a.zip", "src/zeros.bin"][..]),
        ("zip", &["-uvf", "a.zip", "src"][..]),
        ("sqlar", &["-tvf", "a.sqlar"][..]),
        ("sqlar", &["-xf", "a.sqlar", "-C", "out"][..]),
        ("sqlar", &["-tgf", "a.sqlar", "src/*.txt"][..]),
        ("sqlar", &["-rf", "a.sqlar", "src/sub"][..]),
    ]
    .into_iter()
    .enumerate()
    {
        let archive = if fmt == "zip" { "a.zip" } else { "a.sqlar" };
        let setup = move |d: &Path| {
            files(d);
            std::fs::create_dir_all(d.join("out")).unwrap();
            let st = Command::new("sqlite3")
                .args(["-A", "-cf", archive, "src"])
                .current_dir(d)
                .status()
                .unwrap();
            assert!(st.success());
        };
        let mut args = vec!["-A"];
        args.extend_from_slice(then);
        check(&format!("arx{i}"), &setup, &args);
    }
    // The `.archive` dot-command and `-zip` / .open --zip on the shell's
    // own database.
    let setup = |d: &Path| {
        files(d);
        let st = Command::new("sqlite3")
            .args(["-A", "-cf", "a.zip", "src"])
            .current_dir(d)
            .status()
            .unwrap();
        assert!(st.success());
    };
    check("dotar", &setup, &[":memory:", ".archive -tf a.zip"]);
    check(
        "dotar2",
        &setup,
        &["a.zip", ".ar -tv", "SELECT name, sz FROM zip"],
    );
    check(
        "zipopen",
        &setup,
        &[
            "-zip",
            "a.zip",
            "SELECT name, mode, sz, method FROM zip ORDER BY name",
        ],
    );
    check(
        "dotopen",
        &setup,
        &[
            ":memory:",
            ".open --zip a.zip",
            "SELECT name, sz FROM zip WHERE name LIKE '%.txt'",
        ],
    );
}

/// The library alone: `register_shell_modules(true)` gives a connection the
/// `zipfile` table (no oracle needed).
#[test]
fn library_round_trip() {
    let dir = fresh_dir("lib");
    let path = dir.join("lib.zip");
    let p = path.to_string_lossy().replace('\'', "''");
    let mut conn = graphitesql::Connection::open_memory().unwrap();
    assert!(
        conn.execute(&format!("CREATE VIRTUAL TABLE z USING zipfile('{p}')"))
            .is_err(),
        "zipfile is not registered by default"
    );
    conn.register_shell_modules(true);
    conn.execute(&format!("CREATE VIRTUAL TABLE z USING zipfile('{p}')"))
        .unwrap();
    conn.execute(
        "INSERT INTO z(name, mtime, data) VALUES('a', 1700000000, zeroblob(5000)), ('d/', 1, NULL)",
    )
    .unwrap();
    let r = conn
        .query("SELECT name, sz, method, length(rawdata), data = zeroblob(5000) FROM z")
        .unwrap();
    assert_eq!(r.rows.len(), 2);
    assert_eq!(r.rows[0][0], graphitesql::Value::Text("a".into()));
    assert_eq!(r.rows[0][1], graphitesql::Value::Integer(5000));
    assert_eq!(r.rows[0][2], graphitesql::Value::Integer(8));
    assert_eq!(r.rows[0][4], graphitesql::Value::Integer(1));
    let bytes = std::fs::read(&path).unwrap();
    let r2 = conn
        .query_params(
            "SELECT name FROM zipfile(?1)",
            &graphitesql::exec::eval::Params {
                positional: vec![graphitesql::Value::Blob(bytes)],
                named: vec![],
            },
        )
        .unwrap();
    assert_eq!(r2.rows.len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}
