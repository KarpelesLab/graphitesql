//! Unit tests of the index port: `Fts5Index` is driven with [`MemIo`]
//! exactly as fts5_storage.c drives it, and the resulting `%_data` /
//! `%_idx` contents are compared byte for byte with what the `sqlite3`
//! CLI (3.55, on `PATH`) writes for the same statements. Query iterators
//! are checked against the expected rowids / positions computed from the
//! documents.

use super::*;
use crate::value::Value;
use crate::vtab::vm_fts5::buffer::Fts5PoslistReader;
use crate::vtab::vm_fts5::config::{FTS5_DETAIL_COLUMNS, FTS5_DETAIL_FULL};
use crate::vtab::vm_fts5::io::MemIo;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::ToString;
use alloc::vec;

/// One statement of a test script.
#[derive(Debug, Clone)]
enum Op {
    /// `INSERT INTO t(rowid, c0, c1, ...) VALUES(...)`.
    Insert(i64, Vec<String>),
    /// `DELETE FROM t WHERE rowid=?`.
    Delete(i64),
    /// `INSERT INTO t(t) VALUES('optimize')`.
    Optimize,
    /// `INSERT INTO t(t, rank) VALUES('merge', n)`.
    Merge(i32),
    /// `INSERT INTO t(t, rank) VALUES(key, value)` (an integer option).
    Config(&'static str, i32),
}

/// The model of the table: rowid → (columns, origin).
type Docs = BTreeMap<i64, (Vec<String>, i64)>;

/// A table under test: the index, its configuration and the shadow tables.
struct Table {
    cfg: Fts5Config,
    idx: Fts5Index,
    io: MemIo,
    docs: Docs,
    n_total_row: i64,
    a_total: Vec<i64>,
    totals_valid: bool,
}

fn tokens(s: &str) -> Vec<&str> {
    s.split_whitespace().collect()
}

impl Table {
    fn new(args: &[&str]) -> Table {
        let cfg = Fts5Config::for_test("t", args);
        let mut io = MemIo::default();
        io.config.insert(String::from("version"), Value::Integer(4));
        let mut idx = Fts5Index::new(&cfg);
        idx.create(&cfg, &mut io).unwrap();
        let n = cfg.n_col as usize;
        Table {
            cfg,
            idx,
            io,
            docs: BTreeMap::new(),
            n_total_row: 0,
            a_total: vec![0; n],
            totals_valid: false,
        }
    }

    /// `fts5StorageLoadTotals`.
    fn load_totals(&mut self) {
        if !self.totals_valid {
            let mut a = vec![0i64; self.cfg.n_col as usize];
            self.n_total_row = self
                .idx
                .get_averages(&self.cfg, &mut self.io, &mut a)
                .unwrap();
            self.a_total = a;
            self.totals_valid = true;
        }
    }

    /// One statement (in the current transaction).
    fn exec(&mut self, op: &Op) {
        self.idx.load_config(&mut self.cfg, &mut self.io).unwrap();
        match op {
            Op::Insert(rowid, cols) => {
                self.load_totals();
                self.idx
                    .begin_write(&self.cfg, &mut self.io, false, *rowid)
                    .unwrap();
                for (i, c) in cols.iter().enumerate() {
                    let toks = tokens(c);
                    for (pos, t) in toks.iter().enumerate() {
                        self.idx
                            .write(&self.cfg, &mut self.io, i as i32, pos as i32, t.as_bytes())
                            .unwrap();
                    }
                    self.a_total[i] += toks.len() as i64;
                }
                self.n_total_row += 1;
                let origin = if self.cfg.b_contentless_delete {
                    self.idx.get_origin(&self.cfg, &mut self.io).unwrap()
                } else {
                    0
                };
                self.docs.insert(*rowid, (cols.clone(), origin));
            }
            Op::Delete(rowid) => {
                self.load_totals();
                self.idx
                    .begin_write(&self.cfg, &mut self.io, true, *rowid)
                    .unwrap();
                let (cols, origin) = self.docs.remove(rowid).expect("doc");
                if self.cfg.b_contentless_delete {
                    for (i, c) in cols.iter().enumerate() {
                        self.a_total[i] -= tokens(c).len() as i64;
                    }
                    if origin != 0 {
                        self.idx
                            .contentless_delete(&self.cfg, &mut self.io, origin, *rowid)
                            .unwrap();
                        self.n_total_row -= 1;
                    }
                } else {
                    for (i, c) in cols.iter().enumerate() {
                        let toks = tokens(c);
                        for (pos, t) in toks.iter().enumerate() {
                            self.idx
                                .write(&self.cfg, &mut self.io, -1, pos as i32, t.as_bytes())
                                .unwrap();
                        }
                        self.a_total[i] -= toks.len() as i64;
                    }
                    self.n_total_row -= 1;
                }
            }
            Op::Optimize => self.idx.optimize(&self.cfg, &mut self.io).unwrap(),
            Op::Merge(n) => self.idx.merge(&self.cfg, &mut self.io, *n).unwrap(),
            Op::Config(k, v) => {
                // sqlite3Fts5StorageConfigValue + sqlite3Fts5ConfigSetValue.
                self.io
                    .config
                    .insert(String::from(*k), Value::Integer(i64::from(*v)));
                let i_new = self.cfg.i_cookie + 1;
                self.idx.set_cookie(&self.cfg, &mut self.io, i_new).unwrap();
                self.cfg.i_cookie = i_new;
                self.cfg
                    .set_value(k, &Value::Integer(i64::from(*v)), false)
                    .unwrap();
            }
        }
    }

    /// `xSync` at commit.
    fn commit(&mut self) {
        if self.totals_valid {
            let mut buf = Vec::new();
            put_varint(&mut buf, self.n_total_row as u64);
            for &t in &self.a_total {
                put_varint(&mut buf, t as u64);
            }
            self.idx
                .set_averages(&self.cfg, &mut self.io, &buf)
                .unwrap();
            self.totals_valid = false;
        }
        self.idx.sync(&self.cfg, &mut self.io).unwrap();
    }

    /// The checksum `sqlite3Fts5StorageIntegrity` computes from the content.
    fn expected_cksum(&self) -> u64 {
        let mut ck = 0u64;
        let e = self.cfg.e_detail;
        for (&rowid, (cols, _)) in &self.docs {
            let mut row_set: BTreeSet<(i32, Vec<u8>)> = BTreeSet::new();
            for (ic, c) in cols.iter().enumerate() {
                let mut col_set: BTreeSet<(i32, Vec<u8>)> = BTreeSet::new();
                for (pos, t) in tokens(c).iter().enumerate() {
                    let (i_col, i_pos) = match e {
                        FTS5_DETAIL_FULL => (ic as i32, pos as i32),
                        FTS5_DETAIL_COLUMNS => (0, ic as i32),
                        _ => (0, 0),
                    };
                    let mut keys = vec![(0, t.as_bytes().to_vec())];
                    for (ii, &n_char) in self.cfg.a_prefix.iter().enumerate() {
                        let nb = charlen_to_bytelen(t.as_bytes(), n_char);
                        if nb > 0 {
                            keys.push((ii as i32 + 1, t.as_bytes()[..nb as usize].to_vec()));
                        }
                    }
                    for (ii, k) in keys {
                        let fresh = match e {
                            FTS5_DETAIL_FULL => true,
                            FTS5_DETAIL_COLUMNS => col_set.insert((ii, k.clone())),
                            _ => row_set.insert((ii, k.clone())),
                        };
                        if fresh {
                            ck ^= entry_cksum(rowid, i_col, i_pos, ii, &k);
                        }
                    }
                }
            }
        }
        ck
    }

    fn integrity_check(&mut self) {
        let ck = self.expected_cksum();
        let use_ck = self.cfg.z_content.as_deref() != Some("");
        self.idx
            .integrity_check(&self.cfg, &mut self.io, ck, use_ck)
            .unwrap();
    }

    /// `%_data` and `%_idx` as the oracle prints them.
    fn dump(&self) -> String {
        let mut s = String::new();
        for (id, b) in &self.io.data {
            s.push_str(&format!("{}|{}\n", id, hex(b)));
        }
        s.push_str("--\n");
        for ((segid, term), pgno) in &self.io.idx {
            s.push_str(&format!("{}|{}|{}\n", segid, hex(term), pgno));
        }
        s
    }

    /// The `(rowid, positions)` an index query returns.
    fn query(&mut self, term: &str, flags: i32, colset: Option<&[i32]>) -> Vec<(i64, Vec<i64>)> {
        let cs = colset.map(|c| Fts5Colset { ai_col: c.to_vec() });
        let mut it = self
            .idx
            .query(&self.cfg, &mut self.io, term.as_bytes(), flags, cs.as_ref())
            .unwrap();
        let mut out = Vec::new();
        while !it.b_eof {
            let pos = match self.cfg.e_detail {
                FTS5_DETAIL_FULL => {
                    let mut r = Fts5PoslistReader::init(it.data());
                    let mut v = Vec::new();
                    while !r.b_eof {
                        v.push(r.i_pos);
                        r.next();
                    }
                    v
                }
                FTS5_DETAIL_COLUMNS => {
                    let mut v = Vec::new();
                    let mut prev = 0i64;
                    let mut i = 0i64;
                    let d = it.data();
                    while (i as usize) < d.len() {
                        let (x, n) = gv32(d, i);
                        i += n;
                        prev += i64::from(x) - 2;
                        v.push(prev);
                    }
                    v
                }
                _ => {
                    assert_eq!(it.data().len() as i32, it.n_data());
                    vec![]
                }
            };
            // Rows whose position list the colset filters out entirely are
            // returned with an empty list (fts5_expr.c skips them).
            if colset.is_none() || it.n_data() > 0 {
                out.push((it.i_rowid, pos));
            }
            it.next(&mut self.idx, &self.cfg, &mut self.io).unwrap();
        }
        out
    }

    /// The expected result of [`Table::query`], from the documents.
    fn expect(&self, term: &str, flags: i32, colset: Option<&[i32]>) -> Vec<(i64, Vec<i64>)> {
        let prefix = flags & FTS5INDEX_QUERY_PREFIX != 0;
        let mut out = Vec::new();
        for (&rowid, (cols, _)) in &self.docs {
            let mut pos: BTreeSet<i64> = BTreeSet::new();
            let mut hit = false;
            for (ic, c) in cols.iter().enumerate() {
                if colset.is_some_and(|cs| !cs.contains(&(ic as i32))) {
                    continue;
                }
                for (ip, t) in tokens(c).iter().enumerate() {
                    if (prefix && t.starts_with(term)) || (!prefix && *t == term) {
                        hit = true;
                        match self.cfg.e_detail {
                            FTS5_DETAIL_FULL => {
                                pos.insert(((ic as i64) << 32) + ip as i64);
                            }
                            FTS5_DETAIL_COLUMNS => {
                                pos.insert(ic as i64);
                            }
                            _ => {}
                        }
                    }
                }
            }
            if hit {
                out.push((rowid, pos.into_iter().collect()));
            }
        }
        if flags & FTS5INDEX_QUERY_DESC != 0 {
            out.reverse();
        }
        out
    }

    fn check_query(&mut self, term: &str, flags: i32, colset: Option<&[i32]>) {
        let got = self.query(term, flags, colset);
        let want = self.expect(term, flags, colset);
        assert_eq!(got, want, "query {term:?} flags={flags} colset={colset:?}");
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect()
}

/// A deterministic document generator.
struct Gen(u64);
impl Gen {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn words(&mut self, vocab: &[&str], n: usize) -> String {
        let mut v = Vec::new();
        for _ in 0..n {
            v.push(vocab[(self.next() % vocab.len() as u64) as usize]);
        }
        v.join(" ")
    }
}

const VOCAB: &[&str] = &[
    "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "iota", "kappa",
    "lambda", "mu", "nu", "xi", "omicron", "pi", "rho", "sigma", "tau", "upsilon", "phi", "chi",
    "psi", "omega", "al", "alp", "be", "bet", "common", "rare",
];

/// Run `txns` (each a list of statements, committed at the end) on a
/// fresh table built with `args`; returns the table.
fn run(args: &[&str], txns: &[Vec<Op>]) -> Table {
    let mut t = Table::new(args);
    for txn in txns {
        for op in txn {
            t.exec(op);
        }
        t.commit();
    }
    t
}

fn sql_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The SQL script reproducing `txns` in sqlite3.
fn script(args: &[&str], txns: &[Vec<Op>], n_col: usize) -> String {
    let mut s = format!("CREATE VIRTUAL TABLE t USING fts5({});\n", args.join(", "));
    let cols: Vec<String> = (0..n_col).map(|i| format!("c{i}")).collect();
    let _ = &cols;
    for txn in txns {
        s.push_str("BEGIN;\n");
        for op in txn {
            match op {
                Op::Insert(r, c) => {
                    let vals: Vec<String> = c.iter().map(|x| sql_quote(x)).collect();
                    s.push_str(&format!(
                        "INSERT INTO t(rowid, {}) VALUES({}, {});\n",
                        COLNAMES[..n_col].join(", "),
                        r,
                        vals.join(", ")
                    ));
                }
                Op::Delete(r) => s.push_str(&format!("DELETE FROM t WHERE rowid={r};\n")),
                Op::Optimize => s.push_str("INSERT INTO t(t) VALUES('optimize');\n"),
                Op::Merge(n) => {
                    s.push_str(&format!("INSERT INTO t(t, rank) VALUES('merge', {n});\n"))
                }
                Op::Config(k, v) => {
                    s.push_str(&format!("INSERT INTO t(t, rank) VALUES('{k}', {v});\n"))
                }
            }
        }
        s.push_str("COMMIT;\n");
    }
    s.push_str("SELECT id, hex(block) FROM t_data ORDER BY id;\nSELECT '--';\n");
    s.push_str("SELECT segid, hex(term), pgno FROM t_idx ORDER BY 1, 2;\n");
    s
}

const COLNAMES: &[&str] = &["a", "b", "c"];

/// The oracle's dump for the script, or `None` when sqlite3 is missing.
#[cfg(feature = "std")]
fn oracle(sql: &str) -> Option<String> {
    use std::io::Write;
    let dir = std::env::var("HOME").ok()? + "/.cache/graphitesql-oracle/3.55.0/sqlite3";
    let bin = if std::path::Path::new(&dir).exists() {
        dir
    } else {
        String::from("sqlite3")
    };
    let mut child = std::process::Command::new(bin)
        .arg(":memory:")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(sql.as_bytes()).ok()?;
    let out = child.wait_with_output().ok()?;
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(err.is_empty(), "sqlite3 error: {err}\n{sql}");
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Compare the port's shadow tables with the oracle's for `txns`.
fn compare(args: &[&str], txns: &[Vec<Op>]) -> Table {
    let mut t = run(args, txns);
    t.integrity_check();
    #[cfg(feature = "std")]
    {
        let sql = script(args, txns, t.cfg.n_col as usize);
        if let Some(want) = oracle(&sql) {
            let got = t.dump();
            if got != want {
                let g: Vec<&str> = got.lines().collect();
                let w: Vec<&str> = want.lines().collect();
                for i in 0..g.len().max(w.len()) {
                    if g.get(i) != w.get(i) {
                        panic!(
                            "mismatch at line {i}:\n got: {:?}\nwant: {:?}\n(args {args:?})",
                            g.get(i),
                            w.get(i)
                        );
                    }
                }
            }
        }
    }
    #[cfg(not(feature = "std"))]
    let _ = script;
    t
}

fn ins(r: i64, cols: &[&str]) -> Op {
    Op::Insert(r, cols.iter().map(|s| s.to_string()).collect())
}

fn gen_docs(g: &mut Gen, first: i64, n: usize, n_col: usize, len: usize) -> Vec<Op> {
    (0..n)
        .map(|i| {
            let cols = (0..n_col)
                .map(|_| {
                    let k = 1 + (g.next() as usize % len);
                    g.words(VOCAB, k)
                })
                .collect();
            Op::Insert(first + i as i64, cols)
        })
        .collect()
}

// ---- tests ----------------------------------------------------------------

#[test]
fn one_transaction_one_segment() {
    let txns = vec![vec![
        ins(1, &["hello world", "foo bar hello"]),
        ins(2, &["x y", "hello"]),
        ins(5, &["world world world", "y"]),
    ]];
    let mut t = compare(&["a", "b"], &txns);
    t.check_query("hello", 0, None);
    t.check_query("world", FTS5INDEX_QUERY_DESC, None);
    t.check_query("hello", 0, Some(&[1]));
    t.check_query("nothing", 0, None);
}

#[test]
fn separate_transactions_and_automerge() {
    let mut g = Gen(7);
    let txns: Vec<Vec<Op>> = (0..40)
        .map(|i| gen_docs(&mut g, i * 3 + 1, 3, 2, 12))
        .collect();
    let mut t = compare(&["a", "b"], &txns);
    for w in ["alpha", "common", "pi", "omega"] {
        t.check_query(w, 0, None);
        t.check_query(w, FTS5INDEX_QUERY_DESC, None);
        t.check_query(w, 0, Some(&[0]));
    }
    t.check_query("al", FTS5INDEX_QUERY_PREFIX, None);
    t.check_query("be", FTS5INDEX_QUERY_PREFIX | FTS5INDEX_QUERY_DESC, None);
}

#[test]
fn deletes_and_crisismerge() {
    let mut g = Gen(11);
    let mut txns: Vec<Vec<Op>> = (0..20)
        .map(|i| gen_docs(&mut g, i * 4 + 1, 4, 2, 8))
        .collect();
    txns.push(vec![Op::Delete(5), Op::Delete(6), Op::Delete(30)]);
    txns.push(vec![Op::Delete(1)]);
    txns.push(vec![ins(6, &["alpha beta", "gamma"]), Op::Delete(2)]);
    txns.insert(0, vec![Op::Config("crisismerge", 4)]);
    let mut t = compare(&["a", "b"], &txns);
    t.check_query("alpha", 0, None);
    t.check_query("gamma", FTS5INDEX_QUERY_DESC, None);
}

#[test]
fn optimize_and_merge() {
    let mut g = Gen(3);
    let mut txns: Vec<Vec<Op>> = (0..12)
        .map(|i| gen_docs(&mut g, i * 5 + 1, 5, 1, 10))
        .collect();
    txns.push(vec![Op::Delete(3), Op::Delete(17)]);
    txns.push(vec![Op::Optimize]);
    let mut t = compare(&["a"], &txns);
    t.check_query("sigma", 0, None);

    let mut txns2: Vec<Vec<Op>> = vec![vec![Op::Config("automerge", 0)]];
    txns2.extend((0..10).map(|i| gen_docs(&mut g, i * 5 + 1, 5, 1, 10)));
    txns2.push(vec![Op::Merge(5)]);
    txns2.push(vec![Op::Merge(-3)]);
    txns2.push(vec![Op::Merge(500)]);
    let mut t = compare(&["a"], &txns2);
    t.check_query("sigma", FTS5INDEX_QUERY_DESC, None);
}

#[test]
fn small_pages_dlidx() {
    // Long doclists on small pages: terms span pages, dlidx pages appear.
    let mut txns: Vec<Vec<Op>> = vec![vec![Op::Config("pgsz", 64)]];
    let mut g = Gen(5);
    let mut batch = Vec::new();
    for i in 0..400i64 {
        let w = g.words(VOCAB, 3);
        batch.push(ins(i * 7 + 1, &[&format!("common {w} common")]));
    }
    txns.push(batch);
    let mut batch2 = Vec::new();
    for i in 0..60i64 {
        batch2.push(ins(10_000 + i, &["rare common x"]));
    }
    txns.push(batch2);
    txns.push(vec![Op::Delete(8), Op::Delete(15), Op::Delete(10_001)]);
    let mut t = compare(&["a"], &txns);
    assert!(t.io.data.keys().any(|k| (k >> 36) & 1 == 1), "a dlidx page");
    t.check_query("common", 0, None);
    t.check_query("common", FTS5INDEX_QUERY_DESC, None);
    t.check_query("rare", FTS5INDEX_QUERY_DESC, None);
    t.check_query("c", FTS5INDEX_QUERY_PREFIX, None);
    // next_from (seek through the doclist index).
    let mut it = t.idx.query(&t.cfg, &mut t.io, b"common", 0, None).unwrap();
    it.next_from(&mut t.idx, &t.cfg, &mut t.io, 2000).unwrap();
    let want = t.expect("common", 0, None);
    let first = want.iter().find(|(r, _)| *r >= 2000).unwrap().0;
    assert_eq!(it.i_rowid, first);
    let mut it = t
        .idx
        .query(&t.cfg, &mut t.io, b"common", FTS5INDEX_QUERY_DESC, None)
        .unwrap();
    it.next_from(&mut t.idx, &t.cfg, &mut t.io, 1000).unwrap();
    let first = want.iter().rev().find(|(r, _)| *r <= 1000).unwrap().0;
    assert_eq!(it.i_rowid, first);

    // And merged into one segment.
    txns.push(vec![Op::Optimize]);
    let mut t = compare(&["a"], &txns);
    t.check_query("common", FTS5INDEX_QUERY_DESC, None);
}

#[test]
fn detail_column_and_none() {
    let mut g = Gen(9);
    let mut txns: Vec<Vec<Op>> = (0..8)
        .map(|i| gen_docs(&mut g, i * 6 + 1, 6, 3, 9))
        .collect();
    txns.push(vec![Op::Delete(7), Op::Delete(8)]);
    for detail in ["detail=column", "detail=none"] {
        let mut t = compare(&["a", "b", "c", detail], &txns);
        t.check_query("alpha", 0, None);
        t.check_query("beta", FTS5INDEX_QUERY_DESC, None);
        t.check_query("al", FTS5INDEX_QUERY_PREFIX, None);
        if detail == "detail=column" {
            t.check_query("gamma", 0, Some(&[0, 2]));
            t.check_query("gamma", 0, Some(&[1]));
        }
        let mut t2 = txns.clone();
        t2.push(vec![Op::Optimize]);
        compare(&["a", "b", "c", detail], &t2);
    }
}

#[test]
fn prefix_indexes() {
    let mut g = Gen(13);
    let mut txns: Vec<Vec<Op>> = (0..6)
        .map(|i| gen_docs(&mut g, i * 6 + 1, 6, 2, 9))
        .collect();
    txns.push(vec![Op::Delete(3)]);
    let mut t = compare(&["a", "b", "prefix='2,3'"], &txns);
    for p in ["a", "al", "alp", "alph", "be", "p", "ps"] {
        t.check_query(p, FTS5INDEX_QUERY_PREFIX, None);
        t.check_query(p, FTS5INDEX_QUERY_PREFIX | FTS5INDEX_QUERY_DESC, None);
    }
    t.check_query("al", FTS5INDEX_QUERY_PREFIX, Some(&[1]));
    t.check_query("alp", FTS5INDEX_QUERY_PREFIX, Some(&[0]));
    let mut t = compare(&["a", "b", "prefix='2,3'", "detail=column"], &txns);
    t.check_query("al", FTS5INDEX_QUERY_PREFIX, None);
    t.check_query("a", FTS5INDEX_QUERY_PREFIX, Some(&[1]));
}

#[test]
fn uncommitted_data_is_visible() {
    let mut t = Table::new(&["a", "b"]);
    t.exec(&ins(1, &["hello world", "x"]));
    t.commit();
    t.exec(&ins(2, &["hello", "hello"]));
    t.exec(&ins(3, &["zzz", "hello"]));
    t.check_query("hello", 0, None);
    t.check_query("hello", FTS5INDEX_QUERY_DESC, None);
    t.check_query("h", FTS5INDEX_QUERY_PREFIX, None);
    t.check_query("hello", 0, Some(&[1]));
    t.commit();
    t.integrity_check();
}

#[test]
fn secure_delete() {
    let mut g = Gen(17);
    let mut txns: Vec<Vec<Op>> = vec![vec![Op::Config("secure-delete", 1)]];
    txns.extend((0..10).map(|i| gen_docs(&mut g, i * 6 + 1, 6, 2, 9)));
    txns.push(vec![Op::Delete(1), Op::Delete(2), Op::Delete(33)]);
    txns.push(vec![Op::Delete(14)]);
    let mut t = compare(&["a", "b"], &txns);
    assert_eq!(t.io.config.get("version"), Some(&Value::Integer(5)));
    t.check_query("alpha", 0, None);

    // With small pages (terms removed from pages, %_idx edits).
    let mut txns: Vec<Vec<Op>> = vec![vec![Op::Config("pgsz", 64), Op::Config("secure-delete", 1)]];
    let mut batch = Vec::new();
    for i in 0..200i64 {
        let w = g.words(VOCAB, 4);
        batch.push(ins(i + 1, &[&w]));
    }
    txns.push(batch);
    txns.push((1..60).map(|r| Op::Delete(r * 3)).collect());
    txns.push(vec![Op::Delete(1), Op::Delete(200)]);
    for detail in ["detail=full", "detail=column", "detail=none"] {
        let mut t = compare(&["a", detail], &txns);
        t.check_query("omega", 0, None);
        t.check_query("omega", FTS5INDEX_QUERY_DESC, None);
    }
}

#[test]
fn contentless_delete() {
    let mut g = Gen(23);
    let mut txns: Vec<Vec<Op>> = (0..6)
        .map(|i| gen_docs(&mut g, i * 10 + 1, 10, 2, 6))
        .collect();
    txns.push(vec![Op::Delete(3), Op::Delete(14)]);
    txns.push((20..45).map(Op::Delete).collect());
    txns.push(vec![Op::Delete(1)]);
    let args = ["a", "b", "content=''", "contentless_delete=1"];
    let mut t = compare(&args, &txns);
    t.check_query("alpha", 0, None);
    t.check_query("beta", FTS5INDEX_QUERY_DESC, None);
    t.check_query("al", FTS5INDEX_QUERY_PREFIX, None);
    txns.push(vec![Op::Optimize]);
    let mut t = compare(&args, &txns);
    t.check_query("alpha", 0, None);
}

#[test]
fn rollback_discards_pending() {
    let mut t = Table::new(&["a"]);
    t.exec(&ins(1, &["one two"]));
    t.commit();
    let before = t.io.data.clone();
    t.idx.begin_write(&t.cfg, &mut t.io, false, 2).unwrap();
    t.idx.write(&t.cfg, &mut t.io, 0, 0, b"three").unwrap();
    t.idx.rollback(&t.cfg, &mut t.io).unwrap();
    t.idx.sync(&t.cfg, &mut t.io).unwrap();
    assert_eq!(t.io.data, before);
    t.integrity_check();
}

#[test]
fn corrupt_records_do_not_panic() {
    let mut g = Gen(29);
    let txns: Vec<Vec<Op>> = (0..3)
        .map(|i| gen_docs(&mut g, i * 10 + 1, 10, 1, 6))
        .collect();
    let t0 = run(&["a"], &txns);
    let keys: Vec<i64> = t0.io.data.keys().copied().collect();
    for (n, k) in keys.iter().enumerate() {
        for mode in 0..4u64 {
            let mut t = run(&["a"], &txns);
            let b = t.io.data.get_mut(k).unwrap();
            match mode {
                0 => b.truncate(b.len() / 2),
                1 => {
                    for (i, x) in b.iter_mut().enumerate() {
                        if i % 3 == (n % 3) {
                            *x ^= 0xA5;
                        }
                    }
                }
                2 => b.iter_mut().for_each(|x| *x = 0xFF),
                _ => b.clear(),
            }
            t.idx.rollback(&t.cfg, &mut t.io).unwrap();
            let _ = t.idx.integrity_check(&t.cfg, &mut t.io, 0, false);
            for w in ["alpha", "a", "omega"] {
                for f in [0, FTS5INDEX_QUERY_DESC, FTS5INDEX_QUERY_PREFIX] {
                    if let Ok(mut it) = t.idx.query(&t.cfg, &mut t.io, w.as_bytes(), f, None) {
                        let mut n = 0;
                        while !it.b_eof && n < 1000 {
                            if it.next(&mut t.idx, &t.cfg, &mut t.io).is_err() {
                                break;
                            }
                            n += 1;
                        }
                    }
                }
            }
            let _ = t.idx.optimize(&t.cfg, &mut t.io);
        }
    }
}

#[test]
fn cksum_and_charlen() {
    assert_eq!(charlen_to_bytelen("héllo".as_bytes(), 2), 3);
    assert_eq!(charlen_to_bytelen(b"ab", 3), 0);
    assert_eq!(index_charlen("héllo".as_bytes()), 5);
    assert_ne!(entry_cksum(1, 0, 0, 0, b"x"), entry_cksum(1, 0, 1, 0, b"x"));
}

#[cfg(feature = "std")]
#[test]
fn oracle_available() {
    // The byte comparisons are skipped when sqlite3 is missing: make that
    // visible.
    match oracle("SELECT sqlite_version();") {
        Some(v) => assert!(v.starts_with("3."), "{v}"),
        None => std::eprintln!("sqlite3 not found: byte comparisons skipped"),
    }
}

#[test]
fn small_hash_flushes_mid_transaction() {
    // The pending-data byte count decides when a transaction is flushed
    // into several segments: it must match C's exactly.
    let mut g = Gen(31);
    let mut txns: Vec<Vec<Op>> = vec![vec![Op::Config("hashsize", 3000)]];
    txns.push(gen_docs(&mut g, 1, 300, 2, 8));
    txns.push(gen_docs(&mut g, 1000, 100, 2, 8));
    let mut t = compare(&["a", "b"], &txns);
    t.check_query("alpha", 0, None);
    t.check_query("alpha", FTS5INDEX_QUERY_DESC, None);
}

#[test]
fn contentless_tombstones_written() {
    let mut g = Gen(37);
    let mut txns: Vec<Vec<Op>> = (0..3)
        .map(|i| gen_docs(&mut g, i * 50 + 1, 50, 1, 5))
        .collect();
    txns.push((1..120).step_by(2).map(Op::Delete).collect());
    let t = compare(&["a", "content=''", "contentless_delete=1"], &txns);
    assert!(
        t.io.data.keys().any(|k| (k >> 37) > 65536),
        "tombstone pages"
    );
}

/// Collect `(rowid, positions)` from a detail=full iterator.
fn collect_full(t: &mut Table, mut it: Fts5IndexIter) -> Vec<(i64, Vec<i64>)> {
    let mut got = Vec::new();
    while !it.b_eof {
        let mut r = Fts5PoslistReader::init(it.data());
        let mut v = Vec::new();
        while !r.b_eof {
            v.push(r.i_pos);
            r.next();
        }
        got.push((it.i_rowid, v));
        it.next(&mut t.idx, &t.cfg, &mut t.io).unwrap();
    }
    got
}

#[test]
fn tokendata_queries() {
    let mut t = Table::new(&["a", "tokendata=1"]);
    t.exec(&ins(1, &["abc\0x zzz abd"]));
    t.exec(&ins(2, &["abc\0y abc\0x"]));
    t.exec(&ins(3, &["abc abd\0q"]));
    t.commit();
    t.exec(&ins(4, &["qqq abc\0y"]));
    t.commit();
    // Full-token query: all tokens "abc" or "abc\0...".
    let it = t.idx.query(&t.cfg, &mut t.io, b"abc", 0, None).unwrap();
    let got = collect_full(&mut t, it);
    assert_eq!(
        got,
        vec![(1, vec![0]), (2, vec![0, 1]), (3, vec![0]), (4, vec![1])]
    );
    // xInstToken on the iterator (rowid 2).
    let mut it = t.idx.query(&t.cfg, &mut t.io, b"abc", 0, None).unwrap();
    it.next(&mut t.idx, &t.cfg, &mut t.io).unwrap();
    assert_eq!(it.i_rowid, 2);
    let tok = it
        .token(&mut t.idx, &t.cfg, &mut t.io, b"abc", 2, 0, 1)
        .unwrap();
    assert_eq!(tok, b"abc\0x");
    let tok = it
        .token(&mut t.idx, &t.cfg, &mut t.io, b"abc", 2, 0, 0)
        .unwrap();
    assert_eq!(tok, b"abc\0y");
    // Prefix query + xInstToken.
    t.cfg.b_insttoken = true;
    let mut it = t
        .idx
        .query(&t.cfg, &mut t.io, b"ab", FTS5INDEX_QUERY_PREFIX, None)
        .unwrap();
    let mut rows = Vec::new();
    while !it.b_eof {
        rows.push(it.i_rowid);
        it.next(&mut t.idx, &t.cfg, &mut t.io).unwrap();
    }
    assert_eq!(rows, vec![1, 2, 3, 4]);
    let tok = it
        .token(&mut t.idx, &t.cfg, &mut t.io, b"ab", 3, 0, 1)
        .unwrap();
    assert_eq!(tok, b"abd\0q");
    let tok = it
        .token(&mut t.idx, &t.cfg, &mut t.io, b"ab", 1, 0, 2)
        .unwrap();
    assert_eq!(tok, b"abd");
    t.integrity_check();
}

#[test]
fn scan_iterator_and_structure_token() {
    let mut t = Table::new(&["a"]);
    t.exec(&ins(1, &["b a c"]));
    t.exec(&ins(2, &["a d"]));
    t.commit();
    let mut it = t
        .idx
        .query(&t.cfg, &mut t.io, b"", FTS5INDEX_QUERY_SCAN, None)
        .unwrap();
    let mut seen = Vec::new();
    while !it.b_eof {
        seen.push((it.term().to_vec(), it.i_rowid));
        it.next_scan(&mut t.idx, &t.cfg, &mut t.io).unwrap();
    }
    let want: Vec<(Vec<u8>, i64)> = vec![
        (b"a".to_vec(), 1),
        (b"a".to_vec(), 2),
        (b"b".to_vec(), 1),
        (b"c".to_vec(), 1),
        (b"d".to_vec(), 2),
    ];
    assert_eq!(seen, want);
    let tok = t.idx.structure_token();
    assert_ne!(tok, 0);
    t.exec(&ins(3, &["e"]));
    t.commit();
    t.idx.load_config(&mut t.cfg, &mut t.io).unwrap();
    assert_ne!(t.idx.structure_token(), tok);
    let mut sizes = [0i64; 1];
    assert_eq!(
        t.idx.get_averages(&t.cfg, &mut t.io, &mut sizes).unwrap(),
        3
    );
    assert_eq!(sizes, [6]);
    assert_eq!(t.idx.read_cookie(&t.cfg, &mut t.io).unwrap(), 0);
}
