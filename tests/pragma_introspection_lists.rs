//! `PRAGMA pragma_list` / `module_list` / `compile_options` — introspection over
//! graphite's own registries. Each returns non-empty, sensible rows with sqlite's
//! column shape; the content is graphite's true capability set. `function_list`
//! and `module_list` list the oracle's entries graphite implements, in the
//! oracle's (hash) order.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};

fn names(c: &Connection, sql: &str) -> Vec<String> {
    c.query(sql)
        .unwrap()
        .rows
        .iter()
        .map(|r| match &r[0] {
            Value::Text(s) => s.to_string(),
            other => panic!("expected text, got {other:?}"),
        })
        .collect()
}

#[test]
fn pragma_list_is_populated_sorted_and_self_describing() {
    let c = Connection::open_memory().unwrap();
    let r = c.query("PRAGMA pragma_list").unwrap();
    assert_eq!(r.columns, vec!["name"]);
    let ns = names(&c, "PRAGMA pragma_list");
    assert!(ns.len() > 40, "expected many pragmas, got {}", ns.len());
    // Alphabetical, as sqlite's aPragmaName[] reports.
    let mut sorted = ns.clone();
    sorted.sort();
    assert_eq!(ns, sorted, "pragma_list must be alphabetical");
    // It lists itself and the pragmas graphite genuinely implements.
    for want in [
        "pragma_list",
        "module_list",
        "compile_options",
        "table_info",
        "journal_mode",
        "user_version",
        "wal_checkpoint",
    ] {
        assert!(ns.iter().any(|n| n == want), "pragma_list missing {want}");
    }
}

#[test]
fn module_list_reports_builtin_modules() {
    let c = Connection::open_memory().unwrap();
    let r = c.query("PRAGMA module_list").unwrap();
    assert_eq!(r.columns, vec!["name"]);
    let ns = names(&c, "PRAGMA module_list");
    for want in ["rtree", "rtree_i32", "geopoly", "generate_series", "dbstat"] {
        assert!(ns.iter().any(|n| n == want), "module_list missing {want}");
    }
    #[cfg(feature = "fts5")]
    assert!(ns.iter().any(|n| n == "fts5"), "module_list missing fts5");
}

#[test]
fn compile_options_reports_enabled_features() {
    let c = Connection::open_memory().unwrap();
    let r = c.query("PRAGMA compile_options").unwrap();
    assert_eq!(r.columns, vec!["compile_options"]);
    let ns = names(&c, "PRAGMA compile_options");
    assert!(!ns.is_empty());
    for want in ["ENABLE_RTREE", "ENABLE_GEOPOLY", "ENABLE_MATH_FUNCTIONS"] {
        assert!(
            ns.iter().any(|n| n == want),
            "compile_options missing {want}"
        );
    }
    #[cfg(feature = "fts5")]
    assert!(
        ns.iter().any(|n| n == "ENABLE_FTS5"),
        "compile_options should report ENABLE_FTS5 when built with fts5"
    );
}

#[test]
fn function_list_is_populated_and_sqlite_shaped() {
    let c = Connection::open_memory().unwrap();
    let r = c.query("PRAGMA function_list").unwrap();
    // Same six columns as sqlite's `PRAGMA function_list`.
    assert_eq!(
        r.columns,
        vec!["name", "builtin", "type", "enc", "narg", "flags"]
    );
    assert!(
        r.rows.len() > 100,
        "expected many functions, got {}",
        r.rows.len()
    );
    // Every row: enc is utf8, type is one of s/a/w; the built-in table
    // (`builtin` 1) comes first, then the application-defined functions.
    let mut seen_app = false;
    for row in &r.rows {
        assert_eq!(row[3], Value::Text("utf8".into()), "enc must be utf8");
        match &row[2] {
            Value::Text(t) => assert!(
                t == "s" || t == "a" || t == "w",
                "type must be s/a/w, got {t}"
            ),
            other => panic!("type must be text, got {other:?}"),
        }
        match row[1] {
            Value::Integer(1) => assert!(!seen_app, "built-ins come first"),
            Value::Integer(0) => seen_app = true,
            ref other => panic!("builtin must be 0/1, got {other:?}"),
        }
    }
    let ns = names(&c, "PRAGMA function_list");
    // A spread of functions graphite genuinely registers must be present.
    for want in [
        "abs",
        "coalesce",
        "json_extract",
        "printf",
        "substr",
        "sum",
        "count",
        "row_number",
        "sqlite_compileoption_used",
        "sqlite_compileoption_get",
        "regexp",
        "sha3",
    ] {
        assert!(ns.iter().any(|n| n == want), "function_list missing {want}");
    }
    #[cfg(feature = "fts5")]
    for want in ["bm25", "highlight", "snippet"] {
        assert!(
            ns.iter().any(|n| n == want),
            "function_list missing fts5 {want}"
        );
    }
}

#[test]
fn function_list_reports_kind_arity_and_flags() {
    let c = Connection::open_memory().unwrap();
    let r = c.query("PRAGMA function_list").unwrap();
    let find = |name: &str, kind: &str, narg: i64| -> Option<(i64, i64)> {
        r.rows
            .iter()
            .find_map(|row| match (&row[0], &row[1], &row[2], &row[4], &row[5]) {
                (
                    Value::Text(n),
                    Value::Integer(b),
                    Value::Text(k),
                    Value::Integer(a),
                    Value::Integer(f),
                ) if n == name && k == kind && *a == narg => Some((*b, *f)),
                _ => None,
            })
    };
    // (builtin, flags) as sqlite reports them: deterministic built-ins are
    // innocuous (0x200000) and deterministic (0x800).
    assert_eq!(find("abs", "s", 1), Some((1, 2_099_200)));
    // Variadic built-ins keep the C table's nArg (`-4`: two or more).
    assert_eq!(find("coalesce", "s", -4), Some((1, 2_099_200)));
    // Every built-in aggregate is also a window function: type 'w'.
    assert_eq!(find("sum", "w", 1), Some((1, 2_097_152)));
    assert_eq!(find("row_number", "w", 0), Some((1, 2_097_152)));
    // min/max appear as both scalar and aggregate.
    assert_eq!(find("min", "s", -3), Some((1, 2_099_200)));
    assert_eq!(find("min", "w", 1), Some((1, 2_097_152)));
    // The shell-registered extension functions are not built in.
    assert_eq!(find("regexp", "s", 2), Some((0, 2_099_200)));
    // An application-defined function is listed too.
    let mut c = Connection::open_memory().unwrap();
    c.register_function("my_fn", |_| Ok(Value::Null));
    let r = c.query("PRAGMA function_list").unwrap();
    assert!(
        r.rows
            .iter()
            .any(|row| row[0] == Value::Text("my_fn".into())
                && row[1] == Value::Integer(0)
                && row[4] == Value::Integer(-1))
    );
}

/// `PRAGMA function_list` / `module_list` list the oracle's entries in its
/// order, less the ones graphitesql does not implement.
#[test]
fn function_and_module_lists_follow_the_oracle_order() {
    let Ok(out) = std::process::Command::new("sqlite3")
        .arg(":memory:")
        .arg("PRAGMA function_list; SELECT '--'; PRAGMA module_list")
        .output()
    else {
        return;
    };
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (funcs, mods) = text.split_once("--\n").unwrap();
    let c = Connection::open_memory().unwrap();
    let ours = |sql: &str| -> Vec<String> {
        c.query(sql)
            .unwrap()
            .rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| match v {
                        Value::Text(t) => t.to_string(),
                        Value::Integer(i) => i.to_string(),
                        other => panic!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect()
    };
    for (sql, oracle) in [
        ("PRAGMA function_list", funcs),
        ("PRAGMA module_list", mods),
    ] {
        let got = ours(sql);
        let want: Vec<String> = oracle
            .lines()
            .filter(|l| got.iter().any(|g| g == l))
            .map(String::from)
            .collect();
        assert_eq!(
            got, want,
            "{sql}: not the oracle's rows in the oracle's order"
        );
    }
}

/// The four introspection lists are also exposed as eponymous table-valued
/// functions (`SELECT … FROM pragma_<name>`), exactly as sqlite does — usable in
/// a FROM clause and drivable by `WHERE`, not just as a bare `PRAGMA` statement.
#[test]
fn introspection_lists_usable_as_table_valued_functions() {
    let c = Connection::open_memory().unwrap();
    for tvf in [
        "pragma_function_list",
        "pragma_module_list",
        "pragma_pragma_list",
        "pragma_compile_options",
    ] {
        let sql = alloc_count(tvf);
        let n = match &c.query(&sql).unwrap().rows[0][0] {
            Value::Integer(n) => *n,
            other => panic!("{tvf}: expected integer count, got {other:?}"),
        };
        assert!(n > 0, "{tvf} TVF returned no rows");
    }
    // Drivable by an equality constraint on the exposed column, like sqlite.
    let hit = names(
        &c,
        "SELECT name FROM pragma_function_list WHERE name = 'abs'",
    );
    assert_eq!(hit, vec!["abs".to_string()]);
}

fn alloc_count(tvf: &str) -> String {
    let mut s = String::from("SELECT count(*) FROM ");
    s.push_str(tvf);
    s
}
