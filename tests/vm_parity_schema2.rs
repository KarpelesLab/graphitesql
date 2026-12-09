//! Parity gate for DDL on the TEMP schema and attached databases on the
//! SQLite-port VM (`iDb` in every schema write), attach.c's `DbFixer`
//! checks, and authorizer `SQLITE_IGNORE` answers coded as NULL.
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
        "graphite-vm-schema2-{}-{tag}.db",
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
    "INSERT INTO u VALUES(1,'p',100),(3,'q',300),(5,'r',500)",
];

/// CREATE TABLE / INDEX / VIEW / TRIGGER in TEMP and in an attached
/// database, compiled with their `iDb`.
#[test]
fn create_in_temp_and_attached() {
    check(
        &[Case {
            tag: "create",
            main: MAIN,
            aux: AUX,
            setup: &[
                "ATTACH 'AUX' AS aux",
                "CREATE TEMP TABLE x(p PRIMARY KEY, q)",
            ],
            stmts: &[
                "CREATE TEMP TABLE y(a UNIQUE, b)",
                "CREATE TABLE temp.y2(a, b)",
                "CREATE TABLE aux.v(a, b, UNIQUE(a, b))",
                "CREATE INDEX aux.u_y ON u(y)",
                "CREATE INDEX x_q ON x(q)",
                "CREATE TEMP VIEW tv AS SELECT * FROM t",
                "CREATE VIEW aux.av AS SELECT * FROM u",
                "CREATE TEMP TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO x VALUES(new.a, new.b); END",
                "CREATE TRIGGER aux.atr AFTER INSERT ON u BEGIN DELETE FROM u WHERE x < 0; END",
                "CREATE TABLE IF NOT EXISTS aux.u(k)",
                "INSERT INTO t VALUES(4, 'four', 40)",
                "INSERT INTO aux.u VALUES(-1, 's', 0)",
                "SELECT * FROM x ORDER BY p",
                "SELECT * FROM aux.u ORDER BY x",
                "SELECT type, name, tbl_name FROM temp.sqlite_master ORDER BY name",
            ],
        }],
        true,
    );
}

/// DROP of TEMP / attached objects, and of a main table that has a TEMP
/// trigger.
#[test]
fn drop_in_temp_and_attached() {
    check(
        &[Case {
            tag: "drop",
            main: MAIN,
            aux: AUX,
            setup: &[
                "ATTACH 'AUX' AS aux",
                "CREATE TEMP TABLE x(p PRIMARY KEY, q)",
                "CREATE INDEX temp.x_q ON x(q)",
                "CREATE TEMP TRIGGER tr AFTER INSERT ON main.t BEGIN SELECT 1; END",
                "CREATE TEMP VIEW tv AS SELECT * FROM x",
            ],
            stmts: &[
                "DROP INDEX x_q",
                "DROP INDEX aux.u_x",
                "DROP VIEW tv",
                "DROP TABLE x",
                "DROP TABLE IF EXISTS temp.nope",
                "DROP TABLE t",
                "DROP TABLE aux.u",
                "SELECT type, name FROM temp.sqlite_master",
            ],
        }],
        false,
    );
}

/// Views and triggers outside TEMP may only reference their own database
/// (attach.c `sqlite3FixSrcList`), and use no variables.
#[test]
fn fixer_errors() {
    check(
        &[Case {
            tag: "fix",
            main: MAIN,
            aux: AUX,
            setup: &["ATTACH 'AUX' AS aux"],
            stmts: &[
                "CREATE VIEW v1 AS SELECT ?1",
                "CREATE TRIGGER tr1 AFTER INSERT ON t BEGIN SELECT ?; END",
                "CREATE VIEW v2 AS SELECT * FROM aux.u",
                "CREATE VIEW v3 AS SELECT (SELECT 1 FROM aux.u)",
                "CREATE VIEW v4 AS SELECT 1 UNION SELECT x FROM aux.u",
                "CREATE VIEW aux.v5 AS SELECT * FROM main.t",
                "CREATE TRIGGER tr2 AFTER INSERT ON t BEGIN SELECT * FROM aux.u; END",
                "CREATE TRIGGER aux.tr3 AFTER INSERT ON u BEGIN SELECT * FROM main.t; END",
                "CREATE TEMP VIEW ok AS SELECT * FROM aux.u, main.t",
                "SELECT name FROM temp.sqlite_master",
            ],
        }],
        false,
    );
}

/// An authorizer answering `SQLITE_IGNORE` to a column read: the VM codes
/// the column as NULL (as SQLite does) instead of leaving the statement to
/// the legacy engine.
#[test]
fn authorizer_ignore_reads_null() {
    let mut c = Connection::open_memory().unwrap();
    c.set_use_vm(true);
    c.execute_batch("CREATE TABLE t(a, b); INSERT INTO t VALUES(1, 2);")
        .unwrap();
    c.set_authorizer(|op, tab, col, _, _| {
        if op == 20 && tab == Some("t") && col == Some("b") {
            2
        } else {
            0
        }
    });
    let r = c.query("SELECT a, b, a + b FROM t").unwrap();
    assert_eq!(
        r.rows,
        vec![vec![Value::Integer(1), Value::Null, Value::Null]]
    );
    assert!(c.vm_compiles("SELECT a, b FROM t"));
}

/// The schema introspection pragmas with a schema prefix, or searching
/// TEMP, main then the attached databases.
#[test]
fn qualified_introspection_pragmas() {
    check(
        &[Case {
            tag: "pragma",
            main: &[
                "CREATE TABLE t(a PRIMARY KEY, b UNIQUE, c REFERENCES t(a))",
                "CREATE INDEX t_c ON t(c)",
            ],
            aux: &[
                "CREATE TABLE u(x, y, z, FOREIGN KEY(x) REFERENCES w(k))",
                "CREATE INDEX ui ON u(y, z)",
            ],
            setup: &["ATTACH 'AUX' AS aux", "CREATE TEMP TABLE t(p, q UNIQUE)"],
            stmts: &[
                "PRAGMA table_info(t)",
                "PRAGMA main.table_info(t)",
                "PRAGMA temp.table_info(t)",
                "PRAGMA aux.table_info(u)",
                "PRAGMA table_xinfo(u)",
                "PRAGMA aux.index_list(u)",
                "PRAGMA index_list(t)",
                "PRAGMA main.index_list(t)",
                "PRAGMA aux.index_info(ui)",
                "PRAGMA index_xinfo(ui)",
                "PRAGMA main.index_info(t_c)",
                "PRAGMA aux.foreign_key_list(u)",
                "PRAGMA main.foreign_key_list(t)",
                "PRAGMA temp.table_info(nope)",
            ],
        }],
        true,
    );
}
