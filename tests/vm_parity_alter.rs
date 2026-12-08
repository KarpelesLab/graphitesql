//! Parity gate for `ALTER TABLE … RENAME TO` / `RENAME COLUMN` /
//! `DROP COLUMN` on the SQLite-port VM (alter.c): the code generators and
//! the `sqlite_rename_*` / `sqlite_drop_column` functions that rewrite
//! `sqlite_schema.sql` in rename mode.
//!
//! Every statement must list `EXPLAIN` rows byte-identical to the real
//! `sqlite3` 3.55.0, and every script must leave the oracle's catalog
//! (byte-for-byte `sql` text), contents and errors, passing the oracle's
//! `PRAGMA integrity_check`.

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
    p.push(format!("graphite-vm-alter-{}-{tag}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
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

fn oracle_run(db: &Path, sql: &str) -> String {
    let out = Command::new("sqlite3").arg(db).arg(sql).output().unwrap();
    let mut s = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    let err = String::from_utf8_lossy(&out.stderr);
    if let Some(l) = err.lines().next() {
        let msg = l.split_once(": ").map_or(l, |x| x.1);
        let msg = msg.split_once(": ").map_or(msg, |x| x.1);
        s.push_str(&format!("error: {msg}"));
    }
    s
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

fn graphite_explain(conn: &Connection, sql: &str) -> String {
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

fn create_schema(db: &Path, schema: &[&str]) {
    let st = Command::new("sqlite3")
        .arg(db)
        .arg(schema.join(";\n"))
        .status()
        .unwrap();
    assert!(st.success());
}

/// `EXPLAIN` parity of every statement of `corpus` on a database built
/// from `schema` (each statement compiled against a fresh connection).
fn explain_parity(tag: &str, schema: &[&str], corpus: &[&str]) {
    let db = tmpdb(tag);
    create_schema(&db, schema);
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let mut failures = Vec::new();
    for sql in corpus {
        if !conn.vm_compiles(sql) {
            failures.push(format!("--- {sql}\nVM does not compile it"));
            continue;
        }
        let want = oracle_explain(&db, sql);
        let got = graphite_explain(&conn, sql);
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
        corpus.len(),
        failures.join("\n")
    );
}

/// Run `script` on the oracle, returning its error messages.
fn oracle_script(db: &Path, script: &[&str]) -> Vec<String> {
    use std::io::Write;
    use std::process::Stdio;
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

/// The catalog (with root pages) and every table's rows, read by graphite
/// from the file at `db`.
fn dump(db: &Path) -> String {
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    let mut out = String::new();
    let r = conn
        .query("select type, name, tbl_name, rootpage, sql from sqlite_schema order by rowid")
        .unwrap();
    let mut tables = Vec::new();
    for row in &r.rows {
        out.push_str(&row.iter().map(quote).collect::<Vec<_>>().join(","));
        out.push('\n');
        if field(&row[0]) == "table" && !field(&row[4]).starts_with("CREATE VIRTUAL") {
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

/// Run each script on the oracle and on a VM connection (every `ALTER`
/// must compile on the VM); the errors, catalog and contents must match and
/// the VM's file must pass the oracle's `PRAGMA integrity_check`.
fn script_parity(tag: &str, scripts: &[&[&str]], must_compile: bool) {
    let mut failures = Vec::new();
    for (n, script) in scripts.iter().enumerate() {
        let (odb, vdb) = (tmpdb(&format!("{tag}-o{n}")), tmpdb(&format!("{tag}-v{n}")));
        let want_errs = oracle_script(&odb, script);
        let mut vm = Connection::create(vdb.to_str().unwrap()).unwrap();
        vm.set_use_vm(true);
        let mut vm_errs = Vec::new();
        for sql in script.iter() {
            let is_alter = sql.trim_start().to_ascii_lowercase().starts_with("alter");
            if must_compile && is_alter && !vm.vm_compiles(sql) {
                failures.push(format!(
                    "--- {tag} script {n}: {sql}\nVM does not compile it"
                ));
            }
            if let Err(e) = vm.execute(sql) {
                let s = e.to_string();
                vm_errs.push(s.strip_prefix("error: ").unwrap_or(&s).to_string());
            }
        }
        drop(vm);
        if vm_errs != want_errs {
            failures.push(format!(
                "--- {tag} script {n}: errors\nsqlite3: {want_errs:?}\nvm:      {vm_errs:?}"
            ));
        }
        let (dv, dor) = (dump(&vdb), dump(&odb));
        if dv != dor {
            failures.push(format!(
                "--- {tag} script {n}: contents\nsqlite3:\n{dor}\nvm:\n{dv}"
            ));
        }
        let ic = oracle_run(&vdb, "pragma integrity_check");
        if ic != "ok" {
            failures.push(format!("--- {tag} script {n}: integrity_check: {ic}"));
        }
        for p in [&odb, &vdb] {
            let _ = std::fs::remove_file(p);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c REAL CHECK (c > 0), d)",
    "CREATE INDEX t_b ON t(b)",
    "CREATE INDEX t_cd ON t(c, d) WHERE d > 0",
    "CREATE TABLE u(x, y UNIQUE, z DEFAULT 5, FOREIGN KEY(x) REFERENCES t(a))",
    "CREATE VIEW v AS SELECT a, b AS bb, t.c FROM t WHERE d IS NOT NULL ORDER BY b",
    "CREATE TRIGGER tr AFTER UPDATE OF b ON t BEGIN INSERT INTO u(x, y) VALUES (new.a, new.b); END",
    "CREATE TABLE w(p PRIMARY KEY, q, r) WITHOUT ROWID",
    "CREATE TABLE s(k INTEGER PRIMARY KEY AUTOINCREMENT, m)",
];

const CORPUS: &[&str] = &[
    "ALTER TABLE t RENAME TO t2",
    "ALTER TABLE u RENAME TO uu",
    "ALTER TABLE s RENAME TO s2",
    "ALTER TABLE t RENAME COLUMN b TO bnew",
    "ALTER TABLE t RENAME b TO \"b n\"",
    "ALTER TABLE u RENAME COLUMN x TO xx",
    "ALTER TABLE t DROP COLUMN d",
    "ALTER TABLE u DROP COLUMN z",
];

#[test]
fn alter_explain_matches_sqlite() {
    if !sqlite3_available() {
        return;
    }
    explain_parity("explain", SCHEMA, CORPUS);
}

#[test]
fn alter_scripts_match_sqlite() {
    if !sqlite3_available() {
        return;
    }
    let mut base: Vec<&str> = SCHEMA.to_vec();
    base.push("INSERT INTO t VALUES (1, 'one', 1.5, 4), (2, 'two', 2.5, NULL)");
    base.push("INSERT INTO u VALUES (1, 'x', 3), (2, 'y', 4)");
    base.push("INSERT INTO s(m) VALUES ('a'), ('b')");
    let scripts: Vec<Vec<&str>> = CORPUS
        .iter()
        .map(|a| {
            let mut s = base.clone();
            s.push(a);
            s
        })
        .collect();
    let refs: Vec<&[&str]> = scripts.iter().map(|s| s.as_slice()).collect();
    script_parity("scripts", &refs, true);
}

/// Name resolution through joins, `USING`, CTEs, subqueries and trigger
/// bodies, all of which the VM's rename resolver must rewrite exactly.
#[test]
fn alter_resolution_matches_sqlite() {
    if !sqlite3_available() {
        return;
    }
    let scripts: &[&[&str]] = &[
        &[
            "CREATE TABLE a(id, x)",
            "CREATE TABLE b(id, y)",
            "CREATE VIEW j AS SELECT x, y, id FROM a JOIN b USING (id) WHERE a.x > b.y",
            "ALTER TABLE a RENAME COLUMN x TO xx",
            "ALTER TABLE b RENAME TO bb",
        ],
        &[
            "CREATE TABLE a(id, x)",
            "CREATE VIEW c AS WITH q(z) AS (SELECT x FROM a) SELECT z, (SELECT max(x) FROM a) FROM q",
            "ALTER TABLE a RENAME COLUMN x TO \"new x\"",
            "ALTER TABLE a RENAME TO a2",
        ],
        &[
            "CREATE TABLE a(id, x)",
            "CREATE TABLE log(v)",
            "CREATE TRIGGER g BEFORE DELETE ON a WHEN old.x > 0 BEGIN \
             INSERT INTO log SELECT x FROM a WHERE id = old.id; \
             UPDATE log SET v = (SELECT count(*) FROM a); END",
            "ALTER TABLE a RENAME COLUMN x TO x2",
            "ALTER TABLE a RENAME TO a3",
            "ALTER TABLE log RENAME COLUMN v TO vv",
        ],
        &[
            "CREATE TABLE a(id INTEGER PRIMARY KEY, x, y, z)",
            "CREATE INDEX a_xy ON a(x, y + 1)",
            "CREATE VIEW va AS SELECT * FROM a ORDER BY 2",
            "INSERT INTO a VALUES (1, 2, 3, 4), (5, 6, 7, 8)",
            "ALTER TABLE a DROP COLUMN z",
            "ALTER TABLE a RENAME COLUMN y TO yy",
        ],
    ];
    script_parity("resolve", scripts, true);
}

/// Error paths: messages (and the untouched schema) must match.
#[test]
fn alter_errors_match_sqlite() {
    if !sqlite3_available() {
        return;
    }
    let scripts: &[&[&str]] = &[
        &[
            "CREATE TABLE a(id PRIMARY KEY, x)",
            "ALTER TABLE a DROP COLUMN id",
        ],
        &[
            "CREATE TABLE a(id, x UNIQUE)",
            "ALTER TABLE a DROP COLUMN x",
        ],
        &["CREATE TABLE a(x)", "ALTER TABLE a DROP COLUMN x"],
        &[
            "CREATE TABLE a(id, x)",
            "CREATE INDEX ax ON a(x)",
            "ALTER TABLE a DROP COLUMN x",
        ],
        &["CREATE TABLE a(id, x)", "ALTER TABLE a DROP COLUMN nope"],
        &[
            "CREATE TABLE a(id, x)",
            "ALTER TABLE a RENAME COLUMN nope TO y",
        ],
        &[
            "CREATE TABLE a(id, x)",
            "ALTER TABLE a RENAME COLUMN x TO id",
        ],
        &[
            "CREATE TABLE a(id, x)",
            "CREATE TABLE b(y)",
            "ALTER TABLE a RENAME TO b",
        ],
        &["CREATE TABLE a(id, x)", "ALTER TABLE nope RENAME TO b"],
        &[
            "CREATE TABLE a(id, x)",
            "CREATE VIEW v AS SELECT x FROM a",
            "ALTER TABLE v RENAME TO w",
        ],
        &[
            "CREATE TABLE a(x, y AS (x + 1))",
            "ALTER TABLE a DROP COLUMN x",
        ],
        &[
            "CREATE TABLE a(id, x)",
            "CREATE VIEW v AS SELECT x FROM a",
            "DROP TABLE a",
            "CREATE TABLE a(id, y)",
            "ALTER TABLE a RENAME COLUMN y TO yy",
        ],
    ];
    script_parity("errors", scripts, false);
}
