//! Tests of the auxiliary functions over a mock [`Fts5ExtApi`]: a table
//! held in memory, tokenized with the ported tokenizers, queried with an
//! OR of phrases (each optionally a prefix phrase). With `std`, the outputs
//! are compared with the `sqlite3` CLI running the same table and query.

use super::*;
use crate::vtab::vm_fts5::tokenize::{
    FTS5_TOKENIZE_AUX, FTS5_TOKENIZE_DOCUMENT, FTS5_TOKENIZE_PREFIX, FTS5_TOKENIZE_QUERY,
    Fts5Tokenizer, create_tokenizer,
};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::ToString;
use core::any::Any;
use core::cell::RefCell;

/// An in-memory FTS5 table and an OR-of-phrases query over it.
struct MockTable {
    n_col: i32,
    /// `(rowid, column values)`, by rowid.
    rows: Vec<(i64, Vec<Option<Vec<u8>>>)>,
    tok: Box<dyn Fts5Tokenizer>,
    /// The query phrases: tokens, and whether the last one is a prefix.
    phrases: Vec<(Vec<Vec<u8>>, bool)>,
    /// The auxdata of the function under test (one per query).
    auxdata: RefCell<Option<Rc<dyn Any>>>,
}

impl MockTable {
    fn new(
        az_arg: &[&str],
        n_col: i32,
        rows: Vec<(i64, Vec<Option<Vec<u8>>>)>,
        phrases: &[(&[u8], bool)],
    ) -> Self {
        let args: Vec<String> = az_arg.iter().map(|s| s.to_string()).collect();
        let (tok, _) = create_tokenizer(&args).expect("tokenizer");
        let phrases = phrases
            .iter()
            .map(|(text, prefix)| {
                let mut toks = Vec::new();
                let flags = FTS5_TOKENIZE_QUERY | if *prefix { FTS5_TOKENIZE_PREFIX } else { 0 };
                tok.tokenize(flags, text, None, &mut |_, t, _, _| {
                    toks.push(t.to_vec());
                    Ok(())
                })
                .unwrap();
                (toks, *prefix)
            })
            .collect();
        MockTable {
            n_col,
            rows,
            tok,
            phrases,
            auxdata: RefCell::new(None),
        }
    }

    fn col_tokens(&self, text: Option<&[u8]>) -> Vec<Vec<u8>> {
        let mut v = Vec::new();
        if let Some(text) = text {
            self.tok
                .tokenize(FTS5_TOKENIZE_DOCUMENT, text, None, &mut |_, t, _, _| {
                    v.push(t.to_vec());
                    Ok(())
                })
                .unwrap();
        }
        v
    }

    /// The phrase instances `(iPhrase, iCol, iOff)` of row `i_row`, in the
    /// order of `fts5CacheInstArray`, and the column sizes.
    fn row_insts(&self, i_row: usize, phrases: &[usize]) -> (Vec<(i32, i32, i32)>, Vec<i32>) {
        let mut insts = Vec::new();
        let mut sizes = Vec::new();
        for (ic, val) in self.rows[i_row].1.iter().enumerate() {
            let toks = self.col_tokens(val.as_deref());
            sizes.push(toks.len() as i32);
            for pos in 0..toks.len() {
                for (k, &ip) in phrases.iter().enumerate() {
                    let (ptoks, prefix) = &self.phrases[ip];
                    if ptoks.is_empty() || pos + ptoks.len() > toks.len() {
                        continue;
                    }
                    let ok = ptoks.iter().enumerate().all(|(j, pt)| {
                        let t = &toks[pos + j];
                        if *prefix && j + 1 == ptoks.len() {
                            t.starts_with(pt)
                        } else {
                            t == pt
                        }
                    });
                    if ok {
                        insts.push((k as i32, ic as i32, pos as i32));
                    }
                }
            }
        }
        insts.sort_by_key(|&(ip, ic, io)| (ic, io, ip));
        (insts, sizes)
    }

    fn api(&self, i_row: usize, phrases: Vec<usize>) -> MockApi<'_> {
        let (insts, sizes) = self.row_insts(i_row, &phrases);
        MockApi {
            t: self,
            i_row,
            phrases,
            insts,
            sizes,
        }
    }

    /// The rows matching the query (any phrase).
    fn matching_rows(&self) -> Vec<usize> {
        let all: Vec<usize> = (0..self.phrases.len()).collect();
        (0..self.rows.len())
            .filter(|&r| !self.row_insts(r, &all).0.is_empty())
            .collect()
    }

    /// Run `f` with `args` on every matching row: `(rowid, result)`.
    fn run(&self, f: AuxFn, args: &[Mem]) -> Vec<(i64, Result<Mem>)> {
        *self.auxdata.borrow_mut() = None;
        let all: Vec<usize> = (0..self.phrases.len()).collect();
        self.matching_rows()
            .into_iter()
            .map(|r| {
                let mut api = self.api(r, all.clone());
                let mut res = Mem::null();
                let rc = f(&mut api, args, &mut res).map(|_| res);
                (self.rows[r].0, rc)
            })
            .collect()
    }
}

struct MockApi<'a> {
    t: &'a MockTable,
    i_row: usize,
    /// The table's phrases this cursor's query is made of.
    phrases: Vec<usize>,
    insts: Vec<(i32, i32, i32)>,
    sizes: Vec<i32>,
}

impl Fts5ExtApi for MockApi<'_> {
    fn column_count(&self) -> i32 {
        self.t.n_col
    }
    fn row_count(&mut self) -> Result<i64> {
        Ok(self.t.rows.len() as i64)
    }
    fn column_total_size(&mut self, i_col: i32) -> Result<i64> {
        let mut n = 0i64;
        for (_, vals) in &self.t.rows {
            for (ic, v) in vals.iter().enumerate() {
                if i_col < 0 || i_col as usize == ic {
                    n += self.t.col_tokens(v.as_deref()).len() as i64;
                }
            }
        }
        Ok(n)
    }
    fn tokenize(&mut self, text: &[u8], locale: Option<&[u8]>, x_token: TokenCb<'_>) -> Result<()> {
        self.t
            .tok
            .tokenize(FTS5_TOKENIZE_AUX, text, locale, x_token)
    }
    fn phrase_count(&self) -> i32 {
        self.phrases.len() as i32
    }
    fn phrase_size(&self, i_phrase: i32) -> i32 {
        self.phrases
            .get(i_phrase as usize)
            .map_or(0, |&p| self.t.phrases[p].0.len() as i32)
    }
    fn inst_count(&mut self) -> Result<i32> {
        Ok(self.insts.len() as i32)
    }
    fn inst(&mut self, i_idx: i32) -> Result<(i32, i32, i32)> {
        self.insts
            .get(i_idx as usize)
            .copied()
            .ok_or_else(sqlite_range)
    }
    fn rowid(&mut self) -> i64 {
        self.t.rows[self.i_row].0
    }
    fn column_text(&mut self, i_col: i32) -> Result<Option<Vec<u8>>> {
        if i_col < 0 || i_col >= self.t.n_col {
            return Err(sqlite_range());
        }
        Ok(self.t.rows[self.i_row].1[i_col as usize].clone())
    }
    fn column_size(&mut self, i_col: i32) -> Result<i32> {
        if i_col < 0 {
            Ok(self.sizes.iter().sum())
        } else {
            self.sizes
                .get(i_col as usize)
                .copied()
                .ok_or_else(sqlite_range)
        }
    }
    fn query_phrase(
        &mut self,
        i_phrase: i32,
        cb: &mut dyn FnMut(&mut dyn Fts5ExtApi) -> Result<bool>,
    ) -> Result<()> {
        let p = *self
            .phrases
            .get(i_phrase as usize)
            .ok_or_else(sqlite_range)?;
        for r in 0..self.t.rows.len() {
            let mut api = self.t.api(r, vec![p]);
            if api.insts.is_empty() {
                continue;
            }
            if !cb(&mut api)? {
                break;
            }
        }
        Ok(())
    }
    fn set_auxdata(&mut self, data: Option<Rc<dyn Any>>) {
        *self.t.auxdata.borrow_mut() = data;
    }
    fn get_auxdata(&mut self, b_clear: bool) -> Option<Rc<dyn Any>> {
        let mut a = self.t.auxdata.borrow_mut();
        if b_clear { a.take() } else { a.clone() }
    }
    fn phrase_first(&mut self, _i_phrase: i32) -> Result<(Fts5PhraseIter, i32, i32)> {
        unimplemented!()
    }
    fn phrase_next(&mut self, _iter: &mut Fts5PhraseIter, _pi_col: &mut i32, _pi_off: &mut i32) {
        unimplemented!()
    }
    fn phrase_first_column(&mut self, _i_phrase: i32) -> Result<(Fts5PhraseIter, i32)> {
        unimplemented!()
    }
    fn phrase_next_column(&mut self, _iter: &mut Fts5PhraseIter, _pi_col: &mut i32) {
        unimplemented!()
    }
    fn query_token(&mut self, _i_phrase: i32, _i_token: i32) -> Result<Vec<u8>> {
        unimplemented!()
    }
    fn inst_token(&mut self, _i_idx: i32, _i_token: i32) -> Result<Vec<u8>> {
        unimplemented!()
    }
    fn column_locale(&mut self, i_col: i32) -> Result<Option<Vec<u8>>> {
        if i_col < 0 || i_col >= self.t.n_col {
            return Err(sqlite_range());
        }
        Ok(None)
    }
}

/// A trailing argument of an auxiliary function.
#[derive(Debug, Clone)]
enum Arg {
    Int(i64),
    Real(f64),
    Text(&'static str),
    Null,
}

impl Arg {
    fn mem(&self) -> Mem {
        let mut m = Mem::null();
        match self {
            Arg::Int(i) => m.set_int(*i),
            Arg::Real(r) => m.set_real(*r),
            Arg::Text(s) => m.set_str(s.as_bytes()),
            Arg::Null => {}
        }
        m
    }
    fn sql(&self) -> String {
        match self {
            Arg::Int(i) => format!("{i}"),
            Arg::Real(r) => format!("{r:?}"),
            Arg::Text(s) => format!("'{}'", s.replace('\'', "''")),
            Arg::Null => String::from("NULL"),
        }
    }
}

fn find(name: &str) -> AuxFn {
    builtin_aux_functions()
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, f)| *f)
        .expect("aux function")
}

fn rows1(v: &[(i64, &str)]) -> Vec<(i64, Vec<Option<Vec<u8>>>)> {
    v.iter()
        .map(|(r, s)| (*r, vec![Some(s.as_bytes().to_vec())]))
        .collect()
}

#[test]
fn highlight_basic() {
    let t = MockTable::new(
        &[],
        1,
        rows1(&[(1, "The quick brown fox, the lazy dog.")]),
        &[(b"the", false), (b"fox", false)],
    );
    let args = [Arg::Int(0), Arg::Text("["), Arg::Text("]")].map(|a| a.mem());
    let r = t.run(find("highlight"), &args);
    assert_eq!(
        r[0].1.as_ref().unwrap().z,
        b"[The] quick brown [fox], [the] lazy dog."
    );
    // Out-of-range column: "".
    let args = [Arg::Int(3), Arg::Text("["), Arg::Text("]")].map(|a| a.mem());
    let r = t.run(find("highlight"), &args);
    assert_eq!(r[0].1.as_ref().unwrap().z, b"");
    // Wrong argument count.
    let r = t.run(find("highlight"), &args[..2]);
    assert_eq!(
        r[0].1.as_ref().unwrap_err(),
        &Error::Error(String::from(
            "wrong number of arguments to function highlight()"
        ))
    );
}

#[test]
fn bm25_basic() {
    let t = MockTable::new(
        &[],
        1,
        rows1(&[(1, "a b c"), (2, "a a d"), (3, "e f")]),
        &[(b"a", false)],
    );
    let r = t.run(find("bm25"), &[]);
    assert_eq!(r.len(), 2);
    for (_, v) in &r {
        let v = v.as_ref().unwrap();
        assert!(v.r < 0.0);
    }
}

// ---------------------------------------------------------------------------
// Comparison with sqlite3
// ---------------------------------------------------------------------------

#[cfg(feature = "std")]
mod oracle {
    use super::*;
    use crate::vm::vdbe::mem::{MEM_REAL, MEM_STR};
    use crate::vtab::vm_fts5::tokenize::tests::{
        hex, oracle, sample_configs, sample_texts, tokenize_option,
    };
    use core::fmt::Write;

    /// The SQL `CREATE` + `INSERT`s of a mock table.
    fn table_sql(az_arg: &[&str], t: &MockTable) -> String {
        let cols: Vec<String> = (0..t.n_col).map(|i| format!("c{i}")).collect();
        let mut sql = format!(
            "CREATE VIRTUAL TABLE t USING fts5({}{});\n",
            cols.join(", "),
            tokenize_option(az_arg)
        );
        for (rowid, vals) in &t.rows {
            let vals: Vec<String> = vals
                .iter()
                .map(|v| match v {
                    Some(v) => format!("CAST(X'{}' AS TEXT)", hex(v)),
                    None => String::from("NULL"),
                })
                .collect();
            let _ = writeln!(
                sql,
                "INSERT INTO t(rowid, {}) VALUES({rowid}, {});",
                cols.join(", "),
                vals.join(", ")
            );
        }
        sql
    }

    /// The MATCH expression of the mock query.
    fn match_expr(phrases: &[(&[u8], bool)]) -> String {
        let mut q = Vec::new();
        for (p, prefix) in phrases {
            q.push(b'"');
            for &c in *p {
                if c == b'"' {
                    q.push(b'"');
                }
                q.push(c);
            }
            q.push(b'"');
            if *prefix {
                q.push(b'*');
            }
            q.extend_from_slice(b" OR ");
        }
        q.truncate(q.len() - 4);
        format!("CAST(X'{}' AS TEXT)", hex(&q))
    }

    /// The `quote(CAST(x AS BLOB))` (or the IEEE 754 bits of a real)
    /// rendering of a result.
    fn render(m: &Result<Mem>) -> String {
        match m {
            Err(e) => format!("ERR {e:?}"),
            Ok(m) if m.flags & MEM_STR != 0 => format!("X'{}'", hex(&m.z)),
            Ok(m) if m.flags & MEM_REAL != 0 => format!("R{:016X}", m.r.to_bits()),
            Ok(_) => String::from("NULL"),
        }
    }

    /// Compare the function calls `calls` (`(name, args)`) over the table
    /// and query with sqlite3. Returns false when sqlite3 is missing.
    fn check(
        az_arg: &[&str],
        t: &MockTable,
        phrases: &[(&[u8], bool)],
        calls: &[(&str, Vec<Arg>)],
    ) -> bool {
        let mut sql = table_sql(az_arg, t);
        let mut expect = String::new();
        for (name, args) in calls {
            let mems: Vec<Mem> = args.iter().map(Arg::mem).collect();
            let sql_args: String = args.iter().map(|a| format!(", {}", a.sql())).collect();
            let is_real = *name == "bm25";
            let expr = if is_real {
                format!("'R'||hex(ieee754_to_blob({name}(t{sql_args})))")
            } else {
                format!("quote(CAST({name}(t{sql_args}) AS BLOB))")
            };
            let _ = writeln!(
                sql,
                "SELECT '{name}', rowid, {expr} FROM t WHERE t MATCH {} ORDER BY rowid;",
                match_expr(phrases)
            );
            for (rowid, r) in t.run(find(name), &mems) {
                let _ = writeln!(expect, "{name}|{rowid}|{}", render(&r));
            }
        }
        let Some((out, err)) = oracle(&sql) else {
            return false;
        };
        assert_eq!(err, "", "{az_arg:?}\n{sql}");
        if out != expect {
            let diff: Vec<String> = out
                .lines()
                .zip(expect.lines())
                .filter(|(a, b)| a != b)
                .take(8)
                .map(|(a, b)| format!("sqlite3: {a}\nmine:    {b}"))
                .collect();
            panic!(
                "{az_arg:?} {} vs {} lines\n{}\n{sql}",
                out.lines().count(),
                expect.lines().count(),
                diff.join("\n")
            );
        }
        true
    }

    fn texts_table(az_arg: &[&str], phrases: &[(&[u8], bool)]) -> MockTable {
        let rows: Vec<(i64, Vec<Option<Vec<u8>>>)> = vec![
            (
                1,
                vec![
                    Some(b"The quick brown fox jumps over the lazy dog. The dog sleeps; the fox runs.".to_vec()),
                    Some(b"A second column about dogs and foxes: the fox is quick.".to_vec()),
                ],
            ),
            (
                2,
                vec![
                    Some(
                        b"one two three four five six seven eight nine ten eleven twelve thirteen \
                          fourteen fifteen sixteen seventeen eighteen nineteen twenty. Sentence two \
                          starts here: and goes on with more words about the fox. Third sentence has \
                          the dog.   Fourth:the end. Fifth\n\tline . fox"
                            .to_vec(),
                    ),
                    None,
                ],
            ),
            (3, vec![None, Some(b"fox".to_vec())]),
            (
                4,
                vec![
                    Some(
                        "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi \
                         omicron pi rho sigma tau upsilon phi chi psi omega. fox dog fox dog. \
                         alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi \
                         omicron pi rho sigma tau upsilon phi chi psi omega quick brown fox jumps"
                            .as_bytes()
                            .to_vec(),
                    ),
                    Some(b"the the the dog the dog the fox".to_vec()),
                ],
            ),
            (5, vec![Some(b"fox fox fox dog dog quick brown fox jumps brown".to_vec()), Some(b"".to_vec())]),
            (6, vec![Some(b"nothing to see here".to_vec()), Some(b"really nothing".to_vec())]),
            (
                7,
                vec![
                    Some("Ünïcödé FOX façade — «dog» naïve fox… résumé".as_bytes().to_vec()),
                    Some(b"x\x00fox \xff dog".to_vec()),
                ],
            ),
        ];
        MockTable::new(az_arg, 2, rows, phrases)
    }

    fn standard_calls() -> Vec<(&'static str, Vec<Arg>)> {
        use Arg::*;
        let mut calls = vec![
            ("highlight", vec![Int(0), Text("["), Text("]")]),
            ("highlight", vec![Int(1), Text("<b>"), Text("</b>")]),
            ("highlight", vec![Int(-1), Text("["), Text("]")]),
            ("highlight", vec![Int(2), Text("["), Text("]")]),
            ("highlight", vec![Int(0), Null, Text("]")]),
            ("highlight", vec![Text("1"), Int(7), Real(2.5)]),
            ("highlight", vec![Int(0), Text(""), Text("")]),
            ("bm25", vec![]),
            ("bm25", vec![Real(1.0), Real(2.0)]),
            ("bm25", vec![Real(0.5)]),
            ("bm25", vec![Int(1), Int(2), Int(3)]),
            ("bm25", vec![Text("2"), Null]),
            ("bm25", vec![Real(-3.25), Real(1e10)]),
        ];
        for n in [-3i64, 0, 1, 2, 3, 5, 8, 10, 16, 64, 100] {
            for col in [-1i64, 0, 1] {
                calls.push((
                    "snippet",
                    vec![Int(col), Text("["), Text("]"), Text("..."), Int(n)],
                ));
            }
        }
        calls.push(("snippet", vec![Int(-1), Null, Null, Null, Int(4)]));
        calls.push((
            "snippet",
            vec![Int(-5), Text("<"), Text(">"), Text("…"), Text("6")],
        ));
        calls.push((
            "snippet",
            vec![Int(0), Text("<"), Text(">"), Text(""), Real(7.9)],
        ));
        calls
    }

    #[test]
    fn aux_functions_match_sqlite3() {
        let queries: &[&[(&[u8], bool)]] = &[
            &[(b"fox", false)],
            &[(b"fox", false), (b"dog", false)],
            &[(b"the dog", false), (b"dog", false)],
            &[
                (b"quick brown", false),
                (b"brown fox jumps", false),
                (b"fox", false),
            ],
            &[(b"fo", true), (b"sent", true), (b"the", false)],
            &[
                (b"fox dog fox", false),
                (b"dog fox", false),
                (b"alpha", false),
                (b"omega", false),
            ],
            &[(b"nothing", false)],
        ];
        let configs: &[&[&str]] = &[&[], &["porter"], &["unicode61", "remove_diacritics", "0"]];
        for cfg in configs {
            for q in queries {
                let t = texts_table(cfg, q);
                if !check(cfg, &t, q, &standard_calls()) {
                    return;
                }
            }
        }
    }

    /// Trigram tables: overlapping instances coalesce in highlight().
    #[test]
    fn aux_functions_trigram_match_sqlite3() {
        let queries: &[&[(&[u8], bool)]] = &[
            &[(b"fox", false)],
            &[(b"the", false), (b"he ", false), (b"e d", false)],
            &[(b"brown fox", false), (b"own", false)],
            &[(b"ooo", false)],
        ];
        for cfg in [
            &["trigram"][..],
            &["trigram", "case_sensitive", "1"],
            &["trigram", "remove_diacritics", "1"],
        ] {
            for q in queries {
                let mut t = texts_table(cfg, q);
                t.rows
                    .push((8, vec![Some(b"oooooo fooox THE THEN".to_vec()), None]));
                if !check(cfg, &t, q, &standard_calls()) {
                    return;
                }
            }
        }
    }

    /// Byte offsets: highlight() of a query matching every token of each
    /// sample text, for every sample tokenizer configuration but porter.
    #[test]
    fn highlight_every_token_matches_sqlite3() {
        let texts = sample_texts();
        for cfg in sample_configs() {
            if cfg.first() == Some(&"porter") {
                continue;
            }
            for (i, text) in texts.iter().enumerate() {
                let toks = crate::vtab::vm_fts5::tokenize::tests::tokens(
                    &cfg,
                    FTS5_TOKENIZE_DOCUMENT,
                    text,
                );
                let mut terms: Vec<Vec<u8>> = toks
                    .into_iter()
                    .map(|(_, t, _, _)| t)
                    .filter(|t| !t.is_empty() && !t.contains(&0))
                    .collect();
                terms.sort();
                terms.dedup();
                if terms.is_empty() {
                    continue;
                }
                let phrases: Vec<(&[u8], bool)> = terms.iter().map(|t| (&t[..], false)).collect();
                let rows = vec![(i as i64 + 1, vec![Some(text.clone())])];
                let t = MockTable::new(&cfg, 1, rows, &phrases);
                let calls = [
                    (
                        "highlight",
                        vec![Arg::Int(0), Arg::Text("["), Arg::Text("]")],
                    ),
                    (
                        "snippet",
                        vec![
                            Arg::Int(0),
                            Arg::Text("["),
                            Arg::Text("]"),
                            Arg::Text("~"),
                            Arg::Int(5),
                        ],
                    ),
                ];
                if !check(&cfg, &t, &phrases, &calls) {
                    return;
                }
            }
        }
    }

    /// Error messages of the argument checks.
    #[test]
    fn aux_errors_match_sqlite3() {
        use Arg::*;
        let cases: &[(&str, Vec<Arg>)] = &[
            ("highlight", vec![Int(0), Text("[")]),
            ("snippet", vec![Int(0)]),
            ("fts5_get_locale", vec![]),
            ("fts5_get_locale", vec![Real(1.5)]),
            ("fts5_get_locale", vec![Text("x")]),
            ("fts5_get_locale", vec![Int(5)]),
            ("fts5_get_locale", vec![Int(-1)]),
            (
                "snippet",
                vec![Int(7), Text("["), Text("]"), Text("..."), Int(3)],
            ),
        ];
        let q: &[(&[u8], bool)] = &[(b"fox", false)];
        for (name, args) in cases {
            let t = texts_table(&[], q);
            let mut sql = table_sql(&[], &t);
            let sql_args: String = args.iter().map(|a| format!(", {}", a.sql())).collect();
            let _ = writeln!(
                sql,
                "SELECT {name}(t{sql_args}) FROM t WHERE t MATCH 'fox';"
            );
            let Some((_, err)) = oracle(&sql) else {
                return;
            };
            let mems: Vec<Mem> = args.iter().map(Arg::mem).collect();
            let r = t.run(find(name), &mems);
            let Err(Error::Error(m)) = &r[0].1 else {
                panic!("{name} {args:?}: {:?}", r[0].1);
            };
            assert!(
                err.contains(&format!("{m}\n")),
                "{name} {args:?}: {err} vs {m}"
            );
        }
        // Valid calls of fts5_get_locale: NULL (no locale).
        let t = texts_table(&[], q);
        let _ = check(
            &[],
            &t,
            q,
            &[
                ("fts5_get_locale", vec![Int(1)]),
                ("fts5_get_locale", vec![Text("0")]),
            ],
        );
    }
}
