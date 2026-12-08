//! A TEMP trigger's body names resolve across every schema (temp, then main,
//! then attached), so a temp trigger fired by a write to a temp table may write
//! a main or attached table — and one on a main table may write a temp table.
//! graphite used to run the step inside the firing write's database only and
//! fail with `no such table`. Differential against the sqlite3 CLI, including
//! statement atomicity across the databases and durability of every write.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn run(bin: &str, db: &std::path::Path, script: &str) -> String {
    let mut child = Command::new(bin)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
    for line in String::from_utf8_lossy(&o.stderr).lines() {
        // Message text only (the CLIs' error prefixes differ).
        s.push_str(line.rsplit_once(": ").map_or(line, |(_, m)| m));
        s.push('\n');
    }
    s
}

/// Run `script` against fresh `main.db` (+ `aux.db`), then re-open both to
/// show what was made durable.
fn outcome(tag: &str, bin: &str, script: &str) -> String {
    let dir = std::env::temp_dir().join(format!(
        "graphite_temp_trig_{}_{tag}_{}",
        std::process::id(),
        bin.len()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.db");
    let script = script.replace("AUX", &dir.join("aux.db").display().to_string());
    let mut s = run(bin, &main, &script);
    s += &run(bin, &main, "SELECT 'm', * FROM m ORDER BY 2;\n");
    s += &run(
        bin,
        &dir.join("aux.db"),
        "SELECT 'x', * FROM x ORDER BY 2;\n",
    );
    let _ = std::fs::remove_dir_all(&dir);
    s
}

#[test]
fn temp_trigger_writes_other_schemas() {
    const TAG: &str = "a";
    if !sqlite3_available() {
        return;
    }
    let script = "ATTACH 'AUX' AS aux;\n\
        CREATE TABLE aux.x(a);\n\
        CREATE TABLE m(a UNIQUE);\n\
        CREATE TEMP TABLE t(a);\n\
        CREATE TEMP TABLE log(a);\n\
        CREATE TEMP TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO m VALUES(new.a); INSERT INTO x VALUES(new.a*10); END;\n\
        CREATE TEMP TRIGGER tm AFTER INSERT ON m BEGIN INSERT INTO log VALUES('m'||new.a); END;\n\
        INSERT INTO t VALUES(1);\n\
        INSERT INTO t VALUES(1);\n\
        INSERT INTO t VALUES(2),(1);\n\
        SELECT 'm',* FROM m; SELECT 't',* FROM t; SELECT 'x',* FROM x; SELECT 'log',* FROM log;\n\
        BEGIN; INSERT INTO t VALUES(3); ROLLBACK;\n\
        BEGIN; INSERT INTO t VALUES(4); COMMIT;\n\
        INSERT INTO t VALUES(5);\n\
        CREATE TEMP TRIGGER tu AFTER UPDATE ON t BEGIN UPDATE m SET a=a+100 WHERE a=old.a; DELETE FROM x WHERE a=old.a*10; END;\n\
        UPDATE t SET a=a WHERE a=2;\n\
        CREATE TEMP TRIGGER td BEFORE DELETE ON t BEGIN SELECT RAISE(ABORT,'nope') WHERE old.a=4; DELETE FROM main.m WHERE a=old.a; END;\n\
        DELETE FROM t WHERE a=5;\n\
        DELETE FROM t WHERE a=4;\n\
        SELECT 'm',* FROM m; SELECT 't',* FROM t; SELECT 'x',* FROM x; SELECT 'log',* FROM log;\n";
    let g = env!("CARGO_BIN_EXE_graphitesql");
    assert_eq!(outcome(TAG, "sqlite3", script), outcome(TAG, g, script));
}

#[test]
fn temp_trigger_on_main_table_writes_temp() {
    const TAG: &str = "b";
    if !sqlite3_available() {
        return;
    }
    let script = "CREATE TABLE m(a);\n\
        CREATE TEMP TABLE t(a);\n\
        CREATE TEMP TRIGGER tr AFTER INSERT ON m BEGIN INSERT INTO t VALUES(new.a); UPDATE t SET a=a*2; END;\n\
        INSERT INTO m VALUES(3);\n\
        SELECT * FROM t;\n\
        CREATE TEMP TRIGGER bad2 AFTER INSERT ON t BEGIN UPDATE main.nope SET a=1; END;\n\
        INSERT INTO t VALUES(1);\n\
        DROP TRIGGER bad2;\n\
        CREATE TABLE t(z);\n\
        CREATE TEMP TRIGGER sh AFTER INSERT ON m BEGIN INSERT INTO t VALUES(99); INSERT INTO main.t VALUES(7); END;\n\
        INSERT INTO m VALUES(1);\n\
        SELECT * FROM temp.t; SELECT * FROM main.t;\n\
        CREATE TABLE aux_placeholder(a); ATTACH 'AUX' AS aux; CREATE TABLE aux.x(a);\n";
    let g = env!("CARGO_BIN_EXE_graphitesql");
    assert_eq!(outcome(TAG, "sqlite3", script), outcome(TAG, g, script));
}

/// Temp triggers on a table of another database fire before that table's own
/// triggers, in creation order (`sqlite3TriggerList`); a database's own
/// triggers fire most-recent first.
#[test]
fn temp_triggers_on_main_table_fire_first_in_creation_order() {
    if !sqlite3_available() {
        return;
    }
    const TAG: &str = "c";
    let script = "CREATE TABLE m(a);\n\
        CREATE TABLE l(a);\n\
        CREATE TRIGGER x0 AFTER INSERT ON m BEGIN INSERT INTO l VALUES('x0'); END;\n\
        CREATE TEMP TRIGGER a1 AFTER INSERT ON m BEGIN INSERT INTO l VALUES('a1'); END;\n\
        CREATE TRIGGER x1 AFTER INSERT ON m BEGIN INSERT INTO l VALUES('x1'); END;\n\
        CREATE TEMP TRIGGER b2 AFTER INSERT ON m BEGIN INSERT INTO l VALUES('b2'); END;\n\
        CREATE TEMP TRIGGER c3 BEFORE INSERT ON m BEGIN INSERT INTO l VALUES('c3'); END;\n\
        CREATE TEMP TRIGGER d4 AFTER INSERT ON m BEGIN INSERT INTO l VALUES('d4'); END;\n\
        CREATE TRIGGER x2 AFTER INSERT ON m BEGIN INSERT INTO l VALUES('x2'); END;\n\
        INSERT INTO m VALUES(1);\n\
        SELECT group_concat(a) FROM l;\n\
        CREATE TEMP TABLE tt(a);\n\
        CREATE TEMP TRIGGER p AFTER INSERT ON tt BEGIN INSERT INTO l VALUES('p'); END;\n\
        CREATE TEMP TRIGGER q AFTER INSERT ON tt BEGIN INSERT INTO l VALUES('q'); END;\n\
        DELETE FROM l; INSERT INTO tt VALUES(1); SELECT group_concat(a) FROM l;\n\
        CREATE TABLE aux_placeholder(a); ATTACH 'AUX' AS aux; CREATE TABLE aux.x(a);\n";
    let g = env!("CARGO_BIN_EXE_graphitesql");
    assert_eq!(outcome(TAG, "sqlite3", script), outcome(TAG, g, script));
}
