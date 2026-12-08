//! Differential tests for the shell's 3.55 dot-commands and options: `-help`,
//! `.help`, `.open` (and its options, `--hexdb`), `.parameter` binding,
//! `.eqp`, `.safe`/`-safe`/`.nonce`, `tryeval()`, `sha3_query()`/`.sha3sum`,
//! `diskused()`/`.diskused`, `.recover`, `.lint`, `.dbinfo`, `.dbtotxt`,
//! `.limit`, `.dbconfig`, `.vfslist` and command abbreviations. Each case runs
//! the same input through `sqlite3` (3.55 or later; skipped otherwise) and
//! `graphitesql` inside a scratch directory and compares stdout, stderr and the
//! exit status.

#![cfg(feature = "std")]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Whether a `sqlite3` CLI of version 3.55 or later is on `PATH`.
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
    let (major, minor) = (it.next().unwrap_or(0), it.next().unwrap_or(0));
    (major, minor) >= (3, 55)
}

/// A fresh scratch directory for one test.
fn scratch(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("gsqldot_{}_{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Run `bin ARGS` in `dir` with `stdin`; return (stdout, stderr, code).
fn run(bin: &str, dir: &Path, args: &[&str], stdin: &str) -> (String, String, i32) {
    let mut child = Command::new(bin)
        .args(args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env("HOME", dir)
        .env_remove("SQLITE_PS1")
        .env_remove("SQLITE_PS2")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

/// Compare both shells; `setup` runs before each (to reset scratch files).
fn check_with(dir: &Path, setup: &dyn Fn(&Path), args: &[&str], stdin: &str) {
    let g = env!("CARGO_BIN_EXE_graphitesql");
    setup(dir);
    let s = run("sqlite3", dir, args, stdin);
    setup(dir);
    let r = run(g, dir, args, stdin);
    // `-help` names the binary in its usage line.
    let r = (r.0, r.1.replace(g, "sqlite3"), r.2);
    assert_eq!(s, r, "mismatch\nargs: {args:?}\ninput:\n{stdin}");
}

fn check(dir: &Path, args: &[&str], stdin: &str) {
    check_with(dir, &|_| {}, args, stdin);
}

/// Build a small database file with `sqlite3` itself.
fn make_db(dir: &Path, name: &str, sql: &str) {
    let out = Command::new("sqlite3")
        .arg(dir.join(name))
        .arg(sql)
        .output()
        .unwrap();
    assert!(out.status.success());
}

const SAMPLE: &str = "create table t(a integer primary key, b unique);\
    create table c(x references t(b));\
    create table z(a integer primary key autoincrement, b);\
    insert into z(b) values(1),(2);\
    create table y(p, q, primary key(p,q)) without rowid;\
    insert into y values(1,2);\
    create table x(m text, n); insert into x values('it''s', x'01'), (NULL, 2.5);\
    create view v as select * from x;\
    create trigger tr after insert on x begin select 1; end;\
    create index xi on x(n); analyze;";

#[test]
fn help_text_matches() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let d = scratch("help");
    check(&d, &["-help"], "");
    for p in [
        "",
        "-all",
        "0",
        "eqp",
        "mode",
        "o",
        "on",
        "nothing",
        "parameter",
        "sep",
        "safe",
    ] {
        check(&d, &[], &format!(".help {p}\n"));
    }
}

#[test]
fn parameters_and_eqp() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let d = scratch("param");
    check(
        &d,
        &[],
        ".parameter set :a 1\n.parameter set $b hello\n.parameter set ?2 x'\n\
         .parameter set @c 2+3\n.parameter set :d abs(-4.5)\n.parameter list\n\
         select :a, $b, ?2, ?1, @c, :d, :zz;\n.parameter unset :a\n.parameter list\n\
         .parameter clear\n.parameter list\n.parameter\n.parameter foo\n\
         select $int_42, $text_hi, typeof(:nan);\n",
    );
    check(
        &d,
        &[],
        ".eqp on\ncreate table t(a,b); create index ti on t(a);\n\
         select * from t where a=1;\n.mode box\n\
         select * from t where a=1 union select 1,2;\ninsert into t values(1,2);\n\
         .tables\nexplain query plan select * from t;\n.show\n.eqp off\nselect 3;\n",
    );
    check(
        &d,
        &["-eqp"],
        "create table t(a); select * from t where a=1;\n",
    );
}

#[test]
fn open_and_hexdb() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let d = scratch("open");
    let clean = |d: &Path| {
        for f in ["o1.db", "o1.db-journal", "o1.db-wal"] {
            let _ = std::fs::remove_file(d.join(f));
        }
    };
    check_with(
        &d,
        &clean,
        &[],
        "create table x(a); insert into x values(1);\n.open o1.db\n\
         create table t(a); insert into t values(5);\n.databases\n.open\n\
         select * from t;\n.open o1.db\nselect * from t;\n.open --readonly o1.db\n\
         insert into t values(6);\nselect * from t;\n.databases\n.open --new o1.db\n\
         .tables\n.open --ifexists nonexist.db\n.show\n.open --deserialize o1.db\n\
         .tables\n.open --bogus\n.open a b\n",
    );
    check_with(&d, &clean, &["-ifexists", "o1.db"], "select 1;\n");
    check_with(&d, &clean, &["-readonly", "o1.db"], ".tables\n");

    make_db(&d, "r.db", SAMPLE);
    let out = Command::new("sqlite3")
        .arg(d.join("r.db"))
        .arg(".dbtotxt")
        .output()
        .unwrap();
    let txt = String::from_utf8(out.stdout).unwrap();
    check(&d, &["r.db"], ".dbtotxt\n.dbinfo\n");
    check(
        &d,
        &[],
        &format!(".open --hexdb\n{txt}select * from x;\n.tables\nselect * from z;\n"),
    );
}

#[test]
fn safe_mode_and_functions() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let d = scratch("safe");
    let clean = |d: &Path| {
        let _ = std::fs::remove_file(d.join("x.db"));
    };
    check_with(
        &d,
        &clean,
        &[],
        "select 1;\n.safe\nattach 'x.db' as x;\nselect 2;\n",
    );
    check(&d, &[], ".safe\nselect readfile('nothing');\n");
    check(
        &d,
        &[],
        "select 1;\n.safe\nselect writefile('x.txt','a');\n",
    );
    check(
        &d,
        &[],
        "select tryeval('select 5');\n.safe\nselect tryeval('select 5');\n",
    );
    for c in [".open x.db", ".shell echo hi", ".cd /", ".load foo"] {
        check_with(
            &d,
            &clean,
            &["-safe"],
            &format!("create table t(a);\n{c}\nselect 9;\n"),
        );
    }
    check(
        &d,
        &["-safe", "-nonce", "abc"],
        ".nonce abc\n.shell echo hi\n.shell echo hi2\n",
    );
    check(&d, &["-safe", "-nonce", "abc"], ".nonce xyz\n");
    check(
        &d,
        &[],
        "select tryeval('select null', 'select 7'), tryeval('bogus', 'select 3'), \
         tryeval('FAIL','bogus');\n",
    );
    check(
        &d,
        &[],
        "create table t(a,b);\ninsert into t values(1,'x'),(2,x'00ff'),(3,null),(4,2.5);\n\
         select lower(hex(sha3_query('select * from t')));\n\
         select lower(hex(sha3_query('select 1; select 2;', 384)));\n\
         .sha3sum\n.sha3sum --schema\n.sha3sum t\n.sha3sum --sha3-512 %\n.sha3sum nomatch\n",
    );
}

#[test]
fn database_inspection_commands() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let d = scratch("inspect");
    make_db(&d, "r.db", SAMPLE);
    for c in [
        ".diskused",
        ".recover",
        ".recover --no-rowids",
        ".recover --unsafe",
        ".lint fkey-indexes",
        ".lint fkey-indexes -groupbyparent -verbose",
        ".lint",
        ".vfsinfo",
        ".vfslist",
        ".vfsname",
        ".limit",
        ".limit length 100",
        ".limit xyz",
        ".dbconfig",
        ".dbconfig defensive off",
        ".fullschema",
        ".stats off",
        ".crlf",
        ".timeout 5",
    ] {
        check(&d, &["r.db"], &format!("{c}\n.show\n"));
    }
    check(&d, &[], ".diskused\n");
    check(
        &d,
        &[],
        "create table a(x);\n.diskused\n.diskused temp\n.diskused nosuch\n\
         .diskused a b\nattach 'r.db' as aux;\n.diskused aux\n",
    );
    // Abbreviated command names resolve as in the C shell.
    for c in [
        ".d", ".e", ".o", ".op", ".tim", ".li", ".l", ".p", ".r", ".vfs",
    ] {
        check(&d, &["r.db"], &format!("{c}\n"));
    }
}
