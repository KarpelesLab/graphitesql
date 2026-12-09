//! Differential tests (vs the `sqlite3` 3.55.0 oracle) for assorted
//! correctness fixes: triggers on attached-database tables, `PRAGMA
//! page_size` / `PRAGMA encoding` on a fresh file, UTF-16 databases, the
//! authorizer sequences, small error-order divergences and the CLI's output
//! interleaving.
//!
//! Most cases run the same script through the `graphitesql` CLI and the
//! oracle's `sqlite3` CLI in a scratch directory and compare stdout+stderr
//! (and, where the script writes files, the files themselves).

#![cfg(feature = "std")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

/// Whether the legacy engine is forced (`GRAPHITESQL_VM=0`): cases only the
/// VM gets right are skipped then.
fn legacy_forced() -> bool {
    std::env::var("GRAPHITESQL_VM").as_deref() == Ok("0")
}

/// A fresh scratch directory for one case.
fn scratch(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("graphite-misc-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Run `script` on stdin of `bin` (with `args`) in `dir`; stdout and stderr
/// go to the same pipe, like a terminal.
fn run_cli(bin: &str, dir: &Path, args: &[&str], script: &str) -> String {
    use std::io::Write;
    let out = std::fs::File::create(dir.join(".out")).unwrap();
    let err = out.try_clone().unwrap();
    let mut child = Command::new(bin)
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    child.wait().unwrap();
    let s = std::fs::read_to_string(dir.join(".out")).unwrap();
    let _ = std::fs::remove_file(dir.join(".out"));
    s
}

/// Run `script` through both CLIs, each in its own scratch directory (so
/// files the script creates are separate), and compare the outputs. Returns
/// the two directories for further file checks.
fn both(tag: &str, args: &[&str], script: &str) -> (PathBuf, PathBuf) {
    let g = scratch(&format!("{tag}-g"));
    let s = scratch(&format!("{tag}-s"));
    let go = run_cli(env!("CARGO_BIN_EXE_graphitesql"), &g, args, script);
    let so = run_cli("sqlite3", &s, args, script);
    assert_eq!(go, so, "output differs for {tag}:\n{script}");
    (g, s)
}

/// The oracle's `PRAGMA integrity_check` of `db`.
fn oracle_integrity(db: &Path) -> String {
    let out = Command::new("sqlite3")
        .arg(db)
        .arg("PRAGMA integrity_check")
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

// ---------------------------------------------------------------------------
// Triggers on attached-database tables
// ---------------------------------------------------------------------------

/// A trigger created as `aux.tr … ON aux.s` is stored as `… ON aux.s`; the
/// qualifier names the trigger's own database, which `sqlite3BeginTrigger`
/// ignores while reading the schema — the trigger fires, attached or opened
/// as `main`.
#[test]
fn attached_table_triggers_fire() {
    if !sqlite3_available() {
        return;
    }
    let script = "\
ATTACH 'x.db' AS aux;
CREATE TABLE s(a); CREATE TABLE log(m);
CREATE TABLE aux.s(a); CREATE TABLE aux.log(m);
CREATE TRIGGER aux.tr AFTER INSERT ON aux.s BEGIN INSERT INTO log VALUES('ins '||new.a); END;
CREATE TRIGGER aux.tu BEFORE UPDATE ON s BEGIN INSERT INTO log VALUES('upd '||old.a); END;
CREATE TRIGGER aux.td AFTER DELETE ON aux.s BEGIN INSERT INTO log VALUES('del '||old.a); END;
INSERT INTO aux.s VALUES(1);
INSERT INTO s VALUES(2);
UPDATE aux.s SET a = a + 10;
DELETE FROM aux.s WHERE a = 11;
SELECT 'aux', * FROM aux.log;
SELECT 'main', * FROM main.log;
SELECT type, name, tbl_name, sql FROM aux.sqlite_master ORDER BY name;
DETACH aux;
ATTACH 'x.db' AS other;
INSERT INTO other.s VALUES(5);
SELECT 'other', * FROM other.log;
CREATE TRIGGER tr2 AFTER INSERT ON other.s BEGIN SELECT 1; END;
";
    let (g, s) = both("attached-trig", &[], script);
    // The file the attached database lives in, opened as `main`.
    let reopen = "INSERT INTO s VALUES(7); SELECT * FROM log; PRAGMA integrity_check;";
    let go = run_cli(env!("CARGO_BIN_EXE_graphitesql"), &g, &["x.db"], reopen);
    let so = run_cli("sqlite3", &s, &["x.db"], reopen);
    assert_eq!(go, so);
    assert_eq!(oracle_integrity(&g.join("x.db")), "ok");
}

/// A TEMP trigger on an attached table (VM only).
#[test]
fn temp_trigger_on_attached_table() {
    if !sqlite3_available() || legacy_forced() {
        return;
    }
    both(
        "temp-trig-aux",
        &[],
        "\
ATTACH 'x.db' AS aux;
CREATE TABLE aux.s(a); CREATE TABLE temp.log(m);
CREATE TEMP TRIGGER tr AFTER INSERT ON aux.s BEGIN INSERT INTO log VALUES('ins '||new.a); END;
INSERT INTO aux.s VALUES(1);
INSERT INTO s VALUES(2);
SELECT * FROM temp.log;
",
    );
}

/// `a` and `b` are the same database file, apart from the change counter
/// and `version-valid-for` (offsets 24..28 and 92..96, an accepted
/// divergence).
fn assert_same_file(a: &Path, b: &Path) {
    let x = std::fs::read(a).unwrap();
    let y = std::fs::read(b).unwrap();
    assert_eq!(
        x.len(),
        y.len(),
        "{} vs {}: file size",
        a.display(),
        b.display()
    );
    let diff: Vec<usize> = (0..x.len())
        .filter(|&i| x[i] != y[i] && !(24..28).contains(&i) && !(92..96).contains(&i))
        .collect();
    assert!(
        diff.is_empty(),
        "{} vs {}: {} bytes differ, first at {}",
        a.display(),
        b.display(),
        diff.len(),
        diff[0]
    );
}

// ---------------------------------------------------------------------------
// PRAGMA page_size / PRAGMA encoding on a fresh file
// ---------------------------------------------------------------------------

/// `PRAGMA page_size = N` applies until the first write, then waits for
/// VACUUM (and VACUUM INTO); invalid sizes are ignored.
#[test]
fn page_size_on_fresh_file_and_vacuum() {
    if !sqlite3_available() {
        return;
    }
    let script = "\
PRAGMA page_size = 3000;
PRAGMA page_size;
PRAGMA page_size = 1024;
PRAGMA page_size;
CREATE TABLE t(a, b);
CREATE INDEX i ON t(b);
WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<300)
  INSERT INTO t SELECT x, printf('%.40c', char(65 + x % 26)) FROM c;
PRAGMA page_size = 8192;
PRAGMA page_size;
PRAGMA page_count;
VACUUM;
PRAGMA page_size;
PRAGMA page_count;
PRAGMA integrity_check;
PRAGMA page_size = 65536;
VACUUM INTO 'into.db';
PRAGMA page_size;
";
    let (g, _s) = both("page-size", &["x.db"], script);
    assert_eq!(oracle_integrity(&g.join("x.db")), "ok");
    assert_eq!(oracle_integrity(&g.join("into.db")), "ok");
    // (VACUUM's copy is not byte-identical to SQLite's yet; the files
    // written before it are.)
    let (g, s) = both(
        "page-size-bytes",
        &["z.db"],
        "PRAGMA page_size = 1024;
CREATE TABLE t(a, b);
CREATE INDEX i ON t(b);
WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<300)
  INSERT INTO t SELECT x, printf('%.40c', char(65 + x % 26)) FROM c;",
    );
    // (Only the VM's index pages are byte-identical to SQLite's.)
    if !legacy_forced() {
        assert_same_file(&g.join("z.db"), &s.join("z.db"));
    }
    // A header write (user_version) fixes the page size.
    let (g, s) = both(
        "page-size-fixed",
        &["y.db"],
        "PRAGMA user_version = 3; PRAGMA page_size = 1024; PRAGMA page_size; CREATE TABLE t(a);",
    );
    assert_eq!(
        std::fs::metadata(g.join("y.db")).unwrap().len(),
        std::fs::metadata(s.join("y.db")).unwrap().len()
    );
}

/// The Rust API: `Connection::create` then `PRAGMA page_size`.
#[test]
fn page_size_connection_create() {
    let dir = scratch("page-size-api");
    let path = dir.join("a.db");
    let path = path.to_str().unwrap();
    {
        let mut c = graphitesql::Connection::create(path).unwrap();
        c.execute("PRAGMA page_size = 2048").unwrap();
        c.execute("CREATE TABLE t(a)").unwrap();
        c.execute("INSERT INTO t VALUES(1)").unwrap();
        let r = c.query("PRAGMA page_size").unwrap();
        assert_eq!(r.rows[0][0], graphitesql::Value::Integer(2048));
    }
    assert_eq!(std::fs::metadata(path).unwrap().len(), 2 * 2048);
    let mut m = graphitesql::Connection::open_memory().unwrap();
    m.execute("PRAGMA page_size = 512").unwrap();
    m.execute("CREATE TABLE t(a)").unwrap();
    let r = m.query("PRAGMA page_size").unwrap();
    assert_eq!(r.rows[0][0], graphitesql::Value::Integer(512));
    if sqlite3_available() {
        assert_eq!(oracle_integrity(Path::new(path)), "ok");
    }
}

// ---------------------------------------------------------------------------
// UTF-16 databases (VM only: the legacy engine stores UTF-8 text only)
// ---------------------------------------------------------------------------

/// The schema + data script of the UTF-16 cases: text with 1-, 2-, 3- and
/// 4-byte UTF-8 characters, BINARY and NOCASE indexes, a UNIQUE
/// constraint, a rowid alias.
const UTF16_SETUP: &str = "\
CREATE TABLE t(a TEXT, b, c TEXT COLLATE nocase, d INTEGER PRIMARY KEY);
INSERT INTO t(a, b, c) VALUES('héllo', 1, 'X'), ('abc', 2, 'x'), ('Z', 3, 'É'),
  ('Ā', 4, 'a'), ('😀x', 5, 'b'), ('', 6, NULL), (NULL, 7, 'z'), ('豈', 8, 'ff');
CREATE INDEX i ON t(a);
CREATE INDEX j ON t(c, a);
CREATE TABLE u(k TEXT UNIQUE, v);
INSERT INTO u SELECT a || '!', b FROM t WHERE a IS NOT NULL;
";

/// Queries whose results depend on the encoding (UTF-16 BINARY order,
/// `hex` / `CAST AS BLOB` / `octet_length` of text) or must not.
const UTF16_QUERIES: &str = "\
PRAGMA encoding;
SELECT * FROM t ORDER BY a;
SELECT a FROM t WHERE a > 'Z' ORDER BY a DESC;
SELECT a, octet_length(a), hex(a), hex(CAST(a AS BLOB)), length(a) FROM t ORDER BY d;
SELECT CAST(x'6100620063' AS TEXT), hex(CAST(x'6100620063' AS TEXT)), hex('é');
SELECT * FROM t WHERE a = 'abc';
SELECT max(a), min(a), group_concat(a) FROM t;
SELECT a FROM t ORDER BY a COLLATE nocase, d;
SELECT c, count(*) FROM t GROUP BY c ORDER BY 1;
SELECT DISTINCT a FROM t ORDER BY 1;
SELECT * FROM u ORDER BY k;
SELECT * FROM u WHERE k >= 'Z' ORDER BY k;
SELECT a FROM t WHERE a LIKE 'h%';
SELECT a FROM t WHERE a LIKE 'ab%' ORDER BY a;
SELECT a FROM t WHERE a GLOB 'Ā*';
SELECT a, b FROM t WHERE a IN ('abc', 'Z', 'Ā') ORDER BY b;
SELECT a FROM t UNION SELECT k FROM u ORDER BY 1;
SELECT a, row_number() OVER (ORDER BY a) FROM t ORDER BY 2;
SELECT (SELECT max(k) FROM u WHERE k > t.a) FROM t ORDER BY a;
WITH RECURSIVE r(x) AS (VALUES('é') UNION ALL SELECT x || 'é' FROM r WHERE length(x) < 4)
  SELECT x, hex(x) FROM r;
SELECT a < 'Ā', a > '😀', 'Ā' < '😀', '豈' < '😀', a < x'00' FROM t ORDER BY d;
SELECT substr(a, 2), a || '-' || c, instr(a, 'l'), replace(a, 'l', 'L'), unicode(a),
  quote(a), typeof(a), a + 0 FROM t ORDER BY d;
SELECT char(55357, 56832), hex(char(256));
";

/// A fresh UTF-16 database: the file is byte-identical to sqlite3's (but for
/// the change counter), every query agrees, and the writes and schema
/// changes that follow keep it so.
#[test]
fn utf16_fresh_database() {
    if !sqlite3_available() || legacy_forced() {
        return;
    }
    for enc in ["UTF-16le", "UTF-16be", "UTF16"] {
        let tag = format!("utf16-{enc}");
        let script = format!("PRAGMA encoding = '{enc}';\n{UTF16_SETUP}");
        let (g, s) = both(&tag, &["x.db"], &script);
        assert_same_file(&g.join("x.db"), &s.join("x.db"));
        // Queries on the file, by both, on both files.
        for dir in [&g, &s] {
            let go = run_cli(
                env!("CARGO_BIN_EXE_graphitesql"),
                dir,
                &["x.db"],
                UTF16_QUERIES,
            );
            let so = run_cli("sqlite3", dir, &["x.db"], UTF16_QUERIES);
            assert_eq!(go, so, "{enc}: queries on {}", dir.display());
        }
        // Writes and schema changes.
        let more = "\
UPDATE t SET a = a || 'ü' WHERE b < 3;
DELETE FROM t WHERE c = 'z';
INSERT INTO u VALUES('Ωmega', 9) ON CONFLICT(k) DO NOTHING;
ALTER TABLE t ADD COLUMN e TEXT DEFAULT 'déf';
ALTER TABLE t RENAME TO tt;
CREATE VIEW v AS SELECT a, e FROM tt;
CREATE TRIGGER tr AFTER INSERT ON tt BEGIN INSERT INTO u VALUES(new.a || 'é', 0); END;
INSERT INTO tt(a) VALUES('trig');
ANALYZE;
SELECT * FROM v ORDER BY a;
SELECT * FROM u ORDER BY k;
SELECT * FROM sqlite_stat1 ORDER BY 1, 2;
SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY name;
PRAGMA integrity_check;
";
        let go = run_cli(env!("CARGO_BIN_EXE_graphitesql"), &g, &["x.db"], more);
        let so = run_cli("sqlite3", &s, &["x.db"], more);
        assert_eq!(go, so, "{enc}: writes");
        assert_same_file(&g.join("x.db"), &s.join("x.db"));
        // VACUUM keeps the encoding and the content.
        let vac = "VACUUM; PRAGMA encoding; PRAGMA integrity_check; SELECT a FROM tt ORDER BY a;";
        let go = run_cli(env!("CARGO_BIN_EXE_graphitesql"), &g, &["x.db"], vac);
        let so = run_cli("sqlite3", &s, &["x.db"], vac);
        assert_eq!(go, so, "{enc}: vacuum");
        assert_eq!(oracle_integrity(&g.join("x.db")), "ok");
    }
}

/// `EXPLAIN` in a UTF-16 database: BINARY collating sequences are
/// `BINARY-16LE` / `-16BE` (NOCASE stays `-8`), and the LIKE optimisation
/// follows `ENC(db)`.
#[test]
fn utf16_explain() {
    if !sqlite3_available() || legacy_forced() {
        return;
    }
    for enc in ["UTF-16le", "UTF-16be"] {
        let dir = scratch(&format!("utf16-explain-{enc}"));
        let setup = format!(
            "PRAGMA encoding='{enc}'; CREATE TABLE t(a TEXT, b); \
             CREATE INDEX i ON t(a COLLATE NOCASE); CREATE INDEX i2 ON t(b);"
        );
        run_cli("sqlite3", &dir, &["e.db"], &setup);
        for q in [
            "EXPLAIN SELECT * FROM t WHERE a > 'x' ORDER BY b;",
            "EXPLAIN SELECT a=b, a < 'q' COLLATE nocase FROM t;",
            "EXPLAIN SELECT DISTINCT a FROM t;",
            "EXPLAIN SELECT max(a) FROM t GROUP BY b;",
            "EXPLAIN INSERT INTO t VALUES('a', 'b');",
            "EXPLAIN CREATE TABLE z(q);",
            "EXPLAIN SELECT * FROM t WHERE a LIKE 'ab%';",
            "EXPLAIN SELECT * FROM t WHERE a LIKE 'aé%';",
            "EXPLAIN SELECT * FROM t WHERE b LIKE 'ab%';",
        ] {
            let args = ["-cmd", ".explain off", "-list", "e.db"];
            let go = run_cli(env!("CARGO_BIN_EXE_graphitesql"), &dir, &args, q);
            let so = run_cli("sqlite3", &dir, &args, q);
            assert_eq!(go, so, "{enc}: {q}");
        }
    }
}

/// A UTF-16 database written by sqlite3, opened through the Rust API:
/// reads, writes with bound parameters, and the result passes the oracle's
/// checks. ATTACH of a database in another encoding is refused; a new
/// attached database takes the main database's.
#[test]
fn utf16_existing_file_and_attach() {
    use graphitesql::{Connection, Value};
    if !sqlite3_available() || legacy_forced() {
        return;
    }
    let dir = scratch("utf16-api");
    let path = dir.join("o.db");
    let out = Command::new("sqlite3")
        .arg(&path)
        .arg(format!("PRAGMA encoding='UTF-16be'; {UTF16_SETUP}"))
        .output()
        .unwrap();
    assert!(out.status.success());
    let mut c = Connection::open(path.to_str().unwrap()).unwrap();
    let r = c.query("SELECT a FROM t WHERE d = 5").unwrap();
    assert_eq!(r.rows[0][0], Value::Text("😀x".into()));
    c.execute_params(
        "INSERT INTO t(a, b) VALUES(?1, ?2)",
        &graphitesql::exec::eval::Params {
            positional: vec![Value::Text("ünï".into()), Value::Integer(42)],
            named: Vec::new(),
        },
    )
    .unwrap();
    let r = c.query("SELECT hex(a) FROM t WHERE b = 42").unwrap();
    assert_eq!(r.rows[0][0], Value::Text("00FC006E00EF".into()));
    // ATTACH: a new database is created in UTF-16be; a UTF-8 one is refused.
    let new = dir.join("new.db");
    c.execute(&format!("ATTACH '{}' AS n", new.display()))
        .unwrap();
    c.execute("CREATE TABLE n.x(s)").unwrap();
    c.execute("INSERT INTO n.x VALUES('été')").unwrap();
    c.execute("DETACH n").unwrap();
    let utf8 = dir.join("utf8.db");
    Command::new("sqlite3")
        .arg(&utf8)
        .arg("CREATE TABLE y(a)")
        .output()
        .unwrap();
    let e = c
        .execute(&format!("ATTACH '{}' AS u8", utf8.display()))
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("attached databases must use the same text encoding as main database"),
        "{e}"
    );
    drop(c);
    assert_eq!(oracle_integrity(&path), "ok");
    assert_eq!(oracle_integrity(&new), "ok");
    let q = |db: &Path, sql: &str| {
        let o = Command::new("sqlite3").arg(db).arg(sql).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    assert_eq!(q(&path, "SELECT a FROM t WHERE b = 42"), "ünï");
    assert_eq!(q(&new, "PRAGMA encoding; SELECT s FROM x"), "UTF-16be\nété");
}

// ---------------------------------------------------------------------------
// Small divergences
// ---------------------------------------------------------------------------

/// `INSERT … RETURNING sum(a), zzz`: the RETURNING list is resolved as a
/// SELECT first (aggregates allowed), so the missing column is reported
/// before the aggregate misuse; an unknown schema prefix on a pragma.
#[test]
fn error_order_residuals() {
    // (The legacy engine reports the aggregate misuse first.)
    if !sqlite3_available() || legacy_forced() {
        return;
    }
    both(
        "error-order",
        &[],
        "\
CREATE TABLE r(a, b);
INSERT INTO r VALUES(1, 2) RETURNING sum(a), zzz;
INSERT INTO r VALUES(1, 2) RETURNING zzz, sum(a);
INSERT INTO r VALUES(1, 2) RETURNING sum(a);
UPDATE r SET a = 1 RETURNING max(a), nope;
DELETE FROM r RETURNING nope, sum(a);
PRAGMA nope.table_list;
PRAGMA nope.table_info(r);
SELECT count(*) FROM r;
",
    );
}

/// The CLI's standard output is fully buffered when it is not a terminal
/// (flushed before each input line and at exit) while errors are not, so
/// both streams interleave in one file exactly as with `sqlite3`.
#[test]
fn cli_stdout_stderr_interleaving() {
    if !sqlite3_available() {
        return;
    }
    // Script input: flushed before every line.
    both(
        "interleave-script",
        &[],
        "\
SELECT 1;
SELECT nope;
SELECT 2;
.print hi
.bogus
SELECT 3; SELECT 1/0, abs(-9223372036854775808);
.echo on
SELECT 5;
SELECT x;
",
    );
    // SQL arguments and -cmd: no flush until exit, so the errors come first.
    both(
        "interleave-args",
        &[
            "-cmd",
            "SELECT 7",
            "-cmd",
            "SELECT nope",
            ":memory:",
            "SELECT 1",
            "SELECT nope2",
            "SELECT 2",
        ],
        "",
    );
    both(
        "interleave-bail",
        &["-bail", ":memory:", "SELECT 1; SELECT nope; SELECT 2"],
        "",
    );
    // More than one stdio block of output before an error.
    both(
        "interleave-big",
        &[
            ":memory:",
            "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<3000) SELECT x FROM c",
            "SELECT nope",
            "SELECT 'end'",
        ],
        "",
    );
}

// ---------------------------------------------------------------------------
// VM-auth residuals, R-Tree residuals, schema generation
// ---------------------------------------------------------------------------

/// ANALYZE reloads the statistics with the authorizer in place
/// (`sqlite3AnalysisLoad`: `SELECT tbl,idx,stat FROM "db".sqlite_stat1`).
#[test]
fn auth_analyze_load() {
    if !sqlite3_available() || legacy_forced() {
        return;
    }
    both(
        "auth-analyze",
        &[],
        "\
CREATE TABLE t(a, b);
CREATE TABLE u(x);
CREATE INDEX ti ON t(a);
CREATE INDEX ui ON u(x);
INSERT INTO t VALUES(1, 2), (3, 4);
.auth on
ANALYZE;
ANALYZE main;
ANALYZE t;
ANALYZE ti;
REINDEX t;
REINDEX ti;
.auth off
",
    );
}

/// R-Tree writes to its shadow tables count in `total_changes()` (rtree.c
/// runs them as statements), including the root node of `xCreate`.
#[test]
fn rtree_shadow_changes() {
    if !sqlite3_available() || legacy_forced() {
        return;
    }
    both(
        "rtree-changes",
        &[],
        "\
CREATE VIRTUAL TABLE r USING rtree(id, x0, x1, y0, y1);
SELECT total_changes(), changes();
INSERT INTO r VALUES(1, 0, 1, 0, 1);
SELECT total_changes(), changes();
INSERT INTO r VALUES(2, 0, 1, 0, 1), (3, 2, 3, 2, 3);
SELECT total_changes(), changes();
UPDATE r SET x1 = 5 WHERE id = 1;
SELECT total_changes(), changes();
DELETE FROM r WHERE id = 2;
SELECT total_changes(), changes();
WITH RECURSIVE c(x) AS (VALUES(10) UNION ALL SELECT x+1 FROM c WHERE x < 60)
  INSERT INTO r SELECT x, x, x+1, x, x+1 FROM c;
SELECT total_changes(), changes();
DELETE FROM r;
SELECT total_changes(), changes();
CREATE VIRTUAL TABLE r2 USING rtree(id, x0, x1, +a, +b);
INSERT INTO r2 VALUES(1, 0, 1, 'x', 2);
SELECT total_changes(), changes();
UPDATE r2 SET a = 'y';
SELECT total_changes(), changes();
INSERT OR REPLACE INTO r2 VALUES(1, 0, 2, 'z', 3);
SELECT total_changes(), changes();
",
    );
}

/// R-Tree's row estimate comes from `sqlite_stat1` when the table is
/// connected (`rtreeQueryStat1`): plans over an analyzed database, with the
/// `<name>_rowid` row changed or removed, agree with sqlite3's.
#[test]
fn rtree_stat1_estimates() {
    if !sqlite3_available() || legacy_forced() {
        return;
    }
    let setup = "\
CREATE VIRTUAL TABLE r USING rtree(id, x0, x1);
CREATE TABLE t(a INTEGER PRIMARY KEY, b, c);
CREATE INDEX tb ON t(b);
CREATE TABLE u(a, b);
WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<20)
  INSERT INTO r SELECT x, x, x+1 FROM c;
WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<500)
  INSERT INTO t SELECT x, x, x FROM c;
INSERT INTO u SELECT a, b FROM t;
ANALYZE;
";
    let (g, s) = both("rtree-stat1", &["x.db"], setup);
    let queries = "\
EXPLAIN QUERY PLAN SELECT * FROM t, r WHERE r.x0 > 5 AND t.b > 3;
EXPLAIN QUERY PLAN SELECT * FROM r, t WHERE t.b > r.x0;
EXPLAIN QUERY PLAN SELECT * FROM u, r WHERE r.id = u.b;
EXPLAIN QUERY PLAN SELECT * FROM u, r WHERE r.x0 = u.b AND r.x1 = u.a;
SELECT count(*) FROM r, t WHERE t.b = r.x0;
";
    for edit in [
        "",
        "UPDATE sqlite_stat1 SET stat = '1000000' WHERE tbl = 'r_rowid';",
        "DELETE FROM sqlite_stat1 WHERE tbl = 'r_rowid';",
    ] {
        let script = format!("{edit}\n{queries}");
        let go = run_cli(env!("CARGO_BIN_EXE_graphitesql"), &g, &["x.db"], &script);
        let so = run_cli("sqlite3", &s, &["x.db"], &script);
        assert_eq!(go, so, "{edit}");
    }
}

/// `OP_Transaction`'s P4 is the schema's `iGeneration`: each ALTER TABLE
/// (and the TEMP schema with it), VACUUM and the nested renames of an
/// R-Tree reload a schema from scratch.
#[test]
fn schema_generation_in_explain() {
    if !sqlite3_available() || legacy_forced() {
        return;
    }
    both(
        "schema-generation",
        &["-cmd", ".explain off", "-list"],
        "\
CREATE TABLE t(a);
EXPLAIN SELECT * FROM t;
ALTER TABLE t RENAME TO u;
EXPLAIN SELECT * FROM u;
ALTER TABLE u RENAME COLUMN a TO b;
EXPLAIN SELECT * FROM u;
ALTER TABLE u ADD COLUMN c;
EXPLAIN SELECT * FROM u;
ALTER TABLE u DROP COLUMN c;
EXPLAIN SELECT * FROM u;
VACUUM;
EXPLAIN SELECT * FROM u;
CREATE VIRTUAL TABLE r USING rtree(id, x0, x1);
ALTER TABLE r RENAME TO r2;
EXPLAIN SELECT * FROM u;
ATTACH ':memory:' AS aux;
CREATE TABLE aux.z(q);
ALTER TABLE aux.z RENAME TO z2;
EXPLAIN SELECT * FROM aux.z2;
EXPLAIN INSERT INTO u VALUES(1);
",
    );
}
