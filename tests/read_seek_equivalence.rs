//! The read-path speedups (equality seeks for joins, keyed IN / DISTINCT /
//! GROUP BY / window-partition lookups, incremental window frames, seek-narrowed
//! single-table scans, correlated-subquery seeks) must not change any result.
//! Every query here runs on graphite and on the `sqlite3` CLI over
//! mixed-affinity, mixed-collation data (numbers vs numeric text, NOCASE/RTRIM
//! text, blobs, NULLs, -0.0, 2^53 neighbours), and the outputs must be
//! identical (order included when the query has an `ORDER BY`). A few results
//! are also pinned to sqlite3's output.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const VALS: &[&str] = &[
    "NULL",
    "1",
    "2",
    "5",
    "'5'",
    "'5.0'",
    "' 5'",
    "5.0",
    "2.5",
    "'2.5'",
    "-0.0",
    "0",
    "'0'",
    "'abc'",
    "'ABC'",
    "'abc '",
    "'Abc'",
    "x'05'",
    "x'616263'",
    "10",
    "'10'",
    "9007199254740993",
    "9007199254740992.0",
    "1e2",
    "100",
];

/// A tiny deterministic PRNG (xorshift) so the corpus is reproducible.
struct Rng(u64);
impl Rng {
    fn pick(&mut self) -> &'static str {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        VALS[(self.0 % VALS.len() as u64) as usize]
    }
}

/// The schema and the deterministic (PRNG-generated) data, one statement each.
fn setup_sql() -> Vec<String> {
    let mut out: Vec<String> = [
        "CREATE TABLE a(id INTEGER PRIMARY KEY, i INT, t TEXT COLLATE NOCASE, r REAL, n, rt TEXT COLLATE RTRIM)",
        "CREATE TABLE b(id INTEGER PRIMARY KEY, i INT, t TEXT, n NUMERIC, z)",
        "CREATE TABLE c(k INT, v TEXT, w)",
        "CREATE INDEX ai ON a(i)",
        "CREATE INDEX at ON a(t)",
        "CREATE INDEX bt ON b(t)",
        "CREATE INDEX bn ON b(n)",
        "CREATE INDEX ck ON c(k)",
        "CREATE INDEX cv ON c(v COLLATE NOCASE)",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    for k in 1..60 {
        let sql = format!(
            "INSERT INTO a VALUES({k},{},{},{},{},{})",
            r.pick(),
            r.pick(),
            r.pick(),
            r.pick(),
            r.pick()
        );
        out.push(sql);
    }
    for k in 1..50 {
        let sql = format!(
            "INSERT INTO b VALUES({k},{},{},{},{})",
            r.pick(),
            r.pick(),
            r.pick(),
            r.pick()
        );
        out.push(sql);
    }
    for _ in 1..45 {
        let sql = format!(
            "INSERT INTO c VALUES({},{},{})",
            r.pick(),
            r.pick(),
            r.pick()
        );
        out.push(sql);
    }
    out
}

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// Render a value the way the `sqlite3` CLI prints it in `-ascii -escape off`
/// mode (blobs as their raw bytes).
fn render(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Text(s) => String::from(s.as_str()),
        Value::Real(r) => graphitesql::func::ops::format_real(*r),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

/// Graphite's rows for `sql`, or `Err(())` if it errors.
fn graphite_rows(c: &Connection, sql: &str) -> Result<Vec<Vec<String>>, ()> {
    c.query(sql)
        .map(|r| {
            r.rows
                .iter()
                .map(|row| row.iter().map(render).collect())
                .collect()
        })
        .map_err(|_| ())
}

/// The `sqlite3` CLI's rows for `sql` over the database at `db`, or `Err(())`.
fn sqlite3_rows(db: &str, sql: &str) -> Result<Vec<Vec<String>>, ()> {
    let out = Command::new("sqlite3")
        .arg("-ascii")
        .arg("-escape")
        .arg("off")
        .arg(db)
        .arg(format!("{sql};"))
        .output()
        .unwrap();
    if !out.status.success() || !out.stderr.is_empty() {
        return Err(());
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    Ok(text
        .strip_suffix('\u{1e}')
        .unwrap_or(&text)
        .split('\u{1e}')
        .map(|r| r.split('\u{1f}').map(|f| f.to_string()).collect())
        .collect())
}

fn queries() -> Vec<String> {
    let acols = ["a.id", "a.i", "a.t", "a.r", "a.n", "a.rt"];
    let bcols = ["b.id", "b.i", "b.t", "b.n", "b.z"];
    let ccols = ["c.k", "c.v", "c.w"];
    let mut q = Vec::new();
    for ac in acols {
        for bc in bcols {
            q.push(format!("SELECT a.id, b.id FROM a JOIN b ON {ac}={bc}"));
            q.push(format!(
                "SELECT a.id, b.id FROM a, b WHERE {bc}={ac} AND a.id<40"
            ));
            q.push(format!("SELECT a.id, b.id FROM a LEFT JOIN b ON {bc}={ac}"));
        }
        for cc in ccols {
            q.push(format!(
                "SELECT a.id, b.id, c.rowid FROM a JOIN b ON b.i={ac} JOIN c ON {cc}=b.t"
            ));
            q.push(format!(
                "SELECT a.id, (SELECT count(*) FROM c WHERE {cc}={ac}) FROM a"
            ));
            q.push(format!(
                "SELECT a.id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.i={ac})"
            ));
        }
        q.push(format!(
            "SELECT {ac}, count(*), group_concat(a.id) FROM a GROUP BY {ac}"
        ));
        q.push(format!("SELECT DISTINCT {ac} FROM a"));
        q.push(format!("SELECT count(DISTINCT {ac}) FROM a"));
        q.push(format!(
            "SELECT a.id FROM a WHERE {ac} IN (1,'5',5.0,'abc','ABC ',x'05',NULL,2.5,'10',100,-0.0)"
        ));
        q.push(format!(
            "SELECT a.id, {ac} NOT IN (1,'5',5.0,'abc','ABC ',x'05',2.5,'10',100,-0.0) FROM a"
        ));
        for w in [
            format!("ORDER BY {ac}"),
            format!("PARTITION BY {ac}"),
            format!("ORDER BY {ac} ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW"),
            format!("ORDER BY {ac} ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING"),
        ] {
            q.push(format!(
                "SELECT a.id, row_number() OVER w, rank() OVER w, dense_rank() OVER w, \
                 percent_rank() OVER w, cume_dist() OVER w, count({ac}) OVER w, \
                 sum(a.i) OVER w, total(a.r) OVER w, avg(a.n) OVER w, \
                 min({ac}) OVER w, max({ac}) OVER w FROM a WINDOW w AS ({w}) ORDER BY a.id"
            ));
        }
    }
    for (tbl, cols) in [("a", &acols[..]), ("b", &bcols[..]), ("c", &ccols[..])] {
        for col in cols {
            for v in ["5", "'5'", "'abc'", "2.5", "NULL", "9007199254740993"] {
                q.push(format!(
                    "SELECT {tbl}.rowid, * FROM {tbl} WHERE {col} = {v}"
                ));
                q.push(format!("SELECT {tbl}.rowid FROM {tbl} WHERE {col} IS {v}"));
                q.push(format!(
                    "SELECT count(*) FROM {tbl} WHERE {col} = {v} OR {tbl}.rowid = 3"
                ));
            }
            q.push(format!(
                "SELECT {col}, {tbl}.rowid FROM {tbl} WHERE {col} IN ('ABC', 5, '10', x'05')"
            ));
        }
    }
    for v in ["1.5", "'7'", "3", "-1", "NULL"] {
        q.push(format!("SELECT id FROM a WHERE id > {v} AND id < 20"));
        q.push(format!("SELECT id FROM a WHERE id <= {v}"));
    }
    q
}

#[test]
fn seek_corpus_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let setup = setup_sql();
    let mut c = Connection::open_memory().unwrap();
    for s in &setup {
        c.execute(s).unwrap();
    }
    let dir = std::env::temp_dir();
    let db = dir.join(format!("gsql-seek-equiv-{}.db", std::process::id()));
    let db = db.to_string_lossy().into_owned();
    let _ = std::fs::remove_file(&db);
    let st = Command::new("sqlite3")
        .arg(&db)
        .arg(setup.join(";\n"))
        .status()
        .unwrap();
    assert!(st.success(), "sqlite3 setup failed");

    let mut bad = Vec::new();
    for sql in &queries() {
        let mut want = sqlite3_rows(&db, sql);
        let mut got = graphite_rows(&c, sql);
        // Without an ORDER BY the row order is unspecified: compare multisets.
        if !sql.contains("ORDER BY a.id") && !sql.ends_with("ORDER BY 1") {
            if let Ok(rows) = want.as_mut() {
                rows.sort();
            }
            if let Ok(rows) = got.as_mut() {
                rows.sort();
            }
        }
        if got != want {
            bad.push(format!("{sql}\n  graphite: {got:?}\n  sqlite3:  {want:?}"));
        }
    }
    let _ = std::fs::remove_file(&db);
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Results pinned to sqlite3 for the affinity/collation corner cases of an
/// equality seek: NUMERIC vs TEXT operands, a NOCASE column, and IN with NULL.
#[test]
fn seek_results_match_sqlite() {
    let mut c = Connection::open_memory().unwrap();
    for s in [
        "CREATE TABLE p(id INTEGER PRIMARY KEY, x INT, s TEXT COLLATE NOCASE)",
        "CREATE TABLE q(id INTEGER PRIMARY KEY, y TEXT, u)",
        "CREATE INDEX qy ON q(y)",
        "INSERT INTO p VALUES(1,5,'abc'),(2,'5',NULL),(3,2.5,'ABC'),(4,NULL,'x')",
        "INSERT INTO q VALUES(1,'5','ABC'),(2,'5.0',5),(3,'abc',NULL),(4,'2.5','abc'),(5,NULL,'5')",
    ] {
        c.execute(s).unwrap();
    }
    let ints = |c: &Connection, sql: &str| -> Vec<Vec<i64>> {
        c.query(sql)
            .unwrap()
            .rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|v| match v {
                        Value::Integer(i) => *i,
                        Value::Null => -1,
                        other => panic!("unexpected {other:?}"),
                    })
                    .collect()
            })
            .collect()
    };
    // INT column vs TEXT column: the TEXT side gets numeric affinity.
    assert_eq!(
        ints(
            &c,
            "SELECT p.id, q.id FROM p JOIN q ON p.x=q.y ORDER BY 1,2"
        ),
        [[1, 1], [1, 2], [2, 1], [2, 2], [3, 4]]
    );
    // NOCASE (left operand) collation governs the comparison.
    assert_eq!(
        ints(
            &c,
            "SELECT p.id, q.id FROM p JOIN q ON p.s=q.y ORDER BY 1,2"
        ),
        [[1, 3], [3, 3]]
    );
    // The left column's (default BINARY) collation wins over the right's NOCASE.
    assert_eq!(
        ints(
            &c,
            "SELECT q.id, p.id FROM q JOIN p ON q.u=p.s ORDER BY 1,2"
        ),
        [[1, 3], [4, 1]]
    );
    assert_eq!(
        ints(
            &c,
            "SELECT q.id, q.y IN ('5','abc','x','y','z','w','v','u',NULL) FROM q ORDER BY 1"
        ),
        [[1, 1], [2, -1], [3, 1], [4, -1], [5, -1]]
    );
    // `IS` / `IS NOT` compare under the column's NOCASE collation, like `=`.
    assert_eq!(
        ints(&c, "SELECT id, s IS 'Abc', s IS NOT 'ABC' FROM p"),
        [[1, 1, 0], [2, 0, 1], [3, 1, 0], [4, 0, 1]]
    );
    assert_eq!(
        ints(
            &c,
            "SELECT p.id, (SELECT count(*) FROM q WHERE q.y=p.x) FROM p ORDER BY 1"
        ),
        [[1, 2], [2, 2], [3, 1], [4, 0]]
    );
}
