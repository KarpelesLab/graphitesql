//! Statements that write, run through a prepared `Statement`
//! (`Connection::prepare_mut`, `Statement::execute`, `Statement::query` on
//! DML / RETURNING / DDL / PRAGMA), and the `Row` accessors by name and by
//! storage class. The resulting databases are checked against the `sqlite3`
//! CLI running the same statements.

#![cfg(feature = "std")]

use graphitesql::{Connection, Error, Value, ValueRef, ValueType};
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// `sql` run by the `sqlite3` CLI on a fresh in-memory database
/// (`.mode list`).
fn sqlite3(sql: &str) -> String {
    let o = Command::new("sqlite3")
        .arg(":memory:")
        .arg(sql)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

/// `sql`'s rows in `sqlite3`'s list format.
fn listing(db: &Connection, sql: &str) -> String {
    let mut out = String::new();
    for row in db.query(sql).unwrap().rows {
        let cells: Vec<String> = row
            .iter()
            .map(|v| match v {
                Value::Null => String::new(),
                Value::Integer(i) => i.to_string(),
                Value::Real(r) => format!("{r:?}"),
                Value::Text(t) => t.to_string(),
                Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
            })
            .collect();
        out.push_str(&cells.join("|"));
        out.push('\n');
    }
    out
}

#[test]
fn insert_update_delete_rerun_with_new_bindings() {
    let mut db = Connection::open_memory().unwrap();
    let mut create = db
        .prepare_mut("CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c)")
        .unwrap();
    assert_eq!(create.execute().unwrap(), 0);
    drop(create);

    let mut ins = db
        .prepare_mut("INSERT INTO t(b, c) VALUES (?1, :c)")
        .unwrap();
    assert_eq!(ins.column_count(), 0);
    assert_eq!(ins.parameter_count(), 2);
    for i in 1..=20 {
        ins.bind(1, Value::Text(format!("n{i}").into())).unwrap();
        ins.bind_name(":c", Value::Integer(i * 10));
        assert_eq!(ins.execute().unwrap(), 1);
        assert_eq!(ins.connection().last_insert_rowid(), i);
    }
    drop(ins);

    let mut upd = db
        .prepare_mut("UPDATE t SET c = c + 1 WHERE a <= ?")
        .unwrap();
    upd.bind(1, Value::Integer(5)).unwrap();
    assert_eq!(upd.execute().unwrap(), 5);
    upd.bind(1, Value::Integer(2)).unwrap();
    assert_eq!(upd.execute().unwrap(), 2);
    assert_eq!(upd.connection().changes(), 2);
    drop(upd);

    let mut del = db.prepare_mut("DELETE FROM t WHERE a % ?1 = 0").unwrap();
    del.bind(1, Value::Integer(3)).unwrap();
    assert_eq!(del.execute().unwrap(), 6);
    // `query` runs it too (no rows).
    del.bind(1, Value::Integer(2)).unwrap();
    let mut rows = del.query().unwrap();
    assert_eq!(rows.column_count(), 0);
    assert!(rows.next().unwrap().is_none());
    drop(rows);
    assert_eq!(del.connection().changes(), 7);
    drop(del);
    assert_eq!(
        db.query("PRAGMA integrity_check").unwrap().rows,
        vec![vec![Value::Text("ok".into())]]
    );

    if !sqlite3_available() {
        return;
    }
    let mut script = String::from("CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c);");
    for i in 1..=20 {
        script.push_str(&format!("INSERT INTO t(b, c) VALUES ('n{i}', {});", i * 10));
    }
    script.push_str(
        "UPDATE t SET c = c + 1 WHERE a <= 5; UPDATE t SET c = c + 1 WHERE a <= 2;\
         DELETE FROM t WHERE a % 3 = 0; DELETE FROM t WHERE a % 2 = 0;\
         SELECT * FROM t ORDER BY a;",
    );
    assert_eq!(listing(&db, "SELECT * FROM t ORDER BY a"), sqlite3(&script));
}

#[test]
fn returning_rows_are_stepped() {
    let mut db = Connection::open_memory().unwrap();
    db.execute("CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT)")
        .unwrap();
    let mut ins = db
        .prepare_mut("INSERT INTO t(b) VALUES (?1), (?1 || '!') RETURNING a, upper(b) AS ub")
        .unwrap();
    assert_eq!(ins.column_names(), ["a", "ub"]);
    assert_eq!(ins.column_decltype(0), Some("INTEGER"));
    assert_eq!(ins.column_decltype(1), None);
    let mut got = Vec::new();
    for w in ["x", "y"] {
        ins.bind(1, Value::Text(w.into())).unwrap();
        let mut rows = ins.query().unwrap();
        assert_eq!(rows.columns(), ["a", "ub"]);
        while let Some(r) = rows.next().unwrap() {
            assert_eq!(r.column_index("UB"), Some(1));
            got.push((r.get_by_name("a").unwrap(), r.get_by_name("ub").unwrap()));
        }
    }
    assert_eq!(
        got,
        [
            (Value::Integer(1), Value::Text("X".into())),
            (Value::Integer(2), Value::Text("X!".into())),
            (Value::Integer(3), Value::Text("Y".into())),
            (Value::Integer(4), Value::Text("Y!".into())),
        ]
    );
    // `execute` runs it and returns the changes.
    ins.bind(1, Value::Text("z".into())).unwrap();
    assert_eq!(ins.execute().unwrap(), 2);
    drop(ins);

    let mut del = db
        .prepare_mut("DELETE FROM t WHERE a > ? RETURNING *")
        .unwrap();
    del.bind(1, Value::Integer(4)).unwrap();
    let mut rows = del.query().unwrap();
    let mut n = 0;
    while let Some(r) = rows.next().unwrap() {
        assert_eq!(r.column_type(0), Some(ValueType::Integer));
        assert_eq!(r.column_type(1), Some(ValueType::Text));
        n += 1;
    }
    assert_eq!(n, 2);

    if sqlite3_available() {
        let want = sqlite3(
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);\
             INSERT INTO t(b) VALUES ('x'), ('x' || '!') RETURNING a, upper(b) AS ub;\
             INSERT INTO t(b) VALUES ('y'), ('y' || '!') RETURNING a, upper(b) AS ub;",
        );
        assert_eq!(want, "1|X\n2|X!\n3|Y\n4|Y!\n");
    }
}

#[test]
fn ddl_transactions_and_pragmas() {
    let mut db = Connection::open_memory().unwrap();
    for sql in [
        "BEGIN",
        "CREATE TABLE t(x)",
        "CREATE INDEX tx ON t(x)",
        "SAVEPOINT s",
        "INSERT INTO t VALUES (1), (2)",
        "RELEASE s",
        "COMMIT",
    ] {
        let mut st = db.prepare_mut(sql).unwrap();
        assert_eq!(st.column_count(), 0, "{sql}");
        let n = st.execute().unwrap();
        assert_eq!(n, if sql.starts_with("INSERT") { 2 } else { 0 }, "{sql}");
    }
    assert!(db.is_autocommit());

    // A PRAGMA that writes, through `query` and `execute`.
    let mut set = db.prepare_mut("PRAGMA user_version = 7").unwrap();
    let mut rows = set.query().unwrap();
    assert!(rows.next().unwrap().is_none());
    drop(rows);
    drop(set);
    let mut get = db.prepare_mut("PRAGMA user_version").unwrap();
    assert_eq!(get.column_names(), ["user_version"]);
    let mut rows = get.query().unwrap();
    assert_eq!(
        rows.next().unwrap().unwrap().get_ref(0),
        Some(ValueRef::Integer(7))
    );
    drop(rows);
    drop(get);
    // A setter that returns a row.
    let mut jm = db.prepare_mut("PRAGMA journal_mode = MEMORY").unwrap();
    let mut rows = jm.query().unwrap();
    let mode = rows.next().unwrap().unwrap().get(0);
    drop(rows);
    drop(jm);
    // A SELECT through `execute`: rows discarded, no changes.
    let mut sel = db.prepare_mut("SELECT * FROM t").unwrap();
    assert_eq!(sel.execute().unwrap(), 0);
    drop(sel);
    assert_eq!(
        db.query("PRAGMA integrity_check").unwrap().rows,
        vec![vec![Value::Text("ok".into())]]
    );

    if sqlite3_available() {
        let want = sqlite3(
            "BEGIN; CREATE TABLE t(x); CREATE INDEX tx ON t(x); SAVEPOINT s;\
             INSERT INTO t VALUES (1), (2); RELEASE s; COMMIT;\
             PRAGMA user_version = 7; PRAGMA journal_mode = MEMORY;\
             SELECT * FROM t; PRAGMA user_version;",
        );
        let mode = match mode {
            Some(Value::Text(t)) => t.to_string(),
            v => panic!("{v:?}"),
        };
        assert_eq!(want, format!("{mode}\n1\n2\n7\n"));
    }
}

#[test]
fn shared_statements_only_read() {
    let mut db = Connection::open_memory().unwrap();
    db.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1);")
        .unwrap();
    let mut ins = db.prepare("INSERT INTO t VALUES (2)").unwrap();
    assert!(matches!(ins.execute(), Err(Error::Unsupported(_))));
    assert!(matches!(ins.query(), Err(Error::Unsupported(_))));
    let mut ddl = db.prepare("CREATE TABLE u(y)").unwrap();
    assert!(matches!(ddl.execute(), Err(Error::Unsupported(_))));
    let mut sel = db.prepare("SELECT * FROM t").unwrap();
    assert_eq!(sel.execute().unwrap(), 0);
    let mut pragma = db.prepare("PRAGMA table_info(t)").unwrap();
    assert_eq!(pragma.execute().unwrap(), 0);
    drop((ins, ddl, sel, pragma));
    assert_eq!(
        db.query("SELECT count(*) FROM t").unwrap().rows[0][0],
        Value::Integer(1)
    );
}

#[test]
fn errors_leave_the_statement_reusable() {
    let mut db = Connection::open_memory().unwrap();
    db.execute("CREATE TABLE t(a INTEGER PRIMARY KEY, b NOT NULL)")
        .unwrap();
    let mut ins = db.prepare_mut("INSERT INTO t VALUES (?1, ?2)").unwrap();
    ins.bind(1, Value::Integer(1)).unwrap();
    ins.bind(2, Value::Integer(1)).unwrap();
    assert_eq!(ins.execute().unwrap(), 1);
    let e = ins.execute().unwrap_err();
    let want = "UNIQUE constraint failed: t.a";
    assert!(e.to_string().contains(want), "{e}");
    ins.bind(1, Value::Integer(2)).unwrap();
    ins.bind(2, Value::Null).unwrap();
    let e = ins.execute().unwrap_err();
    assert!(
        e.to_string().contains("NOT NULL constraint failed: t.b"),
        "{e}"
    );
    ins.bind(2, Value::Integer(2)).unwrap();
    assert_eq!(ins.execute().unwrap(), 1);
    // A run-time error of a RETURNING statement, through `query`.
    drop(ins);
    let mut ret = db
        .prepare_mut("INSERT INTO t VALUES (?1, 0) RETURNING a")
        .unwrap();
    ret.bind(1, Value::Integer(1)).unwrap();
    let e = ret.query().unwrap_err();
    assert!(e.to_string().contains(want), "{e}");
    ret.bind(1, Value::Integer(3)).unwrap();
    let mut rows = ret.query().unwrap();
    assert_eq!(
        rows.next().unwrap().unwrap().get(0),
        Some(Value::Integer(3))
    );
    drop(rows);
    drop(ret);
    assert_eq!(
        listing(&db, "SELECT * FROM t ORDER BY a"),
        "1|1\n2|2\n3|0\n"
    );
}

/// A statement prepared before another connection changed the schema is
/// prepared again when it next runs, as `sqlite3_step` does.
#[test]
fn reprepared_after_a_foreign_schema_change() {
    let dir = std::env::temp_dir().join(format!(
        "graphitesql_query_prepare_mut_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.db");
    let path = path.to_str().unwrap();
    let mut a = Connection::create(path).unwrap();
    a.execute("CREATE TABLE t(x, y)").unwrap();
    let mut b = Connection::open(path).unwrap();
    let mut ins = a.prepare_mut("INSERT INTO t VALUES (?1, ?1 * 2)").unwrap();
    let mut sel_cols = 0;
    for i in 0..4 {
        if i == 2 {
            b.execute("ALTER TABLE t ADD COLUMN z DEFAULT 'zz'")
                .unwrap();
        }
        ins.bind(1, Value::Integer(i)).unwrap();
        match ins.execute() {
            Ok(n) => assert_eq!(n, 1),
            Err(e) => {
                // SQLite: "table t has 3 columns but 2 values were supplied".
                assert!(i >= 2, "{e}");
                assert!(e.to_string().contains("3 columns but 2 values"), "{e}");
                sel_cols += 1;
            }
        }
    }
    assert_eq!(sel_cols, 2);
    drop(ins);
    let sel = a.prepare("SELECT * FROM t").unwrap();
    assert_eq!(sel.column_count(), 3);
    drop(sel);
    assert_eq!(
        listing(&a, "SELECT * FROM t ORDER BY x"),
        "0|0|zz\n1|2|zz\n"
    );
    drop((a, b));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn row_accessors_by_name_and_type() {
    let db = Connection::open_memory().unwrap();
    let mut st = db
        .prepare(
            "SELECT 1 AS i, 2.5 AS r, 'x' AS t, x'00' AS b, NULL AS n, zeroblob(2) AS z, 1 AS I",
        )
        .unwrap();
    let mut rows = st.query().unwrap();
    let r = rows.next().unwrap().unwrap();
    assert_eq!(r.column_names(), ["i", "r", "t", "b", "n", "z", "I"]);
    let types: Vec<_> = (0..8).map(|i| r.column_type(i)).collect();
    assert_eq!(
        types,
        [
            Some(ValueType::Integer),
            Some(ValueType::Real),
            Some(ValueType::Text),
            Some(ValueType::Blob),
            Some(ValueType::Null),
            Some(ValueType::Blob),
            Some(ValueType::Integer),
            None
        ]
    );
    assert_eq!(
        types[..7]
            .iter()
            .map(|t| t.unwrap().code())
            .collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 4, 1]
    );
    // The first of two columns with the same name (ASCII case-insensitive).
    assert_eq!(r.column_index("I"), Some(0));
    assert_eq!(r.get_ref_by_name("T"), Some(ValueRef::Text("x")));
    assert_eq!(r.get_by_name("z"), Some(Value::Blob(vec![0, 0])));
    assert_eq!(r.get_by_name("nosuch"), None);
    assert_eq!(Value::Real(1.0).value_type(), ValueType::Real);
    assert_eq!(ValueRef::Null.value_type(), ValueType::Null);
}
