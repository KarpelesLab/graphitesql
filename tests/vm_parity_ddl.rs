//! DDL / transaction parity gate for the SQLite-port VM
//! (`src/vm/codegen/{ddl,txn,vacuum}.rs`, `src/vm/vdbe/exec_ddl.rs`): every
//! statement shape the VM compiles must list `EXPLAIN` rows byte-identical to
//! the real `sqlite3` 3.55.0, and scripts of schema changes and transaction
//! control must leave the same catalog, contents and errors on the VM, on the
//! oracle and on the legacy engine, with the VM-written database passing the
//! oracle's `PRAGMA integrity_check`.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

/// The schema every `EXPLAIN` runs against.
const SCHEMA: &[&str] = &[
    "create table t0(x)",
    "create table t1(a integer primary key, b text, c)",
    "create index t1b on t1(b)",
    "create table t2(p, q unique, r)",
    "create view v0 as select * from t1",
    "create table t3(z)",
    "create trigger tr0 after insert on t3 begin select 1; end",
    "create table t4(a integer primary key autoincrement, b)",
    "create table w5(k text primary key, v) without rowid",
    "create table g6(a, b as (a * 2), c as (a + 1) stored)",
];

/// Statements whose bytecode must match the oracle's.
const CORPUS: &[&str] = &[
    // transaction control
    "begin",
    "begin deferred",
    "begin transaction",
    "begin immediate",
    "begin exclusive transaction",
    "commit",
    "end",
    "commit transaction",
    "rollback",
    "rollback transaction",
    "savepoint s1",
    "release s1",
    "release savepoint s1",
    "rollback to s1",
    "rollback transaction to savepoint s1",
    // CREATE TABLE
    "create table n1(a, b, c)",
    "create table n1(a integer primary key, b text unique, c)",
    "create table main.n1(a int not null, b real default 1.5, c text collate nocase)",
    "create table n1(a, b, primary key(a, b))",
    "create table n1(a primary key, b unique, c unique, unique(b, c), unique(b))",
    "create table n1(a unique on conflict replace, b unique)",
    "create table n1(\"x y\" text, [q] blob)",
    "create table n1(a integer, b text, c any) strict",
    "create table if not exists t0(y)",
    "create table if not exists n1(y)",
    "CREATE TABLE n1 ( a , b ) ;",
    "create table n1(a integer primary key autoincrement, b)",
    // CREATE INDEX
    "create index i1 on t1(c)",
    "create unique index i1 on t1(b, c)",
    "create index if not exists i1 on t2(p desc, r collate nocase)",
    "create index if not exists t1b on t1(c)",
    "create unique index main.i1 on t2(q)",
    // CREATE VIEW
    "create view v1 as select 1",
    "create view v1(a, b) as select b, c from t1 where a > 5",
    "create view if not exists v0 as select 2",
    "create view if not exists v1 as select * from t1 join t2 on a = p",
    "create view main.v1 as select * from nosuch",
    // CREATE TRIGGER
    "create trigger tr1 after insert on t1 begin select 1; end",
    "create trigger if not exists tr1 before delete on t1 when old.a > 5 begin delete from t2 where p = old.a; insert into t0 values(old.b); end",
    "create trigger if not exists tr0 after insert on t3 begin select 2; end",
    "create trigger main.tr1 after update of b on t1 for each row begin update t2 set q = new.b where p = new.a; end",
    "create trigger tr1 instead of insert on v0 begin insert into t1(b) values(new.b); end",
    "CREATE TRIGGER \"it's\" AFTER INSERT ON t0 BEGIN SELECT 'a''b'; END",
    "create trigger tc before insert on t1 begin select case when new.a < 0 then raise(abort, 'neg') end; end",
    // PRAGMA (header values)
    "pragma table_info(t1)",
    "pragma table_xinfo('t2')",
    "pragma main.table_info(t0)",
    "pragma table_info(nope)",
    "pragma user_version",
    "pragma user_version = 5",
    "PRAGMA main.application_id = -3",
    "pragma application_id(7)",
    "pragma schema_version",
    "pragma data_version",
    "pragma freelist_count",
    // ALTER TABLE … ADD COLUMN
    "alter table t0 add column y",
    "alter table t1 add d int default 5",
    "ALTER TABLE main.t2 ADD COLUMN s text collate nocase not null default 'x' ;",
    "alter table t1 add column e real default -1.5",
    "alter table t2 add column f default null",
    // ATTACH / DETACH
    "attach 'x.db' as aux",
    "attach database ':memory:' as m2",
    "attach x as y",
    "detach aux",
    "detach database m2",
    // Expression / partial indexes, WITHOUT ROWID and generated columns
    "create index ie on t1(b || c)",
    "create index ip on t1(c) where c > 0",
    "create unique index iu on t1(c, lower(b)) where b is not null",
    "create index iw on w5(v)",
    "create unique index iw2 on w5(v, k)",
    "create index ig on g6(b)",
    "create index ig2 on g6(c, a)",
    "drop table w5",
    "drop table g6",
    "reindex w5",
    "reindex g6",
    "alter table w5 add column z",
    "pragma table_info(w5)",
    // CREATE TABLE … AS SELECT
    "create table n1 as select a, b || 'x' as bx, 1.5, c from t1 where a > 1",
    "create table n2 as select * from t0",
    "create table n3 as select count(*), max(b) from t1 group by c order by 1",
    "create table \"select\" as select p as \"key\", q \"a b\", r + 1, cast(p as real) from t2 union all select 1, 2, 3, 4",
    "create table if not exists t0 as select 1",
    "create table n4 as select x as aaaaaaaaaaaaaa, x as bbbbbbbbbbbbbbbbbbb, x as cccccccccccccccc from t0",
    // REINDEX
    "reindex t1b",
    "reindex t1",
    "reindex main.t2",
    "reindex nocase",
    "reindex t0",
    // DROP
    "drop table t0",
    "drop table t1",
    "drop table main.t2",
    "drop table if exists nope",
    "drop table t4",
    "drop table t3",
    "drop view v0",
    "drop view if exists nope",
    "drop index t1b",
    "drop index if exists nope",
    "drop trigger tr0",
    "drop trigger if exists nope",
    // VACUUM
    "vacuum",
    "vacuum main",
    "vacuum temp",
    "vacuum into 'nowhere.db'",
    "vacuum main into 'x'",
];

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("graphite-vm-ddl-{}-{tag}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

fn oracle_explain(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".explain off")
        .arg("-list")
        .arg(db)
        .arg(format!("EXPLAIN {sql}"))
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

fn field(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => r.to_string(),
        Value::Text(t) => String::from_utf8_lossy(t.as_bytes()).into_owned(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

fn graphite_explain(db: &Path, sql: &str) -> String {
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let r = match conn.query(&format!("EXPLAIN {sql}")) {
        Ok(r) => r,
        Err(e) => return format!("error: {e}"),
    };
    // The CLI shows control characters as `^X`.
    let caret = |s: String| {
        s.chars()
            .flat_map(|c| {
                if (c as u32) < 0x20 && c != '\n' && c != '\t' {
                    vec!['^', char::from(c as u8 + 0x40)]
                } else {
                    vec![c]
                }
            })
            .collect::<String>()
    };
    r.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| caret(field(v)))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn create_schema(db: &Path) {
    let st = Command::new("sqlite3")
        .arg(db)
        .arg(SCHEMA.join(";\n"))
        .status()
        .unwrap();
    assert!(st.success());
}

#[test]
fn ddl_explain_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb("explain");
    create_schema(&db);
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let mut failures = Vec::new();
    for sql in CORPUS {
        if !conn.vm_compiles(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
            continue;
        }
        let want = oracle_explain(&db, sql);
        let got = graphite_explain(&db, sql);
        if want != got {
            failures.push(format!(
                "--- {sql}\n=== sqlite3:\n{want}\n=== graphite:\n{got}\n"
            ));
        }
    }
    drop(conn);
    let _ = std::fs::remove_file(&db);
    assert!(
        failures.is_empty(),
        "{} of {} statements differ:\n{}",
        failures.len(),
        CORPUS.len(),
        failures.join("\n")
    );
}

/// Scripts run start to finish on a fresh database (one `sqlite3` process
/// for the oracle, so transactions span statements). Every statement must
/// compile on the VM unless listed in [`LEGACY_OK`].
const SCRIPTS: &[&[&str]] = &[
    &[
        "create table a(x)",
        "commit",
        "rollback",
        "begin",
        "insert into a values(1)",
        "begin",
        "commit",
        "commit",
        "begin immediate",
        "insert into a values(2)",
        "rollback",
        "begin exclusive",
        "insert into a values(3)",
        "end",
    ],
    &[
        "create table a(x)",
        "savepoint s1",
        "insert into a values(1)",
        "savepoint s2",
        "insert into a values(2)",
        "rollback to s2",
        "insert into a values(3)",
        "release s1",
        "release nope",
        "savepoint s3",
        "begin",
        "insert into a values(4)",
        "rollback to s3",
        "insert into a values(5)",
        "commit",
        "savepoint s4",
        "insert into a values(6)",
        "rollback",
    ],
    &[
        "create table a(x)",
        "insert into a values(1),(2),(3)",
        "delete from a where x = 2",
        "vacuum",
        "vacuum main",
        "vacuum temp",
        "begin",
        "vacuum",
        "commit",
    ],
    &[
        "create table a(x)",
        "attach ':memory:' as m",
        "attach '' as m",
        "attach '' as main",
        "detach m",
        "detach m",
        "detach main",
        "insert into a values(1)",
    ],
    &[
        // (A first header write on an empty file leaves text encoding 0,
        // which graphitesql refuses to open: create a table first.)
        "create table a(x)",
        "pragma user_version = 7",
        "begin",
        "pragma application_id = 9",
        "rollback",
        "pragma application_id = -10",
        "savepoint a",
        "pragma user_version = 8",
        "release a",
    ],
    &[
        "create table t(a integer primary key, b text, c)",
        "insert into t values(1, 'x', 3), (2, 'y', 3), (3, 'x', 4)",
        "create index tb on t(c)",
        "create index tb on t(c)",
        "create index if not exists tb on t(b)",
        "create unique index tu on t(b)",
        "create unique index tc2 on t(c, b)",
        "create index t on t(c)",
        "create view v as select a, b from t where c > 3",
        "create view v as select 2",
        "create view if not exists v as select 2",
        "insert into t values(4, 'x', 4)",
        "reindex tb",
        "reindex t",
        "reindex binary",
        "reindex",
        "reindex nope",
        "reindex main.tu",
    ],
    &[
        "create table t(a integer primary key, b unique, c)",
        "create index tc on t(c)",
        "create table u(x)",
        "create table w(p integer primary key autoincrement, q)",
        "insert into t values(1, 2, 3), (4, 5, 6)",
        "insert into u values(1)",
        "insert into w(q) values(1)",
        "create view v as select * from t",
        "create trigger tr after insert on u begin select 1; end",
        "create trigger tr3 after update on u begin select 3; end",
        "create trigger tr2 after delete on t begin insert into u values(old.a); end",
        "create trigger tr2 after delete on t begin select 1; end",
        "create trigger if not exists tr2 after delete on t begin select 1; end",
        "create trigger tv instead of delete on v begin select 1; end",
        "create trigger tv2 after delete on v begin select 1; end",
        "delete from t where a = 1",
        "drop trigger tr2",
        "drop trigger tv",
        "drop index tc",
        "drop index tc",
        "drop index if exists tc",
        "drop table v",
        "drop view t",
        "drop view v",
        "drop view if exists v",
        "drop table t",
        "drop table if exists t",
        "drop table if exists sqlite_master",
        "drop table w",
        "begin",
        "drop table u",
        "rollback",
        "drop trigger tr",
        "drop trigger if exists tr",
        "drop table u",
        "create table t(n)",
        "insert into t values(9)",
    ],
];

// (scripts continue)
const SCRIPTS2: &[&[&str]] = &[&[
    "create table src(a integer, b text, c)",
    "insert into src values(1, 'one', 1.5), (2, 'two', null), (3, 'three', x'01')",
    "create table cp as select * from src where a >= 2",
    "create table cp2 as select a * 2 as d, upper(b), typeof(c) from src order by a desc",
    "create table cp as select 1",
    "create table cp3 as select * from cp join cp2 on d = a * 2",
    "create table al(a integer primary key, b, unique(b), check(a > 0))",
    "insert into al values(1, 2)",
    "alter table al add column c default 7",
    "alter table al add column c",
    "alter table al add column d not null",
    "alter table al add column e not null default 'z'",
    "alter table al add column rowid",
    "alter table al add column f unique",
    "alter table al add column \"g h\" varchar(10) /* trailing */",
    "insert into al(a, b) values(2, 3)",
    "create table al2(\"x\" , y)",
    "alter table al2 add z",
    "create table a(x)",
    "create table b(p integer primary key, q text unique, r)",
    "create table if not exists a(y)",
    "insert into b values(1, 'one', 1.5)",
    "insert into b values(2, 'two', null)",
    "create table c(k, v, primary key(k, v), unique(v)) ",
    "create table \"Odd Name\"([w] int not null default -1, x real default 2.5 , y text collate nocase)",
    "insert into \"Odd Name\"(y) values('Y')",
    "begin",
    "create table d(z unique on conflict replace)",
    "insert into d values(1),(1)",
    "rollback",
    "begin",
    "create table e(z)",
    "insert into e values(1)",
    "commit",
    "create table e(q)",
    "create table st(a integer, b text, c any) strict",
    "insert into st values(1, 'x', 2.5)",
]];

/// Statements the VM declines today (they run on legacy).
const LEGACY_OK: &[&str] = &[
    "create table cp as select 1",
    "insert into src values(1, 'one', 1.5), (2, 'two', null), (3, 'three', x'01')",
    "reindex main.tu",
    "create table al(a integer primary key, b, unique(b), check(a > 0))",
    "insert into a values(1)",
    "insert into al values(1, 2)",
    "alter table al add column c",
    "alter table al add column d not null",
    "alter table al add column rowid",
    "alter table al add column f unique",
    "insert into al(a, b) values(2, 3)",
    "reindex nope",
    "drop table if exists sqlite_master",
    "create trigger tr2 after delete on t begin select 1; end",
    "create trigger tv2 after delete on v begin select 1; end",
    "delete from t where a = 1",
    "insert into ai(b) values('x')",
    "insert into ai2 values(null)",
    "insert into t values(1, 2, 3), (4, 5, 6)",
    "insert into u values(1)",
    "insert into w(q) values(1)",
    "create trigger tr after insert on u begin select 1; end",
    "drop index tc",
    "drop table v",
    "drop view t",
    "insert into t values(9)",
    "insert into t values(1, 'x', 3), (2, 'y', 3), (3, 'x', 4)",
    "create index tb on t(c)",
    "create index t on t(c)",
    "create view v as select 2",
    "select * from v",
    "insert into t values(4, 'x', 4)",
    "insert into b values(1, 'one', 1.5)",
    "insert into b values(2, 'two', null)",
    "insert into \"Odd Name\"(y) values('Y')",
    "insert into d values(1),(1)",
    "insert into e values(1)",
    "create table e(q)",
    "insert into st values(1, 'x', 2.5)",
    "insert into a values(1)",
    "insert into a values(2)",
    "insert into a values(3)",
    "insert into a values(4)",
    "insert into a values(5)",
    "insert into a values(6)",
    "insert into a values(1),(2),(3)",
    "delete from a where x = 2",
];

/// Errors of a script run by the oracle, in order.
fn oracle_script(db: &Path, script: &[&str]) -> Vec<String> {
    let mut child = Command::new("sqlite3")
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = String::new();
    for s in script {
        input.push_str(s);
        input.push_str(";\n");
    }
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter_map(|l| {
            let (_, rest) = l.split_once("rror near line ")?;
            let (_, msg) = rest.split_once(": ")?;
            Some(msg.to_string())
        })
        .collect()
}

/// An error's message as the CLI prints it.
fn message(e: &graphitesql::Error) -> String {
    let s = e.to_string();
    s.strip_prefix("error: ").map_or(s.clone(), str::to_string)
}

/// `.mode quote` rendering of a value.
fn quote(v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => format!("{r}"),
        Value::Text(t) => format!(
            "'{}'",
            String::from_utf8_lossy(t.as_bytes()).replace('\'', "''")
        ),
        Value::Blob(b) => {
            let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
            format!("x'{hex}'")
        }
    }
}

const DUMP_SCHEMA: &str = "select type, name, tbl_name, sql from sqlite_schema order by rowid";

/// The catalog and every table's rows.
fn graphite_dump(conn: &Connection) -> String {
    let r = conn.query(DUMP_SCHEMA).unwrap();
    let mut out = String::new();
    for pragma in ["user_version", "application_id"] {
        let v = conn.query(&format!("pragma {pragma}")).unwrap();
        out.push_str(&format!("{pragma}={}\n", quote(&v.rows[0][0])));
    }
    let mut tables = Vec::new();
    for row in &r.rows {
        out.push_str(&row.iter().map(quote).collect::<Vec<_>>().join(","));
        out.push('\n');
        if field(&row[0]) == "table" {
            tables.push(field(&row[1]));
        }
    }
    for t in tables {
        let r = conn.query(&format!("select * from \"{t}\"")).unwrap();
        out.push_str(&format!("{t}:\n"));
        for row in &r.rows {
            out.push_str(&row.iter().map(quote).collect::<Vec<_>>().join(","));
            out.push('\n');
        }
    }
    out
}

fn oracle_dump(db: &Path) -> String {
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    graphite_dump(&conn)
}

fn oracle_run(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3").arg(db).arg(sql).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

#[test]
fn ddl_results_match_sqlite_and_legacy() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let mut failures = Vec::new();
    let mut on_vm = 0;
    let mut total = 0;
    for (n, script) in SCRIPTS.iter().chain(SCRIPTS2).enumerate() {
        let (odb, vdb, ldb) = (
            tmpdb(&format!("oracle{n}")),
            tmpdb(&format!("vm{n}")),
            tmpdb(&format!("legacy{n}")),
        );
        let want_errs = oracle_script(&odb, script);
        let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
        let mut legacy = Connection::create(ldb.to_str().unwrap()).unwrap();
        vm.set_use_vm(true);
        legacy.set_use_vm(false);
        let mut vm_errs = Vec::new();
        let mut legacy_errs = Vec::new();
        for sql in script.iter() {
            total += 1;
            if vm.vm_compiles(sql) {
                on_vm += 1;
            } else if !LEGACY_OK.contains(sql) {
                failures.push(format!("--- script {n}: {sql}\nVM does not compile it"));
            }
            if let Err(e) = vm.execute(sql) {
                vm_errs.push(message(&e));
            }
            if let Err(e) = legacy.execute(sql) {
                legacy_errs.push(message(&e));
            }
        }
        if vm_errs != want_errs {
            failures.push(format!(
                "--- script {n}: errors\nsqlite3: {want_errs:?}\nvm:      {vm_errs:?}\nlegacy:  {legacy_errs:?}"
            ));
        }
        drop(vm);
        drop(legacy);
        let (dv, dl, dor) = (oracle_dump(&vdb), oracle_dump(&ldb), oracle_dump(&odb));
        if dv != dor {
            failures.push(format!(
                "--- script {n}: contents\nsqlite3:\n{dor}\nvm:\n{dv}\nlegacy:\n{dl}"
            ));
        }
        let ic = oracle_run(&vdb, "pragma integrity_check");
        if ic != "ok" {
            failures.push(format!(
                "--- script {n}: integrity_check of the VM database: {ic}"
            ));
        }
        for p in [&odb, &vdb, &ldb] {
            let _ = std::fs::remove_file(p);
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures ({on_vm} of {total} statements ran on the VM):\n{}",
        failures.len(),
        failures.join("\n")
    );
    eprintln!("{on_vm} of {total} statements ran on the VM");
}

/// `VACUUM INTO` on the VM: the copy holds the same catalog and rows and
/// passes the oracle's integrity check; the errors match sqlite3's.
#[test]
fn vacuum_into_on_vm() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let (src, dst) = (tmpdb("vsrc"), tmpdb("vdst"));
    let mut c = Connection::create(src.to_str().unwrap()).unwrap();
    c.set_use_vm(true);
    for sql in [
        "create table t(a integer primary key, b text unique)",
        "insert into t values(1, 'x'), (2, 'y')",
        "create index tb on t(b, a)",
        "delete from t where a = 1",
    ] {
        c.execute(sql).unwrap();
    }
    let into = format!("vacuum into '{}'", dst.display());
    assert!(c.vm_compiles(&into));
    c.execute(&into).unwrap();
    // The target now exists and is a database.
    let again = c.execute(&into).unwrap_err();
    assert_eq!(message(&again), "output file already exists");
    assert_eq!(oracle_run(&dst, "pragma integrity_check"), "ok");
    assert_eq!(oracle_dump(&dst), graphite_dump(&c));
    // A non-text target, and VACUUM INTO inside a transaction.
    let e = c.execute("vacuum into 5").unwrap_err();
    assert_eq!(message(&e), "non-text filename");
    c.execute("begin").unwrap();
    let e = c.execute(&into).unwrap_err();
    assert_eq!(message(&e), "cannot VACUUM from within a transaction");
    c.execute("rollback").unwrap();
    drop(c);
    for p in [&src, &dst] {
        let _ = std::fs::remove_file(p);
    }
}

/// Row-returning pragmas the VM compiles return sqlite3's rows.
#[test]
fn pragma_reads_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let db = tmpdb("pragmas");
    let schema = [
        "create table p1(a integer primary key, b text not null default 'x''y', c varchar(10) collate nocase, d INT default -1)",
        "create table p2(m, n, o real default 1.5e3, primary key(n, m))",
        "create table p3(\"odd col\" BLOB, e)",
        "pragma user_version = 42",
        "pragma application_id = 7",
    ];
    let st = Command::new("sqlite3")
        .arg(&db)
        .arg(schema.join(";"))
        .status()
        .unwrap();
    assert!(st.success());
    let c = Connection::open(db.to_str().unwrap()).unwrap();
    c.set_use_vm(true);
    let mut failures = Vec::new();
    for sql in [
        "pragma table_info(p1)",
        "pragma table_info('p2')",
        "pragma main.table_xinfo(p3)",
        "pragma table_info(nope)",
        "pragma user_version",
        "pragma application_id",
        "pragma schema_version",
        "pragma freelist_count",
    ] {
        if !c.vm_compiles(sql) {
            failures.push(format!("{sql}: VM does not compile it"));
            continue;
        }
        let want = oracle_run(&db, sql);
        let got = c
            .query(sql)
            .unwrap()
            .rows
            .iter()
            .map(|r| r.iter().map(field).collect::<Vec<_>>().join("|"))
            .collect::<Vec<_>>()
            .join("\n");
        if got != want {
            failures.push(format!("{sql}\nsqlite3:\n{want}\nvm:\n{got}"));
        }
    }
    drop(c);
    let _ = std::fs::remove_file(&db);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
