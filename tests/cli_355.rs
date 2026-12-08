//! Differential tests for the 3.55 shell: QRF-rendered `.mode` output and
//! options, error presentation, `.if`/`.check`/`.testcase`, `capable()`,
//! prompt expansion, `.dump`/`.schema`/`.indexes`, and `--runtests`. Each case
//! runs the same input through `sqlite3` (3.55 or later; skipped otherwise) and
//! `graphitesql` and compares stdout, stderr and the exit status.

#![cfg(feature = "std")]

use std::io::Write;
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

/// Run `bin ARGS` with `stdin` and NO_COLOR set; return (stdout, stderr, code).
fn run(bin: &str, args: &[&str], stdin: &str) -> (String, String, i32) {
    let mut child = Command::new(bin)
        .args(args)
        .env("NO_COLOR", "1")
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

fn check(label: &str, args: &[&str], stdin: &str) {
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let s = run("sqlite3", args, stdin);
    let r = run(g, args, stdin);
    assert_eq!(
        s, r,
        "mismatch for `{label}`\nargs: {args:?}\ninput:\n{stdin}"
    );
}

fn temp(name: &str, body: &str) -> String {
    let p = std::env::temp_dir().join(format!("gsql355_{}_{name}", std::process::id()));
    std::fs::write(&p, body).unwrap();
    p.to_str().unwrap().to_string()
}

const DATA: &str = "create table t(a,b,c);\n\
    insert into t values(1,2.5,'hello'),(22,NULL,'wide text here'),(-3,1e10,x'414243');\n";

#[test]
fn modes_and_mode_options() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let cases: &[(&str, &str)] = &[
        ("batch default", "select * from t;\n.mode\n"),
        (
            "rowcount",
            ".mode column --rowcount on\nselect * from t;\nselect * from t where 0;\n",
        ),
        (
            "titles always zero rows",
            ".mode box --titles always\nselect * from t where 0;\n",
        ),
        ("titles off", ".mode table --titles off\nselect * from t;\n"),
        (
            "ifmt",
            ".mode list --titles on --ifmt %05d\nselect * from t;\n.mode list --ifmt auto\nselect a from t;\n",
        ),
        (
            "limits",
            ".mode qbox --limits 2,5,3\nselect 'abcdefghij' as longtitle, 'x'||char(10)||'y'||char(10)||'z'||char(10)||'w';\n",
        ),
        ("verbose", ".mode -v\n.mode qbox\n.mode -v\n"),
        (
            "psql markdown",
            ".mode psql\nselect * from t;\n.mode markdown --align rcl\nselect * from t;\n",
        ),
        (
            "widths wrap",
            ".mode column --widths 3,-6,4 --wrap 4\nselect * from t;\n",
        ),
        (
            "json family",
            ".mode json\nselect * from t;\n.mode jobject\nselect * from t;\n.mode jatom\nselect * from t;\n",
        ),
        (
            "c count off split",
            ".mode c\nselect * from t;\n.mode count\nselect * from t;\n.mode off\nselect * from t;\n.mode split\nselect a from t;\n",
        ),
        (
            "line csv",
            ".mode line --null NIL\nselect * from t;\n.mode csv --colsep ; --rowsep \"\\n\"\nselect * from t;\n",
        ),
        (
            "insert",
            ".mode insert foo\nselect * from t;\n.mode insert --multiinsert 100\nselect * from t;\n",
        ),
        (
            "tags",
            ".mode --tag mine\n.mode list\n.mode mine\n.mode\n.mode --list\n.mode --reset\n.mode\n",
        ),
        (
            "mode errors",
            ".mode bogus\n.mode list --nosuch\n.mode list --align xyz\n.mode list --limits nope\n.mode list --titles maybe\n",
        ),
        (
            "show",
            ".headers always\n.show\n.width 5 -3\n.nullvalue X\n.separator , ;\n.show\n",
        ),
        ("once", ".mode --once box\nselect 1 as x;\nselect 2 as y;\n"),
        (
            "quote tcl html",
            ".mode quote\nselect 1, 'a''b', x'00', 2.5, NULL;\n.mode tcl\nselect 'a\"b', char(9);\n.mode html\nselect * from t;\n",
        ),
        ("tty", ".mode tty\nselect * from t;\n.mode\n"),
        ("blob zero bytes", "select x'410042', zeroblob(2);\n"),
    ];
    for (label, script) in cases {
        check(label, &[":memory:"], &format!("{DATA}{script}"));
    }
    // `-csv` also turns the display limits off; `-header` forces titles.
    check(
        "csv option",
        &["-csv", ":memory:", "select 1 as a", ".mode"],
        "",
    );
    check(
        "header option",
        &["-header", "-box", ":memory:", "select 1 as a"],
        "",
    );
}

#[test]
fn error_presentation() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let script = "select 1;\nselect nope;\ncreate table t(a unique);\ninsert into t values(1),(1);\nselect 1 +;\n";
    let f = temp("err.sql", script);
    check("stdin", &[":memory:"], script);
    check("bail", &["-bail", ":memory:"], script);
    check(
        "read",
        &[":memory:"],
        &format!(".read {f}\nselect 2;\n.read /nonexistent/x\n"),
    );
    check("script arg", &[":memory:", "select 1", &f, "select 3"], "");
    check(
        "cmdline ordinal",
        &[
            ":memory:",
            "create table t(a unique)",
            "insert into t values(1)",
            "insert into t values(1)",
        ],
        "",
    );
    check("cmdline parse", &[":memory:", "select 1", "select x"], "");
    check(
        "-cmd",
        &[
            "-cmd",
            "select 9",
            "-cmd",
            ".mode box",
            ":memory:",
            "select 1 as z",
        ],
        "",
    );
    check(
        "dot errors",
        &[":memory:"],
        ".foo\n.mode box extra\n.indexes --bad\n",
    );
}

#[test]
fn if_check_testcase() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let script = "\
.testcase one\nselect 1, 2;\n.check 1|2\n\
.testcase two\nselect 'a  b';\n.check --any a\n\
.testcase three\nselect 'hello world';\n.check --not goodbye\n\
.testcase four\nselect 'abc123';\n.check --regexp c[0-9]+\n\
.testcase five\nselect 'x';\n.check --exact \"x\\n\"\n\
.testcase six\nselect 'x';\n.check y\n\
.testcase seven\nselect 1;\nselect 2;\n.check <<END\n1\n2\nEND\n\
.testcase eight\nselect 'multi';\n.check --glob mul*\n\
.testcase nine\nselect 'num 42';\n.check --glob \"num #\"\n\
.testcase ten\nselect 1;\n.check --glob --exact 1\n.check nothing\n\
.if capable('unsafe')\n.print unsafe-ok\n.endif\n\
.if capable('json')\n.print json-ok\n.else\n.print no-json\n.endif\n\
.if capable('nosuchthing')\n.print bad\n.elseif 0\n.print bad2\n.elseif 1\n.print good\n.else\n.print bad3\n.endif\n\
.if 0\n.if 1\n.print nested-bad\n.endif\n.check <<XX\nignored\nXX\n.endif\n\
.else\n.endif\n.elseif 1\n\
.testcase eleven\nselect x;\n.check --any \"no such column\"\n\
.safe\n.if capable('unsafe')\n.print still-unsafe\n.endif\n\
.if 1\n";
    check("stdin", &[":memory:"], script);
    let f = temp("check.sql", script);
    check("verbose script", &["-v", ":memory:", &f], "");
}

#[test]
fn prompts() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let script = "\
select shell_prompt_test('/A-/v /f> ');\n\
select shell_prompt_test('x/:y/;z//q/101/e[');\n\
select shell_prompt_test('/B/C-> ', 'select (1');\n\
select shell_prompt_test(NULL);\n\
select shell_prompt_test(NULL,'select ''abc');\n\
select shell_prompt_test('/f /F', NULL, '/a/b/c.db');\n\
select shell_prompt_test('/m/:mem/;', NULL, 'x.db');\n\
select shell_prompt_test('/q');\n\
.prompt 'P/x/052/;> ' 'C> '\n\
select shell_prompt_test(NULL);\n";
    check("prompt escapes", &[":memory:"], script);
}

#[test]
fn schema_dump_indexes() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let script = "\
create table t(a unique, b);\ncreate table u(x);\ncreate index ix on t(b);\n\
create view v as select a, b as \"q r\" from t;\n\
create trigger tr after insert on t begin select 1; end;\n\
insert into t values(1,2.5),(2,x'00');\n\
create table s(id integer primary key autoincrement, y);\ninsert into s(y) values(3);\n\
create table \"w x\"(a);\ninsert into \"w x\" values(1);\n\
.dump\n.dump t\n.dump --data-only\n.dump --nosys\n.dump --bogus\n\
.schema\n.schema v\n.schema --nosys\n.schema --debug x\n.schema sqlite_schema\n\
.tables\n.tables t%\n.indexes\n.indexes --all\n.indexes --sys\n.indexes x\n.indexes --debug\n\
.mode tty\n.dump t\n";
    check("schema/dump/indexes", &[":memory:"], script);
}

#[test]
fn runtests() {
    if !sqlite3_355() {
        eprintln!("sqlite3 >= 3.55 not found; skipping");
        return;
    }
    let a = temp(
        "rt_a.sql",
        ".testcase a\nselect 1;\n.check 1\n.testcase b\nselect 2;\n.check 3\n",
    );
    let b = temp("rt_b.sql", "select 1;\n");
    let c = temp("rt_c.sql", ".testcase c\nselect 1;\n.check 1\n");
    let g = env!("CARGO_BIN_EXE_graphitesql");
    // The child shell is argv[0], so compare each binary against itself.
    let s = run(
        "sqlite3",
        &["--runtests", &a, &b, &c, "/nonexistent.sql"],
        "",
    );
    let r = run(g, &["--runtests", &a, &b, &c, "/nonexistent.sql"], "");
    assert_eq!(s, r);
}
