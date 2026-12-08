//! The read-path speedups (VDBE equality seeks for joins, keyed IN / DISTINCT /
//! GROUP BY / window-partition lookups, incremental window frames, seek-narrowed
//! single-table scans, correlated-subquery seeks) must not change any result.
//! Every query here runs on the VDBE and on the tree-walker over mixed-affinity,
//! mixed-collation data (numbers vs numeric text, NOCASE/RTRIM text, blobs,
//! NULLs, -0.0, 2^53 neighbours), and the two outputs — order included — must be
//! identical. A few results are also pinned to sqlite3's output.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};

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

fn setup() -> Connection {
    let mut c = Connection::open_memory().unwrap();
    for s in [
        "CREATE TABLE a(id INTEGER PRIMARY KEY, i INT, t TEXT COLLATE NOCASE, r REAL, n, rt TEXT COLLATE RTRIM)",
        "CREATE TABLE b(id INTEGER PRIMARY KEY, i INT, t TEXT, n NUMERIC, z)",
        "CREATE TABLE c(k INT, v TEXT, w)",
        "CREATE INDEX ai ON a(i)",
        "CREATE INDEX at ON a(t)",
        "CREATE INDEX bt ON b(t)",
        "CREATE INDEX bn ON b(n)",
        "CREATE INDEX ck ON c(k)",
        "CREATE INDEX cv ON c(v COLLATE NOCASE)",
    ] {
        c.execute(s).unwrap();
    }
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
        c.execute(&sql).unwrap();
    }
    for k in 1..50 {
        let sql = format!(
            "INSERT INTO b VALUES({k},{},{},{},{})",
            r.pick(),
            r.pick(),
            r.pick(),
            r.pick()
        );
        c.execute(&sql).unwrap();
    }
    for _ in 1..45 {
        let sql = format!(
            "INSERT INTO c VALUES({},{},{})",
            r.pick(),
            r.pick(),
            r.pick()
        );
        c.execute(&sql).unwrap();
    }
    c
}

fn run(c: &mut Connection, vdbe: bool, sql: &str) -> Result<Vec<Vec<Value>>, String> {
    c.set_use_vdbe(vdbe);
    c.query(sql).map(|r| r.rows).map_err(|e| e.to_string())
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
fn vdbe_and_tree_walker_agree_on_the_seek_corpus() {
    let mut c = setup();
    let mut bad = Vec::new();
    let qs = queries();
    for sql in &qs {
        let v = run(&mut c, true, sql);
        let t = run(&mut c, false, sql);
        if v != t {
            bad.push(format!("{sql}\n  vdbe: {v:?}\n  tree: {t:?}"));
        }
    }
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
