//! Issue #29: SQLite's double-quoted string literal fallback ("DQS"). With
//! `SQLITE_DBCONFIG_DQS_DML`/`_DDL` on — the default library build — a
//! double-quoted identifier that names no column is a string literal.
//! Expected results were taken from SQLite (default build, DQS on).
use graphitesql::{Connection, Value};

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

#[test]
fn dqs_on_by_default() {
    let mut c = Connection::open_memory().unwrap();
    assert!(c.dqs_dml() && c.dqs_ddl());
    for vdbe in [true, false] {
        c.set_use_vdbe(vdbe);
        let r = c.query("SELECT \"abc\"").unwrap();
        assert_eq!(r.columns, ["\"abc\""]);
        assert_eq!(r.rows, [[t("abc")]]);
    }
    c.execute("CREATE TABLE t(a, b DEFAULT \"x\", CHECK(b != \"zz\"))")
        .unwrap();
    c.execute("INSERT INTO t(a) VALUES(\"v\")").unwrap();
    for vdbe in [true, false] {
        c.set_use_vdbe(vdbe);
        let r = c
            .query("SELECT \"a\", \"nope\", typeof(\"nope\"), \"nope\" || 1 FROM t")
            .unwrap();
        assert_eq!(
            r.columns,
            ["a", "\"nope\"", "typeof(\"nope\")", "\"nope\" || 1"],
            "vdbe={vdbe}"
        );
        assert_eq!(r.rows, [[t("v"), t("nope"), t("text"), t("nope1")]]);
        let r = c.query("SELECT * FROM t WHERE a = \"v\"").unwrap();
        assert_eq!(r.rows, [[t("v"), t("x")]], "vdbe={vdbe}");
        let r = c
            .query("SELECT (SELECT \"a\" FROM t AS t2 WHERE \"zz\" = \"zz\") FROM t")
            .unwrap();
        assert_eq!(r.rows, [[t("v")]], "vdbe={vdbe}");
        let r = c
            .query("SELECT count(\"a\"), count(\"zz\") FROM t GROUP BY \"zz\"")
            .unwrap();
        assert_eq!(
            r.rows,
            [[Value::Integer(1), Value::Integer(1)]],
            "vdbe={vdbe}"
        );
        // A qualified reference never falls back.
        let e = c.query("SELECT t.\"zz\" FROM t").unwrap_err();
        assert_eq!(e.to_string(), "error: no such column: t.zz");
    }
    c.execute("UPDATE t SET b = \"new\" WHERE a = \"v\"")
        .unwrap();
    assert_eq!(
        c.query("SELECT * FROM t").unwrap().rows,
        [[t("v"), t("new")]]
    );
    c.execute("CREATE VIEW v AS SELECT \"k\" AS kk FROM t")
        .unwrap();
    assert_eq!(c.query("SELECT * FROM v").unwrap().rows, [[t("k")]]);
    assert_eq!(c.query("PRAGMA integrity_check").unwrap().rows, [[t("ok")]]);
}

#[test]
fn dqs_off_reports_the_hint() {
    let mut c = Connection::open_memory().unwrap();
    c.set_dqs_dml(false);
    c.set_dqs_ddl(false);
    let hint = |n: &str| {
        format!(
            "error: no such column: \"{n}\" - should this be a string literal in single-quotes?"
        )
    };
    for vdbe in [true, false] {
        c.set_use_vdbe(vdbe);
        assert_eq!(
            c.query("SELECT \"abc\"").unwrap_err().to_string(),
            hint("abc")
        );
    }
    let e = c
        .execute("CREATE TABLE t(a, b CHECK(b != \"zz\"))")
        .unwrap_err();
    assert_eq!(e.to_string(), hint("zz"));
    c.execute("CREATE TABLE t(a, b DEFAULT \"x\")").unwrap();
    let e = c.execute("INSERT INTO t(a) VALUES(\"v\")").unwrap_err();
    assert_eq!(e.to_string(), hint("v"));
    // DML on, DDL off: only DML accepts them.
    c.set_dqs_dml(true);
    c.execute("INSERT INTO t(a) VALUES(\"v\")").unwrap();
    assert_eq!(c.query("SELECT * FROM t").unwrap().rows, [[t("v"), t("x")]]);
    let e = c
        .execute("CREATE TABLE u(a CHECK(a != \"zz\"))")
        .unwrap_err();
    assert_eq!(e.to_string(), hint("zz"));
}
