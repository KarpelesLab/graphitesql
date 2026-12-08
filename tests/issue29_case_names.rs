//! Issue #29: table/index/view/trigger names match ASCII case-insensitively
//! everywhere (FROM, INSERT/UPDATE/DELETE targets, DDL, PRAGMAs, attached and
//! temp schemas), and a resolved target uses its *declared* spelling in
//! `sqlite_schema`, `sqlite_sequence` and constraint messages — like SQLite.
use graphitesql::{Connection, Value};

fn rows(c: &Connection, sql: &str) -> Vec<Vec<Value>> {
    c.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows
}

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

#[test]
fn mixed_case_names_resolve_everywhere() {
    let mut c = Connection::open_memory().unwrap();
    for s in [
        "CREATE TABLE MixedCase(Id INTEGER PRIMARY KEY AUTOINCREMENT, Val TEXT UNIQUE)",
        "INSERT INTO mixedcase(val) VALUES('a')",
        "INSERT INTO MIXEDCASE(VAL) VALUES('b')",
        "INSERT INTO \"mixedCASE\" VALUES(3,'c')",
        "UPDATE mixedcase SET val='z' WHERE id=3",
        "DELETE FROM MIXEDCASE WHERE ID=2",
        "CREATE INDEX Ix ON MIXEDcase(VAL)",
        "CREATE VIEW Vw AS SELECT * FROM mixedcase",
        "CREATE TABLE Log(x)",
        "CREATE TRIGGER Tr AFTER INSERT ON MIXEDCASE BEGIN INSERT INTO LOG VALUES(new.val); END",
        "INSERT INTO mixedcase(val) VALUES('d')",
        "ATTACH ':memory:' AS Aux",
        "CREATE TABLE aux.Other(x)",
        "INSERT INTO AUX.other VALUES(1)",
        "CREATE TEMP TABLE TT(x)",
        "INSERT INTO temp.tt VALUES(5)",
        "INSERT INTO TEMP.TT VALUES(6)",
    ] {
        c.execute(s).unwrap_or_else(|e| panic!("{s}: {e}"));
    }
    for vdbe in [false, true] {
        c.set_use_vdbe(vdbe);
        assert_eq!(
            rows(&c, "SELECT count(*) FROM MIXEDCASE"),
            [[Value::Integer(3)]]
        );
        assert_eq!(
            rows(&c, "SELECT M.val FROM mixedcase m WHERE m.ID = 1"),
            [[t("a")]]
        );
        assert_eq!(
            rows(&c, "SELECT MIXEDCASE.Val FROM main.mixedCase WHERE id=3"),
            [[t("z")]]
        );
        assert_eq!(rows(&c, "SELECT count(*) FROM vw"), [[Value::Integer(3)]]);
        assert_eq!(rows(&c, "SELECT * FROM log"), [[t("d")]]);
        assert_eq!(rows(&c, "SELECT * FROM Aux.OTHER"), [[Value::Integer(1)]]);
        assert_eq!(rows(&c, "SELECT count(*) FROM tt"), [[Value::Integer(2)]]);
        assert_eq!(
            rows(&c, "SELECT name FROM pragma_table_info('MIXEDCASE')"),
            [[t("Id")], [t("Val")]]
        );
    }
    // Declared spellings are what get stored.
    assert_eq!(
        rows(
            &c,
            "SELECT type, name, tbl_name FROM sqlite_master WHERE type<>'table' ORDER BY name"
        ),
        [
            [t("index"), t("Ix"), t("MixedCase")],
            [t("trigger"), t("Tr"), t("MIXEDCASE")],
            [t("view"), t("Vw"), t("Vw")],
            [
                t("index"),
                t("sqlite_autoindex_MixedCase_1"),
                t("MixedCase")
            ],
        ]
    );
    assert_eq!(
        rows(&c, "SELECT * FROM sqlite_sequence"),
        [[t("MixedCase"), Value::Integer(4)]]
    );
    // Constraint messages name the declared table.
    let e = c
        .execute("INSERT INTO mixedcase(val) VALUES('a')")
        .unwrap_err();
    assert_eq!(e.to_string(), "UNIQUE constraint failed: MixedCase.Val");
    // Name collisions are case-insensitive.
    let e = c.execute("CREATE TABLE MIXEDCASE(x)").unwrap_err();
    assert!(
        e.to_string().contains("table MIXEDCASE already exists"),
        "{e}"
    );
    let e = c.execute("CREATE INDEX IX ON log(x)").unwrap_err();
    assert!(e.to_string().contains("index IX already exists"), "{e}");
    // RENAME follows the declared name into dependents, the autoindex and
    // sqlite_sequence.
    c.execute("ALTER TABLE mixedcase RENAME TO MC2").unwrap();
    assert_eq!(
        rows(
            &c,
            "SELECT type, name, tbl_name FROM sqlite_master WHERE type IN ('index','trigger') ORDER BY name"
        ),
        [
            [t("index"), t("Ix"), t("MC2")],
            [t("trigger"), t("Tr"), t("MC2")],
            [t("index"), t("sqlite_autoindex_MC2_1"), t("MC2")],
        ]
    );
    assert_eq!(
        rows(&c, "SELECT * FROM sqlite_sequence"),
        [[t("MC2"), Value::Integer(4)]]
    );
    for s in [
        "DROP TRIGGER tr",
        "DROP VIEW VW",
        "DROP INDEX ix",
        "DROP TABLE mc2",
        "DETACH AUX",
    ] {
        c.execute(s).unwrap_or_else(|e| panic!("{s}: {e}"));
    }
    assert_eq!(
        rows(&c, "SELECT name FROM sqlite_master"),
        [[t("sqlite_sequence")], [t("Log")]]
    );
    assert!(rows(&c, "SELECT * FROM sqlite_sequence").is_empty());
    assert_eq!(rows(&c, "PRAGMA integrity_check"), [[t("ok")]]);
}
