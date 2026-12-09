//! Roadmap D2b-2: a single bare-term `MATCH` is answered from the FTS5 segment
//! index (term → doclist via `decode_term`) instead of scanning + tokenizing
//! every `_content` document. This is a performance/scale change, not a semantics
//! change, so the rows it returns must be byte-identical to the old document
//! scan. These tests assert that graphite's bare-term `MATCH` returns exactly
//! what stock `sqlite3`'s own `MATCH` returns for the same data, in two
//! directions:
//!
//!  * graphite WRITES the table, then both graphite and sqlite3 run `MATCH`
//!    against the same file (graphite's index-routed read vs sqlite's reader);
//!  * sqlite3 WRITES the table (its own index), then graphite reads it and runs
//!    the same bare-term `MATCH` (graphite decodes sqlite's leaves).
//!
//! Both single-leaf (default `pgsz`) and multi-leaf (forced small `pgsz`) indexes
//! are covered, with single-occurrence, multi-doc, repeated-in-one-doc, and
//! absent terms.

#![cfg(feature = "std")]
#![cfg(feature = "fts5")]

use graphitesql::{Connection, Value};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

fn tmp_path() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!("gsql-d2b2-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let p = dir.join(format!("idx-{}.db", SEQ.fetch_add(1, Ordering::Relaxed)));
    let p = p.to_string_lossy().into_owned();
    let _ = std::fs::remove_file(&p);
    p
}

fn have_sqlite() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// graphite's `SELECT rowid FROM t WHERE t MATCH '<term>' ORDER BY rowid`, as a
/// sorted `,`-joined string of rowids.
fn graphite_match(c: &Connection, term: &str) -> String {
    let sql = format!("SELECT rowid FROM t WHERE t MATCH '{term}' ORDER BY rowid");
    let mut v: Vec<i64> = c
        .query(&sql)
        .unwrap()
        .rows
        .into_iter()
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            ref other => panic!("non-integer rowid: {other:?}"),
        })
        .collect();
    v.sort_unstable();
    v.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// sqlite3's MATCH over the same file, sorted `,`-joined rowids.
fn sqlite_match(path: &str, term: &str) -> String {
    let q = format!("SELECT rowid FROM t WHERE t MATCH '{term}' ORDER BY rowid;");
    let o = Command::new("sqlite3").arg(path).arg(&q).output().unwrap();
    assert!(
        o.status.success(),
        "sqlite3 failed for {q:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let mut v: Vec<i64> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.parse().unwrap())
        .collect();
    v.sort_unstable();
    v.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// sqlite3 helper: run a statement, asserting success.
fn sqlite_exec(path: &str, sql: &str) {
    let o = Command::new("sqlite3").arg(path).arg(sql).output().unwrap();
    assert!(
        o.status.success(),
        "sqlite3 failed for {sql:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

/// The corpus: enough documents that a small `pgsz` produces a multi-leaf index.
/// Each tuple is `(rowid, body)`. "fox" appears once in some docs, several times
/// in one, and in many docs; "zebra" never appears.
const DOCS: &[(i64, &str)] = &[
    (1, "the quick brown fox jumps"),
    (2, "a lazy dog sleeps soundly"),
    (3, "fox fox fox in the henhouse"),
    (4, "nothing relevant in this line"),
    (5, "another fox runs across the field"),
    (6, "the dog chases the fox again"),
    (7, "quick thinking saves the day"),
    (8, "brown bears and brown foxes differ"),
    (9, "the fox is quick and clever"),
    (10, "no animals mentioned at all here"),
];

/// Bare terms exercised: single-occurrence, multi-doc, repeated-in-one-doc, an
/// absent term, and a term in exactly one document.
const TERMS: &[&str] = &["fox", "quick", "dog", "brown", "henhouse", "zebra"];

/// Create the fts5 table + DOCS in graphite at `pgsz` (0 ⇒ default page size).
fn build_graphite(path: &str) {
    let mut c = Connection::create(path).unwrap();
    c.execute("CREATE VIRTUAL TABLE t USING fts5(body)")
        .unwrap();
    for (rowid, body) in DOCS {
        c.execute(&format!(
            "INSERT INTO t(rowid, body) VALUES({rowid}, '{body}')"
        ))
        .unwrap();
    }
}

#[test]
fn graphite_written_bare_term_match_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let path = tmp_path();
    build_graphite(&path);
    let c = Connection::open(&path).unwrap();
    for term in TERMS {
        let g = graphite_match(&c, term);
        let s = sqlite_match(&path, term);
        assert_eq!(g, s, "term {term:?}: graphite {g:?} != sqlite {s:?}");
    }
    // A table ALIAS in the FROM clause (`t AS x` / `x MATCH …`) is still
    // table-wide and index-routed; results must match sqlite.
    // (sqlite3 rejects `x MATCH` on an alias: "no such column: x"; only the
    // legacy engine accepts it.)
    for term in TERMS
        .iter()
        .filter(|_| std::env::var("GRAPHITESQL_VM").as_deref() == Ok("0"))
    {
        let sql = format!("SELECT rowid FROM t AS x WHERE x MATCH '{term}' ORDER BY rowid");
        let mut g: Vec<i64> = c
            .query(&sql)
            .unwrap()
            .rows
            .into_iter()
            .map(|r| match r[0] {
                Value::Integer(i) => i,
                ref o => panic!("non-integer rowid: {o:?}"),
            })
            .collect();
        g.sort_unstable();
        let g = g
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let s = sqlite_match(&path, term);
        assert_eq!(
            g, s,
            "aliased term {term:?}: graphite {g:?} != sqlite {s:?}"
        );
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sqlite_written_bare_term_match_read_by_graphite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let path = tmp_path();
    // sqlite builds the table and its own index (a possibly multi-leaf segment at
    // the default pgsz).
    sqlite_exec(&path, "CREATE VIRTUAL TABLE t USING fts5(body);");
    for (rowid, body) in DOCS {
        sqlite_exec(
            &path,
            &format!("INSERT INTO t(rowid, body) VALUES({rowid}, '{body}');"),
        );
    }
    let c = Connection::open(&path).unwrap();
    for term in TERMS {
        let g = graphite_match(&c, term);
        let s = sqlite_match(&path, term);
        assert_eq!(
            g, s,
            "sqlite-written, term {term:?}: graphite {g:?} != sqlite {s:?}"
        );
    }
    let _ = std::fs::remove_file(&path);
}

// ---------------------------------------------------------------------------
// Column-scoped single bare term (`tbl MATCH 'col : word'`) — D2b-2 extension.
// A word appears in different columns in different rows; `col MATCH 'word'` must
// return exactly the rows where the word is in THAT column, identical to sqlite3.
// ---------------------------------------------------------------------------

/// A two-column corpus where "fox"/"dog" appear in `title`, `body`, both, or
/// neither across rows, so a column filter genuinely partitions the doclist.
const MC_DOCS: &[(i64, &str, &str)] = &[
    (1, "the fox sleeps", "a lazy dog rests"),
    (2, "quiet night here", "a fox runs by"),
    (3, "fox and hound", "dog chases fox"),
    (4, "fox tracks found", "snow everywhere now"),
    (5, "nothing notable", "nothing here either"),
    (6, "dog day afternoon", "the fox returns home"),
    (7, "brown fox leaps", "brown dog barks loud"),
    (8, "henhouse raided", "by a sneaky fox tonight"),
    (9, "the dog and fox", "play in the yard now"),
    (10, "calm waters flow", "across the wide river"),
];

/// graphite's `SELECT rowid FROM t WHERE t MATCH 'col : term'`, sorted rowids.
fn graphite_col_match(c: &Connection, col: &str, term: &str) -> String {
    let sql = format!("SELECT rowid FROM t WHERE t MATCH '{col} : {term}' ORDER BY rowid");
    let mut v: Vec<i64> = c
        .query(&sql)
        .unwrap()
        .rows
        .into_iter()
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            ref other => panic!("non-integer rowid: {other:?}"),
        })
        .collect();
    v.sort_unstable();
    v.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// sqlite3's column-scoped MATCH over the same file, sorted rowids.
fn sqlite_col_match(path: &str, col: &str, term: &str) -> String {
    let q = format!("SELECT rowid FROM t WHERE t MATCH '{col} : {term}' ORDER BY rowid;");
    let o = Command::new("sqlite3").arg(path).arg(&q).output().unwrap();
    assert!(
        o.status.success(),
        "sqlite3 failed for {q:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let mut v: Vec<i64> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.parse().unwrap())
        .collect();
    v.sort_unstable();
    v.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

#[test]
fn graphite_written_column_scoped_match_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let path = tmp_path();
    let mut c = Connection::create(&path).unwrap();
    c.execute("CREATE VIRTUAL TABLE t USING fts5(title, body)")
        .unwrap();
    for (rowid, title, body) in MC_DOCS {
        c.execute(&format!(
            "INSERT INTO t(rowid, title, body) VALUES({rowid}, '{title}', '{body}')"
        ))
        .unwrap();
    }
    drop(c);
    let c = Connection::open(&path).unwrap();
    for col in ["title", "body"] {
        for term in ["fox", "dog", "brown", "henhouse", "zebra"] {
            let g = graphite_col_match(&c, col, term);
            let s = sqlite_col_match(&path, col, term);
            assert_eq!(g, s, "{col}:{term}: graphite {g:?} != sqlite {s:?}");
        }
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sqlite_written_column_scoped_match_read_by_graphite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    // Single-leaf (default pgsz) and multi-leaf (forced pgsz 64) sqlite-written
    // indexes, both read by graphite's column-scoped index route.
    for pgsz in [0u32, 64] {
        let path = tmp_path();
        if pgsz == 0 {
            sqlite_exec(&path, "CREATE VIRTUAL TABLE t USING fts5(title, body);");
        } else {
            sqlite_exec(
                &path,
                "CREATE VIRTUAL TABLE t USING fts5(title, body);\
                 INSERT INTO t(t, rank) VALUES('pgsz', 64);",
            );
        }
        for (rowid, title, body) in MC_DOCS {
            sqlite_exec(
                &path,
                &format!("INSERT INTO t(rowid, title, body) VALUES({rowid}, '{title}', '{body}');"),
            );
        }
        if pgsz != 0 {
            // Merge to a single segment graphite's reader serves, at pgsz 64.
            sqlite_exec(&path, "INSERT INTO t(t) VALUES('optimize');");
        }
        let c = Connection::open(&path).unwrap();
        for col in ["title", "body"] {
            for term in ["fox", "dog", "brown", "henhouse", "zebra"] {
                let g = graphite_col_match(&c, col, term);
                let s = sqlite_col_match(&path, col, term);
                assert_eq!(
                    g, s,
                    "pgsz {pgsz}, {col}:{term}: graphite {g:?} != sqlite {s:?}"
                );
            }
        }
        let _ = std::fs::remove_file(&path);
    }
}

#[test]
fn sqlite_written_multileaf_bare_term_match_read_by_graphite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let path = tmp_path();
    // Force a tiny page size so the single segment spans MANY leaves (term
    // pagination + doclist spanning) — exactly the decoder's multi-leaf path.
    sqlite_exec(
        &path,
        "CREATE VIRTUAL TABLE t USING fts5(body);\
         INSERT INTO t(t, rank) VALUES('pgsz', 64);",
    );
    // A larger corpus so 64-byte pages genuinely split.
    for i in 1..=60i64 {
        let body = if i % 3 == 0 {
            format!("fox number {i} runs fast")
        } else if i % 5 == 0 {
            format!("the lazy dog {i} sleeps")
        } else {
            format!("filler word{i:03} content here")
        };
        sqlite_exec(
            &path,
            &format!("INSERT INTO t(rowid, body) VALUES({i}, '{body}');"),
        );
    }
    // Optimize so sqlite merges into a single segment graphite's reader serves
    // (and rebuilds the byte layout at pgsz=64).
    sqlite_exec(&path, "INSERT INTO t(t) VALUES('optimize');");

    let c = Connection::open(&path).unwrap();
    for term in ["fox", "dog", "runs", "filler", "missing"] {
        let g = graphite_match(&c, term);
        let s = sqlite_match(&path, term);
        assert_eq!(
            g, s,
            "sqlite multileaf, term {term:?}: graphite {g:?} != sqlite {s:?}"
        );
    }
    let _ = std::fs::remove_file(&path);
}

// ---------------------------------------------------------------------------
// Two-term phrase (`tbl MATCH '"a b"'`) — D2b extension. A phrase matches a
// document iff its two tokens occur at ADJACENT positions in the same column.
// graphite now answers this from the segment index (intersect the two terms'
// doclists, keep docs with adjacent per-column positions). The routed rows must
// be byte-identical to stock sqlite3's MATCH on the same file.
// ---------------------------------------------------------------------------

/// A single-column corpus where "quick brown" appears adjacent in some rows, the
/// same words non-adjacent / reversed in others, and a repeated-word phrase
/// ("very very") and a never-adjacent pair exercise the edges.
const PH_DOCS: &[(i64, &str)] = &[
    (1, "the quick brown fox jumps"),         // quick brown adjacent
    (2, "a quick red brown hare runs"),       // quick … brown NOT adjacent
    (3, "brown then quick reversed order"),   // brown quick, not quick brown
    (4, "nothing relevant in this row"),      // neither word
    (5, "quick brown quick brown again"),     // adjacent twice
    (6, "only quick here no other color"),    // quick only
    (7, "only brown here no speed at all"),   // brown only
    (8, "very very enthusiastic about cats"), // "very very" adjacent
    (9, "very calm and very collected mind"), // "very … very" not adjacent
    (10, "the brown quick fox is back"),      // brown quick (reversed) again
];

/// graphite's `SELECT rowid FROM t WHERE t MATCH '"<a> <b>"'`, sorted rowids.
fn graphite_phrase(c: &Connection, a: &str, b: &str) -> String {
    let sql = format!("SELECT rowid FROM t WHERE t MATCH '\"{a} {b}\"' ORDER BY rowid");
    let mut v: Vec<i64> = c
        .query(&sql)
        .unwrap()
        .rows
        .into_iter()
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            ref other => panic!("non-integer rowid: {other:?}"),
        })
        .collect();
    v.sort_unstable();
    v.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// sqlite3's phrase MATCH over the same file, sorted rowids.
fn sqlite_phrase(path: &str, a: &str, b: &str) -> String {
    let q = format!("SELECT rowid FROM t WHERE t MATCH '\"{a} {b}\"' ORDER BY rowid;");
    let o = Command::new("sqlite3").arg(path).arg(&q).output().unwrap();
    assert!(
        o.status.success(),
        "sqlite3 failed for {q:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let mut v: Vec<i64> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.parse().unwrap())
        .collect();
    v.sort_unstable();
    v.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// The phrase pairs exercised: adjacent, reversed, repeated word, and a pair that
/// is never adjacent anywhere.
const PHRASES: &[(&str, &str)] = &[
    ("quick", "brown"),
    ("brown", "quick"),
    ("very", "very"),
    ("brown", "fox"),
    ("fox", "brown"),
    ("zebra", "stripes"), // neither word present
];

#[test]
fn graphite_written_two_term_phrase_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let path = tmp_path();
    let mut c = Connection::create(&path).unwrap();
    c.execute("CREATE VIRTUAL TABLE t USING fts5(body)")
        .unwrap();
    for (rowid, body) in PH_DOCS {
        c.execute(&format!(
            "INSERT INTO t(rowid, body) VALUES({rowid}, '{body}')"
        ))
        .unwrap();
    }
    drop(c);
    let c = Connection::open(&path).unwrap();
    for (a, b) in PHRASES {
        let g = graphite_phrase(&c, a, b);
        let s = sqlite_phrase(&path, a, b);
        assert_eq!(g, s, "phrase \"{a} {b}\": graphite {g:?} != sqlite {s:?}");
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sqlite_written_two_term_phrase_read_by_graphite_single_and_multi_leaf() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    // Single-leaf (default pgsz) and multi-leaf (forced pgsz 64, then optimized to
    // a single segment) sqlite-written indexes, both read by graphite's phrase route.
    for pgsz in [0u32, 64] {
        let path = tmp_path();
        if pgsz == 0 {
            sqlite_exec(&path, "CREATE VIRTUAL TABLE t USING fts5(body);");
        } else {
            sqlite_exec(
                &path,
                "CREATE VIRTUAL TABLE t USING fts5(body);\
                 INSERT INTO t(t, rank) VALUES('pgsz', 64);",
            );
        }
        // A larger corpus so 64-byte pages genuinely split the doclists.
        for i in 1..=60i64 {
            let body = match i % 4 {
                0 => format!("row {i} has quick brown adjacency here"),
                1 => format!("row {i} keeps quick apart from brown words"),
                2 => format!("row {i} only mentions brown not the speed"),
                _ => format!("filler word{i:03} unrelated tokens around"),
            };
            sqlite_exec(
                &path,
                &format!("INSERT INTO t(rowid, body) VALUES({i}, '{body}');"),
            );
        }
        if pgsz != 0 {
            sqlite_exec(&path, "INSERT INTO t(t) VALUES('optimize');");
        }
        let c = Connection::open(&path).unwrap();
        for (a, b) in [("quick", "brown"), ("brown", "quick"), ("quick", "apart")] {
            let g = graphite_phrase(&c, a, b);
            let s = sqlite_phrase(&path, a, b);
            assert_eq!(
                g, s,
                "pgsz {pgsz}, phrase \"{a} {b}\": graphite {g:?} != sqlite {s:?}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }
}

#[test]
fn column_scoped_two_term_phrase_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let path = tmp_path();
    // Two columns: "quick brown" is adjacent in title for some rows, in body for
    // others, split across columns in one (must NOT match a single-column phrase).
    let docs: &[(i64, &str, &str)] = &[
        (1, "the quick brown fox", "calm waters here"), // title
        (2, "plain title only", "a quick brown hare runs"), // body
        (3, "quick brown both ways", "quick brown twice"), // both
        (4, "quick alone in title", "brown alone in body"), // split → no match
        (5, "nothing notable now", "nothing here either"), // neither
    ];
    let mut c = Connection::create(&path).unwrap();
    c.execute("CREATE VIRTUAL TABLE t USING fts5(title, body)")
        .unwrap();
    for (rowid, title, body) in docs {
        c.execute(&format!(
            "INSERT INTO t(rowid, title, body) VALUES({rowid}, '{title}', '{body}')"
        ))
        .unwrap();
    }
    drop(c);
    let c = Connection::open(&path).unwrap();
    for col in ["title", "body"] {
        // graphite column-scoped phrase.
        let sql =
            format!("SELECT rowid FROM t WHERE t MATCH '{col} : \"quick brown\"' ORDER BY rowid");
        let mut g: Vec<i64> = c
            .query(&sql)
            .unwrap()
            .rows
            .into_iter()
            .map(|r| match r[0] {
                Value::Integer(i) => i,
                ref o => panic!("non-integer rowid: {o:?}"),
            })
            .collect();
        g.sort_unstable();
        let g = g
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        // sqlite column-scoped phrase.
        let q =
            format!("SELECT rowid FROM t WHERE t MATCH '{col} : \"quick brown\"' ORDER BY rowid;");
        let o = Command::new("sqlite3").arg(&path).arg(&q).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let mut sv: Vec<i64> = String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| l.parse().unwrap())
            .collect();
        sv.sort_unstable();
        let s = sv
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(
            g, s,
            "{col}:\"quick brown\": graphite {g:?} != sqlite {s:?}"
        );
    }
    let _ = std::fs::remove_file(&path);
}

// ---------------------------------------------------------------------------
// Two-operand bare-term boolean (`a AND b`, `a OR b`, `a NOT b`, implicit `a b`)
// — D2b extension. graphite now answers these from the segment index via a
// doclist set-op (intersection / union / difference) on the two terms' rowid
// lists. The routed rows must be byte-identical to stock sqlite3's MATCH on the
// same file, in both write directions and single- + multi-leaf indexes.
// ---------------------------------------------------------------------------

/// graphite's `SELECT rowid FROM t WHERE t MATCH '<expr>'`, sorted rowids.
fn graphite_match_expr(c: &Connection, expr: &str) -> String {
    let sql = format!("SELECT rowid FROM t WHERE t MATCH '{expr}' ORDER BY rowid");
    let mut v: Vec<i64> = c
        .query(&sql)
        .unwrap()
        .rows
        .into_iter()
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            ref other => panic!("non-integer rowid: {other:?}"),
        })
        .collect();
    v.sort_unstable();
    v.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// sqlite3's MATCH of an arbitrary expression over the same file, sorted rowids.
fn sqlite_match_expr(path: &str, expr: &str) -> String {
    let q = format!("SELECT rowid FROM t WHERE t MATCH '{expr}' ORDER BY rowid;");
    let o = Command::new("sqlite3").arg(path).arg(&q).output().unwrap();
    assert!(
        o.status.success(),
        "sqlite3 failed for {q:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let mut v: Vec<i64> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.parse().unwrap())
        .collect();
    v.sort_unstable();
    v.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// The boolean expressions exercised against the shared `DOCS` corpus: terms that
/// co-occur, that never co-occur, the implicit-AND form, an asymmetric `NOT` both
/// ways, and an absent operand on each side of each operator.
const BOOL_EXPRS: &[&str] = &[
    "fox AND quick", // co-occur in some rows
    "fox AND dog",   // co-occur in some rows
    "fox OR dog",
    "fox NOT dog",
    "dog NOT fox",
    "fox quick",         // implicit AND
    "brown dog",         // implicit AND, disjoint-ish
    "zebra AND fox",     // absent left → empty
    "fox AND zebra",     // absent right → empty
    "zebra OR fox",      // absent OR present
    "fox OR zebra",      // present OR absent
    "fox NOT zebra",     // difference with absent → all of fox
    "zebra NOT fox",     // empty minus present → empty
    "henhouse OR quick", // single-doc term OR a multi-doc term
];

#[test]
fn graphite_written_two_term_boolean_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let path = tmp_path();
    build_graphite(&path);
    let c = Connection::open(&path).unwrap();
    for expr in BOOL_EXPRS {
        let g = graphite_match_expr(&c, expr);
        let s = sqlite_match_expr(&path, expr);
        assert_eq!(g, s, "bool {expr:?}: graphite {g:?} != sqlite {s:?}");
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sqlite_written_two_term_boolean_read_by_graphite_single_and_multi_leaf() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    // Single-leaf (default pgsz) and multi-leaf (forced pgsz 64, then optimized to
    // a single segment) sqlite-written indexes, both read by graphite's boolean
    // set-op route over a larger corpus so 64-byte pages genuinely split.
    for pgsz in [0u32, 64] {
        let path = tmp_path();
        if pgsz == 0 {
            sqlite_exec(&path, "CREATE VIRTUAL TABLE t USING fts5(body);");
        } else {
            sqlite_exec(
                &path,
                "CREATE VIRTUAL TABLE t USING fts5(body);\
                 INSERT INTO t(t, rank) VALUES('pgsz', 64);",
            );
        }
        for i in 1..=60i64 {
            // Sprinkle "fox", "dog", and "quick" so each appears in an overlapping
            // but distinct set of rows, exercising real intersect/union/difference.
            let mut words = vec![format!("word{i:03}")];
            if i % 2 == 0 {
                words.push("fox".to_string());
            }
            if i % 3 == 0 {
                words.push("dog".to_string());
            }
            if i % 5 == 0 {
                words.push("quick".to_string());
            }
            let body = words.join(" ");
            sqlite_exec(
                &path,
                &format!("INSERT INTO t(rowid, body) VALUES({i}, '{body}');"),
            );
        }
        if pgsz != 0 {
            sqlite_exec(&path, "INSERT INTO t(t) VALUES('optimize');");
        }
        let c = Connection::open(&path).unwrap();
        for expr in [
            "fox AND dog",
            "fox OR dog",
            "fox NOT dog",
            "dog NOT fox",
            "fox quick",
            "quick OR dog",
            "fox NOT missing",
            "missing AND fox",
        ] {
            let g = graphite_match_expr(&c, expr);
            let s = sqlite_match_expr(&path, expr);
            assert_eq!(
                g, s,
                "pgsz {pgsz}, bool {expr:?}: graphite {g:?} != sqlite {s:?}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }
}

/// N-operand bare-term boolean TREES — `a AND b AND c`, `a OR b OR c`, mixed
/// AND/OR/NOT, parentheses, and an implicit-AND of three — are now index-routed via
/// a bottom-up doclist set-op over the parse tree (graphite's
/// `fts5_bare_term_bool_tree` → `lookup_bool_tree_rowids`). The routed rowid set
/// must be byte-identical to stock sqlite3, INCLUDING precedence: with no
/// parentheses FTS5 binds `NOT` > `AND` > `OR`, so `a OR b AND c` must equal
/// `a OR (b AND c)` (asserted explicitly), and a `NOT` anywhere in the tree must
/// match sqlite's asymmetric difference.
const BOOL_TREE_EXPRS: &[&str] = &[
    "fox AND quick AND dog",               // 3-way AND (left-assoc)
    "fox OR quick OR dog",                 // 3-way OR
    "fox quick dog",                       // implicit AND of three
    "fox OR quick AND dog",                // precedence: = fox OR (quick AND dog)
    "fox AND quick OR dog",                // precedence: = (fox AND quick) OR dog
    "(fox OR dog) AND quick",              // parens override precedence
    "(fox OR quick) NOT dog",              // a NOT applied to a parenthesized OR
    "fox AND quick NOT dog",               // NOT binds tighter: fox AND (quick NOT dog)
    "fox OR brown OR dog OR quick",        // 4-way OR
    "(brown OR henhouse) AND fox NOT dog", // deeper mixed tree
    "zebra OR fox AND quick",              // absent leaf in an OR/AND tree
    "fox NOT (dog OR brown)",              // NOT of a parenthesized OR
];

#[test]
fn graphite_written_boolean_tree_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let path = tmp_path();
    build_graphite(&path);
    let c = Connection::open(&path).unwrap();
    for expr in BOOL_TREE_EXPRS {
        let g = graphite_match_expr(&c, expr);
        let s = sqlite_match_expr(&path, expr);
        assert_eq!(g, s, "bool tree {expr:?}: graphite {g:?} != sqlite {s:?}");
    }
    // Precedence pinned: the unparenthesized form must equal the explicitly
    // parenthesized form FTS5's `AND > OR` (and `NOT > AND`) implies — both in
    // graphite and in sqlite.
    for (bare, parens) in [
        ("fox OR quick AND dog", "fox OR (quick AND dog)"),
        ("fox AND quick OR dog", "(fox AND quick) OR dog"),
        ("fox AND quick NOT dog", "fox AND (quick NOT dog)"),
    ] {
        let gb = graphite_match_expr(&c, bare);
        let gp = graphite_match_expr(&c, parens);
        let sb = sqlite_match_expr(&path, bare);
        assert_eq!(gb, gp, "graphite precedence {bare:?} != {parens:?}");
        assert_eq!(gb, sb, "graphite {bare:?} != sqlite {bare:?}");
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sqlite_written_boolean_tree_read_by_graphite_single_and_multi_leaf() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    // Single-leaf (default pgsz) and multi-leaf (forced pgsz 64, then optimized to a
    // single segment) sqlite-written indexes over a larger corpus so the boolean
    // tree route exercises real multi-leaf doclists.
    for pgsz in [0u32, 64] {
        let path = tmp_path();
        if pgsz == 0 {
            sqlite_exec(&path, "CREATE VIRTUAL TABLE t USING fts5(body);");
        } else {
            sqlite_exec(
                &path,
                "CREATE VIRTUAL TABLE t USING fts5(body);\
                 INSERT INTO t(t, rank) VALUES('pgsz', 64);",
            );
        }
        for i in 1..=60i64 {
            let mut words = vec![format!("word{i:03}")];
            if i % 2 == 0 {
                words.push("fox".to_string());
            }
            if i % 3 == 0 {
                words.push("dog".to_string());
            }
            if i % 5 == 0 {
                words.push("quick".to_string());
            }
            if i % 7 == 0 {
                words.push("brown".to_string());
            }
            sqlite_exec(
                &path,
                &format!(
                    "INSERT INTO t(rowid, body) VALUES({i}, '{}');",
                    words.join(" ")
                ),
            );
        }
        if pgsz != 0 {
            sqlite_exec(&path, "INSERT INTO t(t) VALUES('optimize');");
        }
        let c = Connection::open(&path).unwrap();
        for expr in [
            "fox AND dog AND quick",
            "fox OR dog OR quick",
            "fox dog brown",
            "fox OR dog AND quick",
            "(fox OR dog) AND quick",
            "(fox OR dog) NOT quick",
            "fox AND dog NOT brown",
            "fox NOT (dog OR quick)",
            "missing OR fox AND dog",
        ] {
            let g = graphite_match_expr(&c, expr);
            let s = sqlite_match_expr(&path, expr);
            assert_eq!(
                g, s,
                "pgsz {pgsz}, bool tree {expr:?}: graphite {g:?} != sqlite {s:?}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }
}

/// Shapes the boolean route must NOT take — a boolean tree with a NON-bare leaf
/// (a phrase, `tok*` prefix, `^` anchor, `col:` filter, or `NEAR`) anywhere falls
/// back to the document scan, which graphite already answers correctly. The set
/// must still equal sqlite3's.
#[test]
fn boolean_unsupported_shapes_still_match_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let path = tmp_path();
    build_graphite(&path);
    let c = Connection::open(&path).unwrap();
    for expr in [
        "fox* AND dog",             // prefix operand
        "fox NOT quic*",            // prefix operand on the right
        "fox AND quick AND dog*",   // 3 operands, one a prefix → scan
        "(fox OR dog) AND quic*",   // parenthesized, one a prefix → scan
        "\"quick brown\" OR dog",   // phrase operand → scan
        "fox AND \"the henhouse\"", // phrase operand → scan
    ] {
        let g = graphite_match_expr(&c, expr);
        let s = sqlite_match_expr(&path, expr);
        assert_eq!(
            g, s,
            "unsupported bool {expr:?}: graphite {g:?} != sqlite {s:?}"
        );
    }
    let _ = std::fs::remove_file(&path);
}

// ---------------------------------------------------------------------------
// Single bare PREFIX term (`tbl MATCH 'word*'`, and column-scoped `'col : word*'`)
// — D2b extension. A prefix matches a document iff some indexed term BEGINS with
// the prefix; graphite now answers this from the segment index by enumerating
// every leaf term with that prefix (terms are stored sorted) and unioning their
// doclists. The routed rows must be byte-identical to stock sqlite3's MATCH on the
// same file — single-leaf and multi-leaf, a prefix matching many terms across
// leaves, and a prefix matching none.
// ---------------------------------------------------------------------------

/// graphite's `SELECT rowid FROM t WHERE t MATCH '<prefix>*'`, sorted rowids.
fn graphite_prefix(c: &Connection, prefix: &str) -> String {
    let sql = format!("SELECT rowid FROM t WHERE t MATCH '{prefix}*' ORDER BY rowid");
    let mut v: Vec<i64> = c
        .query(&sql)
        .unwrap()
        .rows
        .into_iter()
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            ref other => panic!("non-integer rowid: {other:?}"),
        })
        .collect();
    v.sort_unstable();
    v.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// sqlite3's prefix MATCH over the same file, sorted rowids.
fn sqlite_prefix(path: &str, prefix: &str) -> String {
    let q = format!("SELECT rowid FROM t WHERE t MATCH '{prefix}*' ORDER BY rowid;");
    let o = Command::new("sqlite3").arg(path).arg(&q).output().unwrap();
    assert!(
        o.status.success(),
        "sqlite3 failed for {q:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let mut v: Vec<i64> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.parse().unwrap())
        .collect();
    v.sort_unstable();
    v.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// graphite's `SELECT rowid FROM t WHERE t MATCH 'col : <prefix>*'`, sorted rowids.
fn graphite_col_prefix(c: &Connection, col: &str, prefix: &str) -> String {
    let sql = format!("SELECT rowid FROM t WHERE t MATCH '{col} : {prefix}*' ORDER BY rowid");
    let mut v: Vec<i64> = c
        .query(&sql)
        .unwrap()
        .rows
        .into_iter()
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            ref other => panic!("non-integer rowid: {other:?}"),
        })
        .collect();
    v.sort_unstable();
    v.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// sqlite3's column-scoped prefix MATCH over the same file, sorted rowids.
fn sqlite_col_prefix(path: &str, col: &str, prefix: &str) -> String {
    let q = format!("SELECT rowid FROM t WHERE t MATCH '{col} : {prefix}*' ORDER BY rowid;");
    let o = Command::new("sqlite3").arg(path).arg(&q).output().unwrap();
    assert!(
        o.status.success(),
        "sqlite3 failed for {q:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let mut v: Vec<i64> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.parse().unwrap())
        .collect();
    v.sort_unstable();
    v.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Prefixes exercised over `DOCS`: matching many terms (`f*`, `b*`), a single term
/// (`henhouse*`, `quick*`), a prefix that is also a whole term (`fox*`), and a
/// prefix matching NOTHING (`zzz*`, `xq*`).
const PREFIXES: &[&str] = &[
    "f", "b", "qu", "fox", "quick", "henhouse", "the", "zzz", "xq",
];

#[test]
fn graphite_written_prefix_match_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let path = tmp_path();
    build_graphite(&path);
    let c = Connection::open(&path).unwrap();
    for prefix in PREFIXES {
        let g = graphite_prefix(&c, prefix);
        let s = sqlite_prefix(&path, prefix);
        assert_eq!(g, s, "prefix {prefix:?}*: graphite {g:?} != sqlite {s:?}");
    }
    // A FROM alias is still table-wide and index-routed.
    // (sqlite3 rejects `x MATCH` on an alias: "no such column: x"; only the
    // legacy engine accepts it.)
    for prefix in PREFIXES
        .iter()
        .filter(|_| std::env::var("GRAPHITESQL_VM").as_deref() == Ok("0"))
    {
        let sql = format!("SELECT rowid FROM t AS x WHERE x MATCH '{prefix}*' ORDER BY rowid");
        let mut g: Vec<i64> = c
            .query(&sql)
            .unwrap()
            .rows
            .into_iter()
            .map(|r| match r[0] {
                Value::Integer(i) => i,
                ref o => panic!("non-integer rowid: {o:?}"),
            })
            .collect();
        g.sort_unstable();
        let g = g
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let s = sqlite_prefix(&path, prefix);
        assert_eq!(g, s, "aliased prefix {prefix:?}*: {g:?} != {s:?}");
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sqlite_written_prefix_match_read_by_graphite_single_and_multi_leaf() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    // Single-leaf (default pgsz) and multi-leaf (forced pgsz 64) sqlite-written
    // indexes, both read by graphite's prefix index route.
    for pgsz in [0u32, 64] {
        let path = tmp_path();
        if pgsz == 0 {
            sqlite_exec(&path, "CREATE VIRTUAL TABLE t USING fts5(body);");
        } else {
            sqlite_exec(
                &path,
                "CREATE VIRTUAL TABLE t USING fts5(body);\
                 INSERT INTO t(t, rank) VALUES('pgsz', 64);",
            );
        }
        for (rowid, body) in DOCS {
            sqlite_exec(
                &path,
                &format!("INSERT INTO t(rowid, body) VALUES({rowid}, '{body}');"),
            );
        }
        if pgsz != 0 {
            sqlite_exec(&path, "INSERT INTO t(t) VALUES('optimize');");
        }
        let c = Connection::open(&path).unwrap();
        for prefix in PREFIXES {
            let g = graphite_prefix(&c, prefix);
            let s = sqlite_prefix(&path, prefix);
            assert_eq!(
                g, s,
                "sqlite pgsz {pgsz}, prefix {prefix:?}*: graphite {g:?} != sqlite {s:?}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }
}

#[test]
fn prefix_match_many_terms_across_leaves_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    // A larger corpus whose terms with a shared prefix (`word000`..`word059`) span
    // MANY leaves at pgsz 64, so the prefix route must enumerate matching terms
    // across leaf boundaries and union their doclists. sqlite writes the index.
    let path = tmp_path();
    sqlite_exec(
        &path,
        "CREATE VIRTUAL TABLE t USING fts5(body);\
         INSERT INTO t(t, rank) VALUES('pgsz', 64);",
    );
    for i in 1..=60i64 {
        // Every row has a `word{i}` token (all share the prefix `word`), plus some
        // shared tokens so prefixes like `wo`, `word0`, `word01` match subsets.
        let body = format!("word{i:03} alpha{i} shared filler content");
        sqlite_exec(
            &path,
            &format!("INSERT INTO t(rowid, body) VALUES({i}, '{body}');"),
        );
    }
    sqlite_exec(&path, "INSERT INTO t(t) VALUES('optimize');");
    let c = Connection::open(&path).unwrap();
    for prefix in [
        "word",   // every row
        "word0",  // word000..word099 → all 60
        "word01", // word010..word019 → rows 10..19
        "word05", // word050..word059 → rows 50..59
        "wo",     // every row (only `word*` tokens start with `wo`)
        "shared", // a token in every row
        "alpha1", // alpha1, alpha10..alpha19 (string prefix on the token)
        "zzz",    // none
    ] {
        let g = graphite_prefix(&c, prefix);
        let s = sqlite_prefix(&path, prefix);
        assert_eq!(
            g, s,
            "multi-leaf prefix {prefix:?}*: graphite {g:?} != sqlite {s:?}"
        );
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn column_scoped_prefix_match_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    // Single-leaf and multi-leaf, both write directions, over the two-column corpus
    // so a column filter genuinely partitions which prefix terms count.
    let col_prefixes = &["fo", "do", "bro", "hen", "fox", "zzz"];
    // graphite-written.
    {
        let path = tmp_path();
        let mut c = Connection::create(&path).unwrap();
        c.execute("CREATE VIRTUAL TABLE t USING fts5(title, body)")
            .unwrap();
        for (rowid, title, body) in MC_DOCS {
            c.execute(&format!(
                "INSERT INTO t(rowid, title, body) VALUES({rowid}, '{title}', '{body}')"
            ))
            .unwrap();
        }
        drop(c);
        let c = Connection::open(&path).unwrap();
        for col in ["title", "body"] {
            for prefix in col_prefixes {
                let g = graphite_col_prefix(&c, col, prefix);
                let s = sqlite_col_prefix(&path, col, prefix);
                assert_eq!(
                    g, s,
                    "graphite-written {col}:{prefix}*: graphite {g:?} != sqlite {s:?}"
                );
            }
        }
        let _ = std::fs::remove_file(&path);
    }
    // sqlite-written, single- and multi-leaf.
    for pgsz in [0u32, 64] {
        let path = tmp_path();
        if pgsz == 0 {
            sqlite_exec(&path, "CREATE VIRTUAL TABLE t USING fts5(title, body);");
        } else {
            sqlite_exec(
                &path,
                "CREATE VIRTUAL TABLE t USING fts5(title, body);\
                 INSERT INTO t(t, rank) VALUES('pgsz', 64);",
            );
        }
        for (rowid, title, body) in MC_DOCS {
            sqlite_exec(
                &path,
                &format!("INSERT INTO t(rowid, title, body) VALUES({rowid}, '{title}', '{body}');"),
            );
        }
        if pgsz != 0 {
            sqlite_exec(&path, "INSERT INTO t(t) VALUES('optimize');");
        }
        let c = Connection::open(&path).unwrap();
        for col in ["title", "body"] {
            for prefix in col_prefixes {
                let g = graphite_col_prefix(&c, col, prefix);
                let s = sqlite_col_prefix(&path, col, prefix);
                assert_eq!(
                    g, s,
                    "sqlite pgsz {pgsz} {col}:{prefix}*: graphite {g:?} != sqlite {s:?}"
                );
            }
        }
        let _ = std::fs::remove_file(&path);
    }
}

#[test]
fn porter_prefix_match_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    // Under `porter` the index stores STEMMED terms and sqlite stems the prefix
    // token too: `running*`→stem `run`, matches indexed `run`/`runner`; `connecti*`
    // →stem `connecti`, no indexed term. graphite's prefix route must stem the
    // query prefix identically (it routes through the same `fts5_porter_stem` the
    // scan uses), so the routed set equals sqlite's. Verified both write directions.
    const PDOCS: &[(i64, &str)] = &[
        (1, "running runner runs quickly"),
        (2, "jump jumped jumping high"),
        (3, "connection connecting connected"),
        (4, "cats running and resting"),
        (5, "nothing notable happens here"),
        (6, "runner up in the race"),
    ];
    let porter_prefixes = &[
        "run",        // stem run → run, runner
        "runn",       // stem runn → runner only
        "running",    // stem run → run, runner
        "connect",    // stem connect → connect
        "connecting", // stem connect → connect
        "connecti",   // stem connecti → none
        "jump",       // stem jump → jump
        "jumped",     // stem jump → jump
        "rest",       // stem rest → rest
        "zzz",        // none
    ];
    // graphite-written.
    {
        let path = tmp_path();
        let mut c = Connection::create(&path).unwrap();
        c.execute("CREATE VIRTUAL TABLE t USING fts5(body, tokenize='porter')")
            .unwrap();
        for (rowid, body) in PDOCS {
            c.execute(&format!(
                "INSERT INTO t(rowid, body) VALUES({rowid}, '{body}')"
            ))
            .unwrap();
        }
        drop(c);
        let c = Connection::open(&path).unwrap();
        for prefix in porter_prefixes {
            let g = graphite_prefix(&c, prefix);
            let s = sqlite_prefix(&path, prefix);
            assert_eq!(
                g, s,
                "graphite-written porter prefix {prefix:?}*: graphite {g:?} != sqlite {s:?}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }
    // sqlite-written.
    {
        let path = tmp_path();
        sqlite_exec(
            &path,
            "CREATE VIRTUAL TABLE t USING fts5(body, tokenize='porter');",
        );
        for (rowid, body) in PDOCS {
            sqlite_exec(
                &path,
                &format!("INSERT INTO t(rowid, body) VALUES({rowid}, '{body}');"),
            );
        }
        let c = Connection::open(&path).unwrap();
        for prefix in porter_prefixes {
            let g = graphite_prefix(&c, prefix);
            let s = sqlite_prefix(&path, prefix);
            assert_eq!(
                g, s,
                "sqlite-written porter prefix {prefix:?}*: graphite {g:?} != sqlite {s:?}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }
}

// ---------------------------------------------------------------------------
// Two-single-token bare-term NEAR (`NEAR(a b, n)`, and the default-distance
// `NEAR(a b)` = n=10) — D2b extension. graphite now answers this from the segment
// index: intersect the two terms' doclists, then keep documents whose per-column
// positions satisfy `|pa − pb| <= n + 1` in some column (the two-single-token
// reduction of SQLite's `max_end − min_start < n + total_len` rule, verified
// against sqlite3 3.50.4). The routed rows must be byte-identical to stock
// sqlite3's MATCH on the same file, in both write directions and single- +
// multi-leaf indexes, with the distance boundary pinned.

/// Docs where two terms sit at controlled gaps, plus split-column and
/// single-term cases. Token positions are 0-based within the (single) column.
const NEAR_DOCS: &[(i64, &str)] = &[
    (1, "alpha beta"),              // gap 1
    (2, "alpha x beta"),            // gap 2
    (3, "alpha x y beta"),          // gap 3
    (4, "alpha x y z beta"),        // gap 4
    (5, "alpha x y z w beta"),      // gap 5
    (6, "beta alpha"),              // gap 1, reversed order
    (7, "alpha but no second one"), // only alpha
    (8, "no first only beta here"), // only beta
    (9, "nothing relevant at all"), // neither
    (10, "alpha alpha beta beta"),  // alpha@0,1 beta@2,3 → closest gap 1
];

/// The distances to probe, including the boundary around each gap and the
/// default-distance form (rendered as `NEAR(alpha beta)`).
const NEAR_QUERIES: &[&str] = &[
    "NEAR(alpha beta, 0)",
    "NEAR(alpha beta, 1)",
    "NEAR(alpha beta, 2)",
    "NEAR(alpha beta, 3)",
    "NEAR(alpha beta, 4)",
    "NEAR(alpha beta, 5)",
    "NEAR(beta alpha, 1)", // symmetry: same set as NEAR(alpha beta, 1)
    "NEAR(alpha beta)",    // default distance n=10
    "NEAR(alpha zzz, 3)",  // a term absent → empty
];

#[test]
fn graphite_written_two_term_near_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let path = tmp_path();
    let mut c = Connection::create(&path).unwrap();
    c.execute("CREATE VIRTUAL TABLE t USING fts5(body)")
        .unwrap();
    for (rowid, body) in NEAR_DOCS {
        c.execute(&format!(
            "INSERT INTO t(rowid, body) VALUES({rowid}, '{body}')"
        ))
        .unwrap();
    }
    drop(c);
    let c = Connection::open(&path).unwrap();
    for q in NEAR_QUERIES {
        let g = graphite_match(&c, q);
        let s = sqlite_match(&path, q);
        assert_eq!(g, s, "{q}: graphite {g:?} != sqlite {s:?}");
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sqlite_written_two_term_near_read_by_graphite_single_and_multi_leaf() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    // Single-leaf (default pgsz) and multi-leaf (forced pgsz 64, then optimized to
    // a single segment) sqlite-written indexes, both read by graphite's NEAR route.
    for pgsz in [0u32, 64] {
        let path = tmp_path();
        if pgsz == 0 {
            sqlite_exec(&path, "CREATE VIRTUAL TABLE t USING fts5(body);");
        } else {
            sqlite_exec(
                &path,
                "CREATE VIRTUAL TABLE t USING fts5(body);\
                 INSERT INTO t(t, rank) VALUES('pgsz', 64);",
            );
        }
        // A larger corpus so 64-byte pages genuinely split the doclists, with the
        // alpha/beta pair at varied gaps across many rows.
        for i in 1..=60i64 {
            let gap = (i % 6) as usize; // 0..=5 fillers between the pair
            let mid = std::iter::repeat_n("mid", gap)
                .collect::<Vec<_>>()
                .join(" ");
            let body = if i % 7 == 0 {
                format!("row {i} alpha but no second term word{i:03}")
            } else {
                format!("row {i} alpha {mid} beta tail word{i:03}")
            };
            sqlite_exec(
                &path,
                &format!("INSERT INTO t(rowid, body) VALUES({i}, '{body}');"),
            );
        }
        if pgsz != 0 {
            sqlite_exec(&path, "INSERT INTO t(t) VALUES('optimize');");
        }
        let c = Connection::open(&path).unwrap();
        for q in NEAR_QUERIES {
            let g = graphite_match(&c, q);
            let s = sqlite_match(&path, q);
            assert_eq!(g, s, "pgsz {pgsz}, {q}: graphite {g:?} != sqlite {s:?}");
        }
        let _ = std::fs::remove_file(&path);
    }
}

#[test]
fn two_term_near_multi_column_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    // Two columns: the pair must be close WITHIN one column. Row 4 splits the pair
    // across columns (never a NEAR match); the table-wide NEAR considers each column
    // independently, exactly as sqlite does.
    let docs: &[(i64, &str, &str)] = &[
        (1, "alpha beta here", "calm waters"),           // title gap 1
        (2, "alpha x x beta there", "nothing notable"),  // title gap 3
        (3, "plain title text", "alpha beta in body"),   // body gap 1
        (4, "alpha only in title", "beta only in body"), // split across columns
        (5, "nothing here", "nothing there either"),     // neither
    ];
    let path = tmp_path();
    let mut c = Connection::create(&path).unwrap();
    c.execute("CREATE VIRTUAL TABLE t USING fts5(title, body)")
        .unwrap();
    for (rowid, title, body) in docs {
        c.execute(&format!(
            "INSERT INTO t(rowid, title, body) VALUES({rowid}, '{title}', '{body}')"
        ))
        .unwrap();
    }
    drop(c);
    let c = Connection::open(&path).unwrap();
    for q in [
        "NEAR(alpha beta, 0)",
        "NEAR(alpha beta, 2)",
        "NEAR(alpha beta)",
    ] {
        let g = graphite_match(&c, q);
        let s = sqlite_match(&path, q);
        assert_eq!(g, s, "{q}: graphite {g:?} != sqlite {s:?}");
    }
    let _ = std::fs::remove_file(&path);
}

// ---------------------------------------------------------------------------
// K-term phrase (`tbl MATCH '"a b c"'`, K >= 2) — D2b extension. A phrase
// matches a document iff its K tokens occur at CONSECUTIVE positions in the same
// column (`terms[i]` at position `p + i`). graphite answers this from the segment
// index (intersect every term's doclist, keep docs with a consecutive per-column
// run). The routed rows must be byte-identical to stock sqlite3's MATCH on the
// same file — table-wide and column-scoped, single- and multi-leaf, including
// 3-/4-word phrases, non-consecutive / out-of-order words, repeated-word phrases
// ("a a", "a a a"), and a phrase that spans a column boundary (must NOT match).
// ---------------------------------------------------------------------------

/// A single-column corpus exercising the K-term phrase edges: an exact 3- and
/// 4-word consecutive run, the same words non-consecutive, the same words out of
/// order, and repeated-word runs of length 2 and 3.
const KPH_DOCS: &[(i64, &str)] = &[
    (1, "the quick brown fox jumps high"), // "quick brown fox" + "brown fox jumps"
    (2, "a quick brown fox jumps over walls"), // "quick brown fox jumps" (4-word)
    (3, "quick brown then fox much later here"), // words present, NOT consecutive
    (4, "fox brown quick reversed all around"), // reversed order
    (5, "nothing relevant whatsoever in this"), // none of the words
    (6, "brown fox without the leading speed"), // "brown fox" but no "quick brown fox"
    (7, "na na na batman returns again now"), // "na na" and "na na na"
    (8, "na pause na pause na not consecutive"), // na present but never consecutive
    (9, "quick brown fox quick brown fox twice"), // two disjoint 3-word runs
    (10, "ba ba black sheep have you wool"), // "ba ba" consecutive
];

/// The K-term phrases exercised against `KPH_DOCS` (each rendered as `"<words>"`).
const KPHRASES: &[&str] = &[
    "quick brown fox",       // 3-word: rows 1,2,9
    "quick brown fox jumps", // 4-word: row 2
    "brown fox jumps",       // 3-word: row 1
    "quick brown then",      // 3-word straddling a non-phrase word: row 3
    "fox brown quick",       // reversed order: row 4
    "na na",                 // repeated word, K=2: rows 7
    "na na na",              // repeated word, K=3: row 7
    "ba ba",                 // repeated word, K=2: row 10
    "quick brown elephant",  // last word absent → empty
    "alpha beta gamma",      // all absent → empty
];

#[test]
fn graphite_written_k_term_phrase_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let path = tmp_path();
    let mut c = Connection::create(&path).unwrap();
    c.execute("CREATE VIRTUAL TABLE t USING fts5(body)")
        .unwrap();
    for (rowid, body) in KPH_DOCS {
        c.execute(&format!(
            "INSERT INTO t(rowid, body) VALUES({rowid}, '{body}')"
        ))
        .unwrap();
    }
    drop(c);
    let c = Connection::open(&path).unwrap();
    for words in KPHRASES {
        let expr = format!("\"{words}\"");
        let g = graphite_match_expr(&c, &expr);
        let s = sqlite_match_expr(&path, &expr);
        assert_eq!(g, s, "phrase {expr:?}: graphite {g:?} != sqlite {s:?}");
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sqlite_written_k_term_phrase_read_by_graphite_single_and_multi_leaf() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    // Single-leaf (default pgsz) and multi-leaf (forced pgsz 64, then optimized to
    // a single segment) sqlite-written indexes, both read by graphite's K-term route.
    for pgsz in [0u32, 64] {
        let path = tmp_path();
        if pgsz == 0 {
            sqlite_exec(&path, "CREATE VIRTUAL TABLE t USING fts5(body);");
        } else {
            sqlite_exec(
                &path,
                "CREATE VIRTUAL TABLE t USING fts5(body);\
                 INSERT INTO t(t, rank) VALUES('pgsz', 64);",
            );
        }
        // A larger corpus so 64-byte pages genuinely split the doclists.
        for i in 1..=60i64 {
            let body = match i % 5 {
                0 => format!("row {i} the quick brown fox jumps far"),
                1 => format!("row {i} a quick brown then a fox later"),
                2 => format!("row {i} brown fox with no leading speed"),
                3 => format!("row {i} na na na repeated tokens here"),
                _ => format!("row {i} filler word{i:03} unrelated chatter"),
            };
            sqlite_exec(
                &path,
                &format!("INSERT INTO t(rowid, body) VALUES({i}, '{body}');"),
            );
        }
        if pgsz != 0 {
            sqlite_exec(&path, "INSERT INTO t(t) VALUES('optimize');");
        }
        let c = Connection::open(&path).unwrap();
        for words in [
            "quick brown fox",
            "quick brown fox jumps",
            "brown fox with",
            "na na na",
            "na na",
            "quick brown then",
        ] {
            let expr = format!("\"{words}\"");
            let g = graphite_match_expr(&c, &expr);
            let s = sqlite_match_expr(&path, &expr);
            assert_eq!(
                g, s,
                "pgsz {pgsz}, phrase {expr:?}: graphite {g:?} != sqlite {s:?}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }
}

#[test]
fn k_term_phrase_column_boundary_and_scope_equals_sqlite() {
    if !have_sqlite() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let path = tmp_path();
    // Two columns. A K-term phrase must be consecutive WITHIN one column; a run
    // that straddles the column boundary must NOT match.
    let docs: &[(i64, &str, &str)] = &[
        (1, "the quick brown fox", "calm steady waters here"), // title has "quick brown fox"
        (2, "plain title only here", "a quick brown fox runs"), // body has it
        (3, "quick brown fox both", "quick brown fox again now"), // both columns
        (4, "alpha beta gamma here", "delta epsilon zeta now"), // disjoint words
        (5, "ends with quick brown", "fox starts the body text"), // SPLIT across cols → no match
        (6, "na na na in title", "plain body without it now"), // repeated-word in title
    ];
    let mut c = Connection::create(&path).unwrap();
    c.execute("CREATE VIRTUAL TABLE t USING fts5(title, body)")
        .unwrap();
    for (rowid, title, body) in docs {
        c.execute(&format!(
            "INSERT INTO t(rowid, title, body) VALUES({rowid}, '{title}', '{body}')"
        ))
        .unwrap();
    }
    drop(c);
    let c = Connection::open(&path).unwrap();
    // Table-wide (must NOT match the column-split row 5), and column-scoped both ways.
    let exprs = [
        "\"quick brown fox\"".to_string(),
        "\"na na na\"".to_string(),
        "title : \"quick brown fox\"".to_string(),
        "body : \"quick brown fox\"".to_string(),
        "title : \"na na na\"".to_string(),
        "body : \"na na na\"".to_string(),
    ];
    for expr in exprs {
        let g = graphite_match_expr(&c, &expr);
        let s = sqlite_match_expr(&path, &expr);
        assert_eq!(g, s, "{expr}: graphite {g:?} != sqlite {s:?}");
    }
    let _ = std::fs::remove_file(&path);
}
