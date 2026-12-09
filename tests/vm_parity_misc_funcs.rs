//! The functions and modules of the oracle build beyond the core library:
//! `bytecode` / `tables_used` (ENABLE_BYTECODE_VTAB), `sqlite_stmt`
//! (ENABLE_STMTVTAB), `carray` (ENABLE_CARRAY), unknown functions under
//! EXPLAIN (ENABLE_UNKNOWN_SQL_FUNCTION), the shell extensions' scalar
//! functions, and the functions and modules the `graphitesql` shell
//! registers like the `sqlite3` shell (`completion`, `fsdir`, `stmtrand`,
//! `sha1_query`, `sha3_agg`, `strtod`, `dtostr`, `shell_*`, …) —
//! differential against the pinned `sqlite3` CLI (both shells run the same
//! arguments; their output must be identical).

#![cfg(feature = "std")]

use graphitesql::{CArray, Connection, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// Run `bin :memory: setup sql` in `dir`; stdout + stderr.
fn shell(bin: &str, dir: &Path, args: &[&str]) -> String {
    let o = Command::new(bin)
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&o.stderr));
    s
}

/// A scratch directory with a small tree for `fsdir`.
fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("gsql-misc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("fsd/sub/deep")).unwrap();
    std::fs::write(d.join("fsd/a.txt"), b"hello").unwrap();
    std::fs::write(d.join("fsd/sub/b.bin"), b"xyz").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("a.txt", d.join("fsd/link")).unwrap();
    d
}

/// `(setup, query, needs the VM)`.
type Case = (&'static str, &'static str, bool);

const T: &str = "create table t(a,b); create index i on t(b); \
                 create trigger tr after insert on t begin delete from t where a=new.b; end; \
                 create view v as select * from t;";

const CASES: &[Case] = &[
    // --- library scalar functions (shell extensions graphitesql builds in)
    (
        "",
        "select typeof(sha1('a')), sha1('a'), hex(sha1b('a')), sha1b(null) is null",
        false,
    ),
    (
        "",
        "select is_base85('abc'), is_base85(' a\n'), is_base85('a~'), is_base85(null)",
        false,
    ),
    ("", "select is_base85(1)", false),
    (
        "",
        "select regexpi('A.C','xabc'), regexpi('abc','ABC'), regexpi(null,'a'), regexpi('a',null)",
        false,
    ),
    ("", "select regexpi('(', null)", false),
    (
        "",
        "select ieee754_to_int(1.5), ieee754_to_int(1), ieee754_from_int(4609434218613702656), ieee754_from_int(1.5)",
        false,
    ),
    // --- the shell's functions
    (
        "",
        "select dtostr(0.1), dtostr(1e300,3), dtostr(-0.0), dtostr(1e999), dtostr(-1e999), dtostr(null), dtostr(5,0), dtostr('abc')",
        false,
    ),
    ("", "select dtostr(0.1, 400)", false),
    (
        "",
        "select strtod('1.5e3x'), strtod(' 0x1p4'), strtod('inf'), strtod('abc'), strtod(null), strtod('-nan'), strtod(12)",
        false,
    ),
    (
        "",
        "select lsmode(16877), lsmode(33188), lsmode(41471), lsmode(0), lsmode(null)",
        false,
    ),
    (
        "",
        "select strdup('ab'), typeof(strdup(x'00')), strdup(1.5), strdup(null) is null",
        false,
    ),
    ("", "select shell_putsnl('hi')", false),
    (
        "",
        "select stmtrand(1), stmtrand(5) from generate_series(1,3)",
        false,
    ),
    ("", "select stmtrand()", false),
    (
        "",
        "select hex(sha3_agg(x)), hex(sha3_agg(x,384)) from (select 1 x union all select 'a' union all select null union all select 2.5 union all select x'01')",
        false,
    ),
    ("", "select sha3_agg(1) where 0", false),
    (
        "",
        "select sha1_query('select 1; select ''a'', x''00'', null, 1.5')",
        false,
    ),
    ("", "select sha1_query('create table t(a)')", false),
    (
        "",
        "select sha1_query('select sha1_query(''select 1'')')",
        false,
    ),
    (
        "",
        "select sha1_query('select 1;  select 2'), sha1_query('  select 1')",
        false,
    ),
    (
        "",
        "select shell_add_schema('CREATE TABLE t(a)','aux','t'), shell_add_schema('CREATE TABLE t(a)',null,'t'), shell_add_schema('CREATE TABLE t(a)','my db','t'), shell_add_schema(null,1,2), shell_add_schema(1,2,3)",
        false,
    ),
    (
        "",
        "select shell_module_schema('generate_series'), shell_module_schema('json_each'), shell_module_schema('nosuch')",
        true,
    ),
    ("", "select length(shell_temp_filename('txt'))", false),
    (
        "",
        "select edit('abc','true'), hex(edit(x'01','true')), edit('ab', 'sed -i s/a/z/')",
        false,
    ),
    ("", "select edit(null,'true')", false),
    // --- x IN table / table-valued function
    (
        "create table t(a); insert into t values(2),(7);",
        "select 2 in t, 3 not in main.t, 2 in generate_series(1,3), 5 in generate_series(1,3)",
        false,
    ),
    (
        "create table t(a); insert into t values(2),(7);",
        "explain select 2 in t, 3 not in main.t",
        true,
    ),
    ("create table t(a,b);", "select 1 in t", false),
    // --- ENABLE_UNKNOWN_SQL_FUNCTION
    ("", "explain select nosuch(1)", true),
    ("", "explain select nosuch(1) over ()", true),
    (
        "",
        "explain select count(nosuch(1)) from (select 1) group by nosuch(2)",
        true,
    ),
    ("", "select nosuch(1)", false),
    // --- bytecode / tables_used
    ("", "select * from bytecode('select 1')", true),
    ("", "select * from bytecode('create table x(a)')", true),
    ("", "select * from bytecode('selec 1')", true),
    ("", "select * from bytecode(1)", true),
    ("", "select * from bytecode", true),
    (
        "",
        "select rowid, addr from bytecode('select 1; select 2')",
        true,
    ),
    (
        "",
        "select * from tables_used('select * from sqlite_schema')",
        true,
    ),
    (
        T,
        "select * from bytecode('insert into t values(1,2)')",
        true,
    ),
    (
        T,
        "select * from tables_used('insert into t values(1,2)')",
        true,
    ),
    (
        T,
        "select rowid,* from tables_used('select * from v')",
        true,
    ),
    (
        T,
        "select * from bytecode('insert into t values(1,2)') where subprog is null",
        true,
    ),
    (T, "select * from tables_used('drop table t')", true),
    (
        T,
        "select rowid, * from tables_used('update t set a=1 where b=2')",
        true,
    ),
    (
        "attach ':memory:' as aux; create table aux.x(a); create temp table tt(b);",
        "select * from tables_used('select * from aux.x, tt, temp.sqlite_master')",
        true,
    ),
    (
        "create table p(id primary key); create table c(x references p on delete cascade); pragma foreign_keys=on;",
        "select addr, opcode, subprog from bytecode('delete from p')",
        true,
    ),
    // --- sqlite_stmt (mem is the oracle's allocator's figure)
    (
        "",
        "select sql,ncol,ro,busy,nscan,nsort,naidx,nstep,reprep,run from sqlite_stmt",
        true,
    ),
    (
        "create table t(a);",
        "insert into t select length(sql) from sqlite_stmt; select * from t",
        true,
    ),
    // --- completion
    ("", "select count(*) from completion", true),
    ("", "select * from completion('se')", true),
    (
        "",
        "select * from completion where prefix='ab' and wholeline='select ab'",
        true,
    ),
    (
        "create table tbl1(colx, coly); create table tbl2(colz);",
        "select candidate, phase from completion('co')",
        true,
    ),
    (
        "create table tbl1(colx, coly); create table tbl2(colz);",
        "select rowid, candidate, phase from completion('t') where phase>1",
        true,
    ),
    (
        "create table tbl1(colx, coly);",
        "select candidate, prefix, wholeline from completion where wholeline='select x.co'",
        true,
    ),
    (
        "",
        "select candidate, prefix from completion where wholeline='select x.'",
        true,
    ),
    // --- fsdir
    (
        "",
        "select name, mode, typeof(mtime), quote(data), level from fsdir('fsd') order by name",
        true,
    ),
    (
        "",
        "select name, level from fsdir('fsd') where level<2",
        true,
    ),
    (
        "",
        "select name, level from fsdir('fsd') where level<=2 order by 1",
        true,
    ),
    ("", "select name from fsdir('sub', 'fsd') order by 1", true),
    ("", "select * from fsdir('nosuch')", true),
    ("", "select * from fsdir", true),
    ("", "select * from fsdir(null)", true),
    (
        "",
        "select lsmode(mode), name from fsdir('fsd/a.txt')",
        true,
    ),
];

#[test]
fn shell_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping differential check");
        return;
    }
    let vm = graphitesql::vm::vm_env_enabled();
    let dir = scratch("shell");
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let mut failures = Vec::new();
    for &(setup, sql, needs_vm) in CASES {
        if needs_vm && !vm {
            continue;
        }
        let args = [":memory:", setup, sql];
        let want = shell("sqlite3", &dir, &args);
        let got = shell(g, &dir, &args);
        if want != got {
            failures.push(format!(
                "[{setup}] {sql}\n--- sqlite3:\n{want}--- graphitesql:\n{got}"
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `sqlite_stmt`'s own row: every column but the oracle's `mem` figure.
#[test]
fn sqlite_stmt_self_row() {
    if !sqlite3_available() || !graphitesql::vm::vm_env_enabled() {
        return;
    }
    let dir = std::env::temp_dir();
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let q = "select * from sqlite_stmt";
    let want = shell("sqlite3", &dir, &[":memory:", q]);
    let got = shell(g, &dir, &[":memory:", q]);
    let cut = |s: &str| s.rsplit_once('|').map(|(a, _)| a.to_string());
    assert_eq!(cut(&want), cut(&got));
}

/// The shell's `function_list` / `module_list` rows of the functions and
/// modules of this file are the oracle's.
#[test]
fn lists_include_shell_entries() {
    if !sqlite3_available() {
        return;
    }
    let dir = std::env::temp_dir();
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let mine = [
        "sha1b",
        "sha1_query",
        "sha3_agg",
        "stmtrand",
        "is_base85",
        "regexpi",
        "ieee754_to_int",
        "ieee754_from_int",
        "strdup",
        "lsmode",
        "strtod",
        "dtostr",
        "edit",
        "shell_add_schema",
        "shell_module_schema",
        "shell_putsnl",
        "shell_temp_filename",
        "bytecode",
        "tables_used",
        "sqlite_stmt",
        "completion",
        "fsdir",
    ];
    for q in ["pragma function_list", "pragma module_list"] {
        let want = shell("sqlite3", &dir, &[":memory:", q]);
        let got = shell(g, &dir, &[":memory:", q]);
        for line in want.lines() {
            let name = line.split('|').next().unwrap_or("");
            if mine.contains(&name) {
                assert!(got.lines().any(|l| l == line), "{q}: missing {line}");
            }
        }
    }
}

fn rows(conn: &Connection, sql: &str) -> Vec<Vec<Value>> {
    conn.query(sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .rows
}

#[test]
fn carray_rust_api() {
    if !graphitesql::vm::vm_env_enabled() {
        return;
    }
    let mut conn = Connection::open_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(1),(2),(3),(4),(5);")
        .unwrap();
    conn.bind_carray(1, CArray::Int32(vec![2, 4, 9]));
    assert_eq!(
        rows(&conn, "SELECT group_concat(a) FROM t WHERE a IN carray(?1)"),
        vec![vec![Value::Text("2,4".into())]]
    );
    conn.bind_carray(
        2,
        CArray::Text(vec![Some("x".into()), None, Some("z".into())]),
    );
    assert_eq!(
        rows(&conn, "SELECT quote(value), count, ctype FROM carray(?2)"),
        vec![
            vec![
                Value::Text("'x'".into()),
                Value::Integer(3),
                Value::Text("char*".into())
            ],
            vec![
                Value::Text("NULL".into()),
                Value::Integer(3),
                Value::Text("char*".into())
            ],
            vec![
                Value::Text("'z'".into()),
                Value::Integer(3),
                Value::Text("char*".into())
            ],
        ]
    );
    conn.bind_carray(1, CArray::Double(vec![0.5, 0.25]));
    conn.bind_carray(3, CArray::Blob(vec![Some(vec![1, 2]), None]));
    assert_eq!(
        rows(
            &conn,
            "SELECT (SELECT sum(value) FROM carray(?1)), (SELECT group_concat(quote(value)) FROM carray(?3))"
        ),
        vec![vec![Value::Real(0.75), Value::Text("X'0102',NULL".into())]]
    );
    // Without a binding the table is empty; the parameter reads as NULL.
    conn.clear_carray_bindings();
    assert_eq!(
        rows(&conn, "SELECT count(*), ?1 IS NULL FROM carray(?1)"),
        vec![vec![Value::Integer(0), Value::Integer(1)]]
    );
    // The two- and three-argument forms read a "carray" pointer, which
    // cannot be bound: empty, with the datatype checked.
    conn.bind_carray(1, CArray::Int64(vec![1, 2]));
    assert_eq!(
        rows(&conn, "SELECT count(*) FROM carray(?1, 2)"),
        vec![vec![Value::Integer(0)]]
    );
    let e = conn
        .query("SELECT * FROM carray(?1, 2, 'float')")
        .unwrap_err();
    assert!(e.to_string().contains("unknown datatype: 'float'"), "{e}");
    // carray is in module_list once used.
    let ml: Vec<String> = rows(&conn, "PRAGMA module_list")
        .into_iter()
        .map(|r| match &r[0] {
            Value::Text(t) => t.as_str().to_string(),
            _ => String::new(),
        })
        .collect();
    assert!(ml.iter().any(|m| m == "carray"), "{ml:?}");
}

#[test]
fn bytecode_rust_api() {
    if !graphitesql::vm::vm_env_enabled() {
        return;
    }
    let conn = Connection::open_memory().unwrap();
    let r = rows(&conn, "SELECT opcode FROM bytecode('SELECT 1') LIMIT 2");
    assert_eq!(
        r,
        vec![
            vec![Value::Text("Init".into())],
            vec![Value::Text("Integer".into())]
        ]
    );
    // The library does not register the shell's modules by default.
    assert!(conn.query("SELECT * FROM fsdir('.')").is_err());
    assert!(conn.query("SELECT * FROM completion").is_err());
    conn.register_shell_modules(false);
    assert!(conn.query("SELECT count(*) FROM completion").is_ok());
    assert!(conn.query("SELECT * FROM fsdir('.')").is_err());
}
