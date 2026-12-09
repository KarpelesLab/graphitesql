//! Parity gate for the schema-level shapes on the SQLite-port VM: statements
//! over attached databases and the TEMP schema (`iDb` in the cursor and
//! transaction opcodes, one `OP_Transaction` and schema cookie per database,
//! name resolution across schemas), and the pragmas whose programs read the
//! connection (`max_page_count`, `compile_options`, `collation_list`,
//! `journal_mode`).
//!
//! Every statement must compile on the VM and list `EXPLAIN` rows
//! byte-identical to the real `sqlite3` 3.55.0; every script must give the
//! oracle's results, errors and file contents, and every database it wrote
//! must pass the oracle's `PRAGMA integrity_check`.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmpdb(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite-vm-schema-{}-{tag}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&p);
    p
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
            format!("X'{}'", hex.to_uppercase())
        }
    }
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

/// Replace the `AUX` / `AUX2` placeholders with the paths of the attached
/// database files of one side.
fn with_paths(sql: &str, aux: &Path, aux2: &Path) -> String {
    sql.replace("AUX2", aux2.to_str().unwrap())
        .replace("AUX", aux.to_str().unwrap())
}

/// Run `sql` on the oracle CLI against `db`; stdout (`.mode quote`) and the
/// error messages.
fn oracle(db: &Path, sql: &str, explain: bool) -> String {
    let mut c = Command::new("sqlite3");
    if explain {
        c.arg("-cmd").arg(".explain off").arg("-list");
    } else {
        c.arg("-cmd").arg(".mode quote");
    }
    let out = c.arg(db).arg(sql).output().unwrap();
    let mut s = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    for l in String::from_utf8_lossy(&out.stderr).lines() {
        let msg = l.rsplit_once(": ").map_or(l, |x| x.1);
        if !s.is_empty() {
            s.push('\n');
        }
        s.push_str(&format!("error: {msg}"));
    }
    s
}

fn graphite_explain(conn: &Connection, sql: &str) -> String {
    let r = match conn.query(&format!("EXPLAIN {sql}")) {
        Ok(r) => r,
        Err(e) => return format!("error: {e}"),
    };
    r.rows
        .iter()
        .map(|row| row.iter().map(field).collect::<Vec<_>>().join("|"))
        .collect::<Vec<_>>()
        .join("\n")
        // The shell shows a control character as `^X`.
        .chars()
        .map(|c| match c {
            '\x01'..='\x08' | '\x0b'..='\x1f' => format!("^{}", (c as u8 + 64) as char),
            c => c.to_string(),
        })
        .collect()
}

/// One scenario: the persistent `schema` of main / `AUX` / `AUX2` (built by
/// the oracle on both sides), the per-connection `setup` (ATTACH, TEMP
/// objects), then `stmts`.
struct Case {
    tag: &'static str,
    main: &'static [&'static str],
    aux: &'static [&'static str],
    setup: &'static [&'static str],
    stmts: &'static [&'static str],
}

struct Files {
    main: PathBuf,
    aux: PathBuf,
    aux2: PathBuf,
}

impl Files {
    fn new(tag: &str, side: &str, case: &Case) -> Files {
        let f = Files {
            main: tmpdb(&format!("{tag}-{side}")),
            aux: tmpdb(&format!("{tag}-{side}-aux")),
            aux2: tmpdb(&format!("{tag}-{side}-aux2")),
        };
        for (db, schema) in [(&f.main, case.main), (&f.aux, case.aux)] {
            let st = Command::new("sqlite3")
                .arg(db)
                .arg(schema.join(";\n"))
                .status()
                .unwrap();
            assert!(st.success());
        }
        f
    }

    fn setup(&self, case: &Case) -> String {
        let mut s = String::new();
        for x in case.setup {
            s.push_str(&with_paths(x, &self.aux, &self.aux2));
            s.push_str(";\n");
        }
        s
    }

    fn remove(&self) {
        for p in [&self.main, &self.aux, &self.aux2] {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// A VM connection to `f.main` with the case's per-connection setup run.
fn vm_conn(f: &Files, case: &Case) -> Connection {
    let mut c = Connection::open(f.main.to_str().unwrap()).unwrap();
    c.set_use_vm(true);
    c.execute_batch(&f.setup(case)).unwrap();
    c
}

/// `EXPLAIN` parity of each statement of `case` (each compiled after the
/// setup on a fresh connection, nothing executed).
fn explain_parity(case: &Case) -> Vec<String> {
    let mut failures = Vec::new();
    let (o, g) = (
        Files::new(case.tag, "xo", case),
        Files::new(case.tag, "xg", case),
    );
    let conn = vm_conn(&g, case);
    for sql in case.stmts {
        if !conn.vm_compiles(sql) {
            failures.push(format!(
                "--- [{}] {sql}\nVM does not compile it: {:?}",
                case.tag,
                conn.vm_compile_error(sql)
            ));
            continue;
        }
        let want = oracle(&o.main, &format!("{}EXPLAIN {sql}", o.setup(case)), true);
        let got = graphite_explain(&conn, sql);
        if want != got {
            failures.push(format!(
                "--- [{}] {sql}\n=== sqlite3:\n{want}\n=== graphite:\n{got}\n",
                case.tag
            ));
        }
    }
    drop(conn);
    o.remove();
    g.remove();
    failures
}

/// The catalog and every table's rows of `db`, as the oracle reads them.
fn dump(db: &Path) -> String {
    oracle(
        db,
        "select type, name, tbl_name, rootpage, sql from sqlite_schema order by rowid",
        false,
    ) + &{
        let names = oracle(
            db,
            "select name from sqlite_schema where type='table' and sql not like 'CREATE VIRTUAL%'",
            false,
        );
        names
            .lines()
            .map(|n| {
                let n = n.trim_matches('\'');
                format!(
                    "\n{n}:\n{}",
                    oracle(db, &format!("select * from \"{n}\""), false)
                )
            })
            .collect::<String>()
    }
}

/// Run the statements of `case` (after its setup) on the oracle and on the
/// VM: query rows, errors, both files' contents and integrity must match.
fn result_parity(case: &Case) -> Vec<String> {
    let mut failures = Vec::new();
    let (o, g) = (
        Files::new(case.tag, "ro", case),
        Files::new(case.tag, "rg", case),
    );
    // The oracle runs the whole script in one connection.
    let mut script = o.setup(case);
    for s in case.stmts {
        script.push_str(s);
        script.push_str(";\n");
    }
    let mut child = Command::new("sqlite3")
        .arg("-cmd")
        .arg(".mode quote")
        .arg(&o.main)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let want_rows = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    let want_errs: Vec<String> = String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter_map(|l| {
            let (_, rest) = l.split_once("rror near line ")?;
            let (_, msg) = rest.split_once(": ")?;
            Some(msg.to_string())
        })
        .collect();
    let mut conn = vm_conn(&g, case);
    let mut rows = Vec::new();
    let mut errs = Vec::new();
    for sql in case.stmts {
        let is_query = {
            let l = sql.trim_start().to_ascii_lowercase();
            // A pragma setter is a statement for `execute` (except
            // `max_page_count`, whose set form returns the limit).
            let pragma_get =
                l.starts_with("pragma") && (!l.contains('=') || l.contains("max_page_count"));
            l.starts_with("select") || pragma_get || l.starts_with("with")
        };
        let r = if is_query {
            conn.query(sql).map(|r| {
                for row in &r.rows {
                    rows.push(row.iter().map(quote).collect::<Vec<_>>().join(","));
                }
            })
        } else {
            conn.execute(sql).map(|_| ())
        };
        if let Err(e) = r {
            let s = e.to_string();
            errs.push(s.strip_prefix("error: ").unwrap_or(&s).to_string());
        }
    }
    drop(conn);
    let got_rows = rows.join("\n");
    if got_rows != want_rows {
        failures.push(format!(
            "--- [{}] rows\nsqlite3:\n{want_rows}\nvm:\n{got_rows}",
            case.tag
        ));
    }
    if errs != want_errs {
        failures.push(format!(
            "--- [{}] errors\nsqlite3: {want_errs:?}\nvm:      {errs:?}",
            case.tag
        ));
    }
    for (a, b) in [(&o.main, &g.main), (&o.aux, &g.aux)] {
        let (da, db) = (dump(a), dump(b));
        if da != db {
            failures.push(format!(
                "--- [{}] contents of {}\nsqlite3:\n{da}\nvm:\n{db}",
                case.tag,
                b.display()
            ));
        }
        let ic = oracle(b, "pragma integrity_check", false);
        if ic != "'ok'" {
            failures.push(format!("--- [{}] integrity_check: {ic}", case.tag));
        }
    }
    o.remove();
    g.remove();
    failures
}

fn check(cases: &[Case], explain: bool) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not found; skipping");
        return;
    }
    let mut failures = Vec::new();
    for c in cases {
        if explain {
            failures.extend(explain_parity(c));
        }
        failures.extend(result_parity(c));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

const MAIN: &[&str] = &[
    "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c)",
    "CREATE INDEX t_b ON t(b)",
    "INSERT INTO t VALUES(1,'one',10),(2,'two',20),(3,'three',30)",
];

const AUX: &[&str] = &[
    "CREATE TABLE u(x, y TEXT, z INTEGER)",
    "CREATE UNIQUE INDEX u_x ON u(x)",
    "CREATE TABLE w(k INTEGER PRIMARY KEY AUTOINCREMENT, v)",
    "INSERT INTO u VALUES(1,'p',100),(3,'q',300),(5,'r',500)",
    "INSERT INTO w(v) VALUES('a'),('b')",
];

/// SELECT and DML over an attached database and the TEMP schema.
#[test]
fn attached_and_temp_dml() {
    check(
        &[
            Case {
                tag: "aux",
                main: MAIN,
                aux: AUX,
                setup: &["ATTACH 'AUX' AS aux"],
                stmts: &[
                    "SELECT * FROM aux.u",
                    "SELECT * FROM u WHERE x = 3",
                    "SELECT a, y FROM t, u WHERE a = x ORDER BY a",
                    "SELECT count(*) FROM aux.u",
                    "SELECT b FROM main.t WHERE b > 'p'",
                    "SELECT x FROM u WHERE x IN (SELECT a FROM t)",
                    "SELECT (SELECT max(z) FROM aux.u), min(a) FROM t",
                    "INSERT INTO aux.u VALUES(7,'s',700)",
                    "INSERT INTO u SELECT a + 10, b, c FROM t",
                    "INSERT INTO t(b, c) SELECT y, z FROM u WHERE x < 5",
                    "UPDATE u SET y = upper(y) WHERE x > 2",
                    "UPDATE aux.u SET z = z + 1",
                    "DELETE FROM u WHERE x = 5",
                    "INSERT INTO w(v) VALUES('c')",
                    "INSERT INTO w(v) SELECT b FROM t",
                    "DELETE FROM aux.w",
                    "SELECT * FROM u ORDER BY x",
                    "SELECT * FROM t ORDER BY a",
                ],
            },
            Case {
                tag: "temp",
                main: MAIN,
                aux: AUX,
                setup: &[
                    "CREATE TEMP TABLE tt(p INTEGER PRIMARY KEY, q)",
                    "CREATE INDEX temp.tt_q ON tt(q)",
                    "INSERT INTO tt VALUES(1,'x'),(2,'y')",
                ],
                stmts: &[
                    "SELECT * FROM tt",
                    "SELECT * FROM temp.tt WHERE q = 'y'",
                    "SELECT b, q FROM t JOIN tt ON a = p",
                    "INSERT INTO tt VALUES(3,'z')",
                    "INSERT INTO tt SELECT a + 10, b FROM t",
                    "UPDATE tt SET q = q || '!' WHERE p > 1",
                    "DELETE FROM temp.tt WHERE p = 1",
                    "INSERT INTO t(b, c) SELECT q, p FROM tt",
                    "SELECT * FROM tt ORDER BY p",
                    "DELETE FROM tt",
                    "SELECT count(*) FROM tt",
                ],
            },
            Case {
                // A TEMP table shadows the main table of the same name.
                tag: "shadow",
                main: MAIN,
                aux: AUX,
                setup: &[
                    "ATTACH 'AUX' AS aux",
                    "CREATE TEMP TABLE t(a, b)",
                    "INSERT INTO temp.t VALUES('temp', 1)",
                ],
                stmts: &[
                    "SELECT * FROM t",
                    "SELECT a, b FROM main.t ORDER BY a",
                    "SELECT * FROM t, u WHERE b = x",
                    "INSERT INTO t VALUES('temp2', 2)",
                    "DELETE FROM main.t WHERE a = 1",
                    "SELECT count(*) FROM t",
                    "SELECT count(*) FROM main.t",
                ],
            },
        ],
        true,
    );
}

/// DDL on the main database while another database is attached, and the
/// database a bare `CREATE INDEX` / `CREATE TRIGGER` lands in.
#[test]
fn main_ddl_beside_attached() {
    check(
        &[
            Case {
                tag: "mainddl",
                main: MAIN,
                aux: AUX,
                setup: &["ATTACH 'AUX' AS aux"],
                stmts: &[
                    "CREATE TABLE n(p, q UNIQUE)",
                    "CREATE INDEX t_c ON t(c)",
                    "CREATE VIEW v AS SELECT a, b FROM t",
                    "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END",
                    "ALTER TABLE t ADD COLUMN d",
                    "ALTER TABLE t RENAME COLUMN b TO bb",
                    "ALTER TABLE n RENAME TO n2",
                    "DROP TABLE n2",
                ],
            },
            Case {
                // A bare CREATE INDEX on an attached table is main's (and
                // fails); one on a TEMP table is TEMP's.
                tag: "bareidx",
                main: MAIN,
                aux: AUX,
                setup: &["ATTACH 'AUX' AS aux", "CREATE TEMP TABLE tt(q)"],
                stmts: &[
                    "CREATE INDEX ux2 ON u(y)",
                    "CREATE TRIGGER trx AFTER INSERT ON u BEGIN SELECT 1; END",
                    "CREATE INDEX tq ON tt(q)",
                    "SELECT name FROM sqlite_temp_master ORDER BY name",
                ],
            },
        ],
        false,
    );
    check(
        &[Case {
            tag: "mainddlx",
            main: MAIN,
            aux: AUX,
            setup: &["ATTACH 'AUX' AS aux"],
            stmts: &[
                "CREATE TABLE n(p, q UNIQUE)",
                "CREATE INDEX t_c ON t(c)",
                "CREATE VIEW v AS SELECT a, b FROM t",
                "ALTER TABLE t ADD COLUMN d",
                "ALTER TABLE t RENAME COLUMN b TO bb",
                "DROP TABLE t",
            ],
        }],
        true,
    );
}

/// Transactions spanning several databases (`BEGIN IMMEDIATE` takes a
/// write transaction on each).
#[test]
fn attached_transactions() {
    check(
        &[Case {
            tag: "txn",
            main: MAIN,
            aux: AUX,
            setup: &["ATTACH 'AUX' AS aux", "CREATE TEMP TABLE tt(q)"],
            stmts: &[
                "BEGIN IMMEDIATE",
                "INSERT INTO u VALUES(9,'n',900)",
                "INSERT INTO t(b) VALUES('n')",
                "INSERT INTO tt VALUES(1)",
                "ROLLBACK",
                "SELECT count(*) FROM u",
                "SELECT count(*) FROM tt",
                "BEGIN",
                "INSERT INTO u VALUES(9,'n',900)",
                "SAVEPOINT s1",
                "UPDATE u SET y = 'm' WHERE x = 9",
                "ROLLBACK TO s1",
                "RELEASE s1",
                "INSERT INTO t(b) VALUES('n')",
                "COMMIT",
                "SELECT * FROM u ORDER BY x",
                "INSERT INTO u VALUES(1,'dup',0)",
                "SELECT count(*) FROM u",
            ],
        }],
        false,
    );
}

/// `PRAGMA max_page_count` (OP_MaxPgcnt): the limit never goes below the
/// current size, and growing past it is `SQLITE_FULL`.
#[test]
fn pragma_max_page_count() {
    check(
        &[Case {
            tag: "mpc",
            main: MAIN,
            aux: &[],
            setup: &[],
            stmts: &[
                "PRAGMA max_page_count",
                "PRAGMA max_page_count = 1",
                "PRAGMA main.max_page_count = 0x10",
                "PRAGMA max_page_count = 4",
                "PRAGMA max_page_count = -3",
                "PRAGMA max_page_count = 'abc'",
                "INSERT INTO t(b) SELECT zeroblob(3000) FROM t",
                "INSERT INTO t(b) SELECT zeroblob(3000) FROM t",
                "SELECT count(*) FROM t",
            ],
        }],
        true,
    );
}

/// The database-header pragmas of an attached database (`iDb` in
/// `OP_ReadCookie` / `OP_SetCookie` / `OP_MaxPgcnt`), committed with the
/// statement.
#[test]
fn pragma_attached_headers() {
    check(
        &[Case {
            tag: "auxprag",
            main: MAIN,
            aux: AUX,
            setup: &["ATTACH 'AUX' AS aux"],
            stmts: &[
                "PRAGMA aux.user_version = 7",
                "PRAGMA aux.user_version",
                "PRAGMA user_version",
                "PRAGMA aux.application_id = 99",
                "PRAGMA aux.application_id",
                "PRAGMA aux.schema_version",
                "PRAGMA aux.page_count",
                "PRAGMA aux.freelist_count",
                "BEGIN",
                "PRAGMA aux.user_version = 8",
                "ROLLBACK",
                "PRAGMA aux.user_version",
                "PRAGMA aux.max_page_count = 5",
                "INSERT INTO u SELECT zeroblob(5000), 1, 1 FROM t",
                "PRAGMA aux.page_count",
            ],
        }],
        true,
    );
}

/// The pragmas whose programs carry what the connection holds: the
/// program shape is SQLite's (the option list is graphitesql's own build).
#[test]
fn pragma_connection_lists() {
    if !sqlite3_available() {
        return;
    }
    let c = Connection::open_memory().unwrap();
    for sql in [
        "PRAGMA collation_list",
        "PRAGMA compile_options",
        "PRAGMA journal_mode = wal",
        "PRAGMA journal_mode = TRUNCATE",
        "PRAGMA journal_mode = nonsense",
    ] {
        assert!(c.vm_compiles(sql), "{sql}: {:?}", c.vm_compile_error(sql));
    }
    // collation_list: the library's hash order of its built-in collations
    // (the sqlite3 shell registers more, so compare the program shape).
    let names: Vec<String> = c
        .query("PRAGMA collation_list")
        .unwrap()
        .rows
        .iter()
        .map(|r| field(&r[1]))
        .collect();
    assert_eq!(names, ["RTRIM", "NOCASE", "BINARY"]);
    let ops: Vec<String> = c
        .query("EXPLAIN PRAGMA compile_options")
        .unwrap()
        .rows
        .iter()
        .take(4)
        .map(|r| field(&r[1]))
        .collect();
    assert_eq!(ops, ["Init", "Noop", "String8", "ResultRow"]);
}

/// `ALTER TABLE` of a virtual table: only `RENAME TO` is allowed (it stays
/// on the legacy engine, which runs the module's rename); the other forms
/// fail like alter.c's `sqlite3AlterBeginAddColumn` / `isRealTable`.
#[test]
fn alter_virtual_table_errors() {
    if !sqlite3_available() {
        return;
    }
    let mut c = Connection::open_memory().unwrap();
    c.set_use_vm(true);
    c.execute("CREATE VIRTUAL TABLE v USING fts5(a)").unwrap();
    let db = tmpdb("vt");
    for (sql, want) in [
        (
            "ALTER TABLE v ADD COLUMN b",
            "virtual tables may not be altered",
        ),
        (
            "ALTER TABLE v RENAME COLUMN a TO b",
            "cannot rename columns of virtual table \"v\"",
        ),
        (
            "ALTER TABLE v DROP COLUMN a",
            "cannot drop column from virtual table \"v\"",
        ),
    ] {
        let _ = std::fs::remove_file(&db);
        let o = oracle(
            &db,
            &format!("CREATE VIRTUAL TABLE v USING fts5(a); {sql}"),
            false,
        );
        assert_eq!(o, format!("error: {want}"), "{sql}");
        let e = c.execute(sql).unwrap_err().to_string();
        assert_eq!(e.strip_prefix("error: ").unwrap_or(&e), want, "{sql}");
    }
    let _ = std::fs::remove_file(&db);
}

/// With an authorizer installed, statements still run on the VM (its calls
/// are made before the statement reaches an engine), including when it
/// answered `SQLITE_IGNORE` to a column read: the VM codes that column as
/// NULL, as SQLite does.
#[test]
fn authorizer_keeps_the_vm() {
    use std::cell::Cell;
    use std::rc::Rc;
    let mut c = Connection::open_memory().unwrap();
    c.set_use_vm(true);
    c.execute_batch("CREATE TABLE t(a, b); INSERT INTO t VALUES(1, 2);")
        .unwrap();
    let ignore = Rc::new(Cell::new(false));
    let calls = Rc::new(Cell::new(0));
    let (i2, c2) = (ignore.clone(), calls.clone());
    c.set_authorizer(move |op, _, col, _, _| {
        c2.set(c2.get() + 1);
        // SQLITE_READ of t.b
        if op == 20 && col == Some("b") && i2.get() {
            2
        } else {
            0
        }
    });
    c.query("SELECT a, b FROM t").unwrap();
    assert!(calls.get() > 0);
    assert!(c.vm_compiles("SELECT a, b FROM t"));
    c.execute("INSERT INTO t VALUES(3, 4)").unwrap();
    assert!(c.vm_compiles("INSERT INTO t VALUES(3, 4)"));
    ignore.set(true);
    let r = c.query("SELECT a, b FROM t ORDER BY a").unwrap();
    assert_eq!(
        r.rows,
        vec![
            vec![Value::Integer(1), Value::Null],
            vec![Value::Integer(3), Value::Null]
        ]
    );
    assert!(c.vm_compiles("SELECT a, b FROM t"));
}
