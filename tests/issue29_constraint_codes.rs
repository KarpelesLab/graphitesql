//! Issue #29: every constraint violation reports SQLite's exact extended
//! result code (`sqlite3_extended_errcode`) and message. Expected values were
//! taken from SQLite 3.55 (`sqlite3_extended_errcode` after each statement).
use graphitesql::{Connection, Error};

const CHECK: i32 = 275;
const FOREIGNKEY: i32 = 787;
const NOTNULL: i32 = 1299;
const PRIMARYKEY: i32 = 1555;
const TRIGGER: i32 = 1811;
const UNIQUE: i32 = 2067;
const ROWID: i32 = 2579;
const DATATYPE: i32 = 3091;

fn err(c: &mut Connection, sql: &str) -> Error {
    c.execute(sql)
        .err()
        .unwrap_or_else(|| panic!("{sql}: expected an error"))
}

#[test]
fn constraint_extended_codes() {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(
        "CREATE TABLE ipk(id INTEGER PRIMARY KEY, u UNIQUE, nn NOT NULL DEFAULT 0, ck CHECK(ck>0));
         CREATE TABLE cpk(a, b, c UNIQUE, PRIMARY KEY(a, b));
         CREATE TABLE tpk(a TEXT PRIMARY KEY, b);
         CREATE TABLE wr(a PRIMARY KEY, b UNIQUE) WITHOUT ROWID;
         CREATE TABLE nopk(x UNIQUE);
         CREATE UNIQUE INDEX ui ON tpk(b);
         CREATE TABLE st(i INTEGER) STRICT;
         CREATE TABLE p(id INTEGER PRIMARY KEY);
         CREATE TABLE ch(pid REFERENCES p(id));
         CREATE TABLE trg(x);
         CREATE TRIGGER tr BEFORE INSERT ON trg BEGIN SELECT RAISE(ABORT, 'nope'); END;
         PRAGMA foreign_keys=ON;
         INSERT INTO ipk VALUES(1, 1, 0, 1);
         INSERT INTO cpk VALUES(1, 1, 1);
         INSERT INTO tpk VALUES('k', 1);
         INSERT INTO wr VALUES(1, 1);
         INSERT INTO nopk(rowid, x) VALUES(1, 1);",
    )
    .unwrap();
    let cases: &[(&str, i32, &str)] = &[
        (
            "INSERT INTO ipk VALUES(1, 2, 0, 1)",
            PRIMARYKEY,
            "UNIQUE constraint failed: ipk.id",
        ),
        ("UPDATE ipk SET id = 1 WHERE 0", 0, ""),
        (
            "INSERT INTO ipk VALUES(2, 1, 0, 1)",
            UNIQUE,
            "UNIQUE constraint failed: ipk.u",
        ),
        (
            "INSERT INTO ipk VALUES(2, 2, NULL, 1)",
            NOTNULL,
            "NOT NULL constraint failed: ipk.nn",
        ),
        (
            "INSERT INTO ipk VALUES(2, 2, 0, -1)",
            CHECK,
            "CHECK constraint failed: ck>0",
        ),
        (
            "INSERT INTO cpk VALUES(1, 1, 2)",
            PRIMARYKEY,
            "UNIQUE constraint failed: cpk.a, cpk.b",
        ),
        (
            "INSERT INTO cpk VALUES(1, 2, 1)",
            UNIQUE,
            "UNIQUE constraint failed: cpk.c",
        ),
        (
            "INSERT INTO tpk VALUES('k', 2)",
            PRIMARYKEY,
            "UNIQUE constraint failed: tpk.a",
        ),
        (
            "INSERT INTO tpk VALUES('j', 1)",
            UNIQUE,
            "UNIQUE constraint failed: tpk.b",
        ),
        (
            "INSERT INTO wr VALUES(1, 2)",
            PRIMARYKEY,
            "UNIQUE constraint failed: wr.a",
        ),
        (
            "INSERT INTO wr VALUES(2, 1)",
            UNIQUE,
            "UNIQUE constraint failed: wr.b",
        ),
        (
            "INSERT INTO nopk(rowid, x) VALUES(1, 2)",
            ROWID,
            "UNIQUE constraint failed: nopk.rowid",
        ),
        (
            "INSERT INTO nopk(rowid, x) VALUES(2, 1)",
            UNIQUE,
            "UNIQUE constraint failed: nopk.x",
        ),
        ("UPDATE ipk SET id = 1 WHERE id = 1", 0, ""),
        (
            "INSERT INTO st VALUES('x')",
            DATATYPE,
            "cannot store TEXT value in INTEGER column st.i",
        ),
        (
            "INSERT INTO ch VALUES(9)",
            FOREIGNKEY,
            "FOREIGN KEY constraint failed",
        ),
        ("INSERT INTO trg VALUES(1)", TRIGGER, "nope"),
    ];
    for &(sql, code, msg) in cases {
        if code == 0 {
            c.execute(sql).unwrap();
            continue;
        }
        let e = err(&mut c, sql);
        assert_eq!(e.code(), 19, "{sql}");
        assert_eq!(e.extended_code(), code, "{sql}");
        assert_eq!(e.to_string(), msg, "{sql}");
    }
    // UPDATE paths and RETURNING report the same codes.
    c.execute("INSERT INTO ipk VALUES(2, 2, 0, 1)").unwrap();
    assert_eq!(
        err(&mut c, "UPDATE ipk SET id = 1 WHERE id = 2").extended_code(),
        PRIMARYKEY
    );
    assert_eq!(
        err(&mut c, "UPDATE ipk SET u = 1 WHERE id = 2").extended_code(),
        UNIQUE
    );
    let e = c
        .execute_returning(
            "INSERT INTO ipk VALUES(1, 9, 0, 1) RETURNING id",
            &Default::default(),
        )
        .unwrap_err();
    assert_eq!(e.extended_code(), PRIMARYKEY);
}
