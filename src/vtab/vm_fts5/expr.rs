//! fts5_expr.c (+ the fts5parse.y grammar): the MATCH query language —
//! parsing into an expression tree of phrases / NEAR groups / AND / OR /
//! NOT nodes, and evaluating it over the index iterators.
//!
//! The parser (the lemon-generated `sqlite3Fts5Parser` driven by
//! `fts5ExprGetToken`, and the `sqlite3Fts5Parse*` tree builders) lives in
//! [`parse`]; this module holds the expression objects and the evaluation
//! engine.
//!
//! The C code links the objects with pointers: every `Fts5ExprPhrase` is
//! reachable both from its `Fts5ExprNearset` and from the expression's
//! `apExprPhrase[]`, and points back at its node. The port keeps nodes and
//! phrases in two arenas of the [`Fts5Expr`]: `phrases` *is* `apExprPhrase`
//! (same order), a nearset holds indices into it, a node holds the indices
//! of its children in `nodes`, and a phrase the index of its node.
//!
//! A term's `pSynonym` chain is the `Vec` of a phrase's `aTerm[i]` entry:
//! element 0 is the term itself and elements 1.. are the synonyms in chain
//! order (a new synonym is linked in right after the term, as in C).

mod parse;
#[cfg(test)]
mod tests;

use super::Fts5Colset;
use super::buffer::{
    Fts5Buffer, Fts5PoslistReader, Fts5PoslistWriter, pos2offset, poslist_next64,
    poslist_safe_append,
};
use super::config::{FTS5_DETAIL_FULL, FTS5_DETAIL_NONE, Fts5Config};
use super::index::{FTS5INDEX_QUERY_DESC, FTS5INDEX_QUERY_PREFIX, Fts5Index, Fts5IndexIter};
use super::io::Fts5Io;
use super::sqlite_range;
use super::tokenize::{FTS5_TOKEN_COLOCATED, FTS5_TOKENIZE_DOCUMENT};
use crate::error::{Error, Result};
use alloc::vec::Vec;

/// `FTS5_EOF`: the end-of-input token; also the type of a node that
/// matches no rows (a phrase with no tokens, or an empty column filter).
pub(crate) const FTS5_EOF: i32 = 0;
/// `FTS5_OR` (token and node type).
pub(crate) const FTS5_OR: i32 = 1;
/// `FTS5_AND` (token and node type).
pub(crate) const FTS5_AND: i32 = 2;
/// `FTS5_NOT` (token and node type).
pub(crate) const FTS5_NOT: i32 = 3;
/// `FTS5_TERM`: a node of a single phrase of a single term.
pub(crate) const FTS5_TERM: i32 = 4;
/// `FTS5_COLON`.
pub(crate) const FTS5_COLON: i32 = 5;
/// `FTS5_MINUS`.
pub(crate) const FTS5_MINUS: i32 = 6;
/// `FTS5_LCP`.
pub(crate) const FTS5_LCP: i32 = 7;
/// `FTS5_RCP`.
pub(crate) const FTS5_RCP: i32 = 8;
/// `FTS5_STRING` (token and node type).
pub(crate) const FTS5_STRING: i32 = 9;
/// `FTS5_LP`.
pub(crate) const FTS5_LP: i32 = 10;
/// `FTS5_RP`.
pub(crate) const FTS5_RP: i32 = 11;
/// `FTS5_CARET`.
pub(crate) const FTS5_CARET: i32 = 12;
/// `FTS5_COMMA`.
pub(crate) const FTS5_COMMA: i32 = 13;
/// `FTS5_PLUS`.
pub(crate) const FTS5_PLUS: i32 = 14;
/// `FTS5_STAR`.
pub(crate) const FTS5_STAR: i32 = 15;

/// `SQLITE_FTS5_MAX_EXPR_DEPTH`.
pub(crate) const SQLITE_FTS5_MAX_EXPR_DEPTH: i32 = 256;

/// `FTS5_LARGEST_INT64`.
const FTS5_LARGEST_INT64: i64 = 0xffff_ffff | (0x7fff_ffffi64 << 32);

/// `FTS5_LOOKAHEAD_EOF`.
const FTS5_LOOKAHEAD_EOF: i64 = 1i64 << 62;

/// `struct Fts5ExprTerm`: a search term or term prefix.
#[derive(Debug, Default)]
pub(crate) struct Fts5ExprTerm {
    /// `bPrefix`.
    pub b_prefix: bool,
    /// `bFirst`: the token must be first in its column (`^`).
    pub b_first: bool,
    /// `pTerm` (`nFullTerm` is its length: the term including any
    /// tokendata).
    pub term: Vec<u8>,
    /// `nQueryTerm`: the effective size of the term.
    pub n_query_term: usize,
    /// `pIter`.
    pub iter: Option<Fts5IndexIter>,
}

impl Fts5ExprTerm {
    /// `pTerm[0..nQueryTerm]`.
    pub fn query_term(&self) -> &[u8] {
        &self.term[..self.n_query_term.min(self.term.len())]
    }
}

/// `aTerm[i]` and its `pSynonym` chain (`[0]` is the term).
pub(crate) type Fts5TermChain = Vec<Fts5ExprTerm>;

/// `struct Fts5ExprPhrase`.
#[derive(Debug, Default)]
pub(crate) struct Fts5ExprPhrase {
    /// `pNode`: the `FTS5_STRING` node (index in `Fts5Expr::nodes`).
    pub node: usize,
    /// `poslist`.
    pub poslist: Fts5Buffer,
    /// `aTerm` / `nTerm` (each with its synonym chain).
    pub a_term: Vec<Fts5TermChain>,
}

impl Fts5ExprPhrase {
    /// `nTerm`.
    pub fn n_term(&self) -> usize {
        self.a_term.len()
    }
    /// `aTerm[0].pSynonym != 0`.
    fn first_has_synonym(&self) -> bool {
        self.a_term.first().is_some_and(|c| c.len() > 1)
    }
    /// `aTerm[0].bFirst`.
    fn first_b_first(&self) -> bool {
        self.a_term
            .first()
            .and_then(|c| c.first())
            .is_some_and(|t| t.b_first)
    }
}

/// `struct Fts5ExprNearset`.
#[derive(Debug, Default, Clone)]
pub(crate) struct Fts5ExprNearset {
    /// `nNear`.
    pub n_near: i32,
    /// `pColset` (`None`: all columns).
    pub colset: Option<Fts5Colset>,
    /// `apPhrase` (indices in `Fts5Expr::phrases`).
    pub phrases: Vec<usize>,
}

/// `struct Fts5ExprNode`.
#[derive(Debug, Default)]
pub(crate) struct Fts5ExprNode {
    /// `eType`: `FTS5_AND` / `OR` / `NOT` / `STRING` / `TERM` / `EOF`.
    pub e_type: i32,
    /// `bEof`.
    pub b_eof: bool,
    /// `bNomatch`.
    pub b_nomatch: bool,
    /// `iHeight`.
    pub i_height: i32,
    /// `iRowid`.
    pub i_rowid: i64,
    /// `pNear` (`FTS5_STRING` / `FTS5_TERM`, and the `FTS5_EOF` nodes
    /// made from them).
    pub near: Option<Fts5ExprNearset>,
    /// `apChild` / `nChild`.
    pub children: Vec<usize>,
}

impl Fts5ExprNode {
    /// `Fts5NodeIsString`.
    fn is_string(&self) -> bool {
        self.e_type == FTS5_TERM || self.e_type == FTS5_STRING
    }
}

/// Whether a node of type `e_type` has an `xNext` method (all but
/// `FTS5_EOF`).
fn has_xnext(e_type: i32) -> bool {
    matches!(
        e_type,
        FTS5_STRING | FTS5_TERM | FTS5_AND | FTS5_OR | FTS5_NOT
    )
}

/// `struct Fts5Expr`.
#[derive(Debug, Default)]
pub(crate) struct Fts5Expr {
    /// The node arena.
    pub(crate) nodes: Vec<Fts5ExprNode>,
    /// `pRoot` (index in `nodes`).
    pub(crate) root: usize,
    /// `bDesc`.
    pub(crate) b_desc: bool,
    /// `apExprPhrase` / `nPhrase`.
    pub(crate) phrases: Vec<Fts5ExprPhrase>,
}

/// `Fts5PoslistPopulator` (one per phrase).
#[derive(Debug, Default, Clone)]
pub(crate) struct Fts5PoslistPopulator {
    /// `writer`.
    pub writer: Fts5PoslistWriter,
    /// `bOk`: ok to populate.
    pub b_ok: bool,
    /// `bMiss`.
    pub b_miss: bool,
}

/// The index handles the evaluation functions read through
/// (`pExpr->pIndex` and the table's shadow-table I/O).
struct Cx<'a> {
    idx: &'a mut Fts5Index,
    cfg: &'a Fts5Config,
    io: &'a mut dyn Fts5Io,
}

impl Cx<'_> {
    /// `sqlite3Fts5IterNextFrom` / `sqlite3Fts5IterNext`.
    fn iter_next(&mut self, it: &mut Fts5IndexIter, b_from: bool, i_from: i64) -> Result<()> {
        if b_from {
            it.next_from(self.idx, self.cfg, self.io, i_from)
        } else {
            it.next(self.idx, self.cfg, self.io)
        }
    }
}

/// `sqlite3Fts5IterEof` (a missing iterator is at EOF).
fn iter_eof(it: &Option<Fts5IndexIter>) -> bool {
    it.as_ref().is_none_or(|i| i.b_eof)
}

/// `fts5RowidCmp`.
fn rowid_cmp(b_desc: bool, i_lhs: i64, i_rhs: i64) -> i32 {
    if !b_desc {
        if i_lhs < i_rhs {
            return -1;
        }
        i32::from(i_lhs > i_rhs)
    } else {
        if i_lhs > i_rhs {
            return -1;
        }
        i32::from(i_lhs < i_rhs)
    }
}

/// `fts5ExprSynonymRowid`: the current rowid of a synonym chain, and
/// whether all its iterators are at EOF.
fn synonym_rowid(chain: &[Fts5ExprTerm], b_desc: bool) -> (i64, bool) {
    let mut i_ret = 0i64;
    let mut b_ret_valid = false;
    for p in chain {
        if let Some(it) = &p.iter
            && !it.b_eof
        {
            let i_rowid = it.i_rowid;
            if !b_ret_valid || (b_desc != (i_rowid < i_ret)) {
                i_ret = i_rowid;
                b_ret_valid = true;
            }
        }
    }
    (i_ret, !b_ret_valid)
}

/// `fts5ExprSynonymList`: the merged position list (or column list) of
/// all the synonyms of a chain at row `i_rowid`.
fn synonym_list(chain: &[Fts5ExprTerm], i_rowid: i64) -> Vec<u8> {
    let mut a_iter: Vec<Fts5PoslistReader> = Vec::new();
    for p in chain {
        if let Some(it) = &p.iter
            && !it.b_eof
            && it.i_rowid == i_rowid
        {
            if it.data().is_empty() {
                continue;
            }
            a_iter.push(Fts5PoslistReader::init(it.data()));
        }
    }
    if a_iter.len() == 1 {
        return core::mem::take(&mut a_iter[0].a);
    }
    let mut buf = Vec::new();
    let mut writer = Fts5PoslistWriter::default();
    let mut i_prev: i64 = -1;
    loop {
        let mut i_min = FTS5_LARGEST_INT64;
        for r in a_iter.iter_mut() {
            if !r.b_eof {
                if r.i_pos == i_prev && r.next() {
                    continue;
                }
                if r.i_pos < i_min {
                    i_min = r.i_pos;
                }
            }
        }
        if i_min == FTS5_LARGEST_INT64 {
            break;
        }
        writer.append(&mut buf, i_min);
        i_prev = i_min;
    }
    buf
}

/// `fts5ExprPhraseIsMatch`: all term iterators of the phrase point at row
/// `i_rowid`; build the phrase's position list and return whether it is
/// a real match.
fn phrase_is_match(phrase: &mut Fts5ExprPhrase, i_rowid: i64) -> bool {
    let mut writer = Fts5PoslistWriter::default();
    phrase.poslist.clear();
    let Some(b_first) = phrase
        .a_term
        .first()
        .and_then(|c| c.first())
        .map(|t| t.b_first)
    else {
        return false;
    };
    let n_term = phrase.a_term.len();
    let mut a_iter: Vec<Fts5PoslistReader> = Vec::with_capacity(n_term);
    for chain in &phrase.a_term {
        let r = if chain.len() > 1 {
            Fts5PoslistReader::init(&synonym_list(chain, i_rowid))
        } else {
            let data = chain
                .first()
                .and_then(|t| t.iter.as_ref())
                .map_or(&[][..], |i| i.data());
            Fts5PoslistReader::init(data)
        };
        let eof = r.b_eof;
        a_iter.push(r);
        if eof {
            return false;
        }
    }

    'out: loop {
        let mut i_pos = a_iter[0].i_pos;
        loop {
            let mut b_match = true;
            for (i, p_pos) in a_iter.iter_mut().enumerate() {
                let i_adj = i_pos.wrapping_add(i as i64);
                if p_pos.i_pos != i_adj {
                    b_match = false;
                    while p_pos.i_pos < i_adj {
                        if p_pos.next() {
                            break 'out;
                        }
                    }
                    if p_pos.i_pos > i_adj {
                        i_pos = p_pos.i_pos.wrapping_sub(i as i64);
                    }
                }
            }
            if b_match {
                break;
            }
        }

        // Append position iPos to the output.
        if !b_first || pos2offset(i_pos) == 0 {
            writer.append(&mut phrase.poslist, i_pos);
        }

        for r in a_iter.iter_mut() {
            if r.next() {
                break 'out;
            }
        }
    }
    !phrase.poslist.is_empty()
}

/// `Fts5LookaheadReader`.
#[derive(Debug, Default)]
struct LookaheadReader {
    a: Vec<u8>,
    i: usize,
    i_pos: i64,
    i_lookahead: i64,
}

impl LookaheadReader {
    /// `fts5LookaheadReaderNext`: returns true at EOF.
    fn next(&mut self) -> bool {
        self.i_pos = self.i_lookahead;
        if poslist_next64(&self.a, &mut self.i, &mut self.i_lookahead) {
            self.i_lookahead = FTS5_LOOKAHEAD_EOF;
        }
        self.i_pos == FTS5_LOOKAHEAD_EOF
    }
    /// `fts5LookaheadReaderInit`.
    fn init(a: Vec<u8>) -> LookaheadReader {
        let mut r = LookaheadReader {
            a,
            ..Default::default()
        };
        r.next();
        r.next();
        r
    }
}

/// `fts5ExprNearIsMatch`: all the phrases of the NEAR group (more than
/// one) have position lists for the current row; trim them to the
/// entries that satisfy the NEAR constraint and return whether any does.
fn near_is_match(phrases: &mut [Fts5ExprPhrase], near: &Fts5ExprNearset) -> bool {
    let n = near.phrases.len();
    let mut readers: Vec<LookaheadReader> = Vec::with_capacity(n);
    let mut writers: Vec<Fts5PoslistWriter> = alloc::vec![Fts5PoslistWriter::default(); n];
    let mut n_terms: Vec<i64> = Vec::with_capacity(n);
    for &ip in &near.phrases {
        let Some(ph) = phrases.get_mut(ip) else {
            return false;
        };
        let pl = core::mem::take(&mut ph.poslist);
        readers.push(LookaheadReader::init(pl));
        n_terms.push(ph.a_term.len() as i64);
    }
    if readers.is_empty() {
        return false;
    }

    'out: loop {
        // Advance the phrase iterators until they point to a set of
        // entries that together comprise a match.
        let mut i_max = readers[0].i_pos;
        loop {
            let mut b_match = true;
            for (i, p_pos) in readers.iter_mut().enumerate() {
                let i_min = i_max
                    .wrapping_sub(n_terms[i])
                    .wrapping_sub(i64::from(near.n_near));
                if p_pos.i_pos < i_min || p_pos.i_pos > i_max {
                    b_match = false;
                    while p_pos.i_pos < i_min {
                        if p_pos.next() {
                            break 'out;
                        }
                    }
                    if p_pos.i_pos > i_max {
                        i_max = p_pos.i_pos;
                    }
                }
            }
            if b_match {
                break;
            }
        }

        // Add an entry to each output position list.
        for (i, &ip) in near.phrases.iter().enumerate() {
            let i_pos = readers[i].i_pos;
            let out = &mut phrases[ip].poslist;
            let w = &mut writers[i];
            if out.is_empty() || i_pos != w.i_prev {
                poslist_safe_append(out, &mut w.i_prev, i_pos);
            }
        }

        let mut i_adv = 0;
        let mut i_min = readers[0].i_lookahead;
        for (i, r) in readers.iter().enumerate() {
            if r.i_lookahead < i_min {
                i_min = r.i_lookahead;
                i_adv = i;
            }
        }
        if readers[i_adv].next() {
            break 'out;
        }
    }
    !phrases[near.phrases[0]].poslist.is_empty()
}

/// `fts5ExprAdvanceto`: advance `it` to `*pi_last` or later. Returns true
/// at EOF.
fn advance_to(
    cx: &mut Cx<'_>,
    it: &mut Fts5IndexIter,
    b_desc: bool,
    pi_last: &mut i64,
) -> Result<bool> {
    let i_last = *pi_last;
    let mut i_rowid = it.i_rowid;
    if (!b_desc && i_last > i_rowid) || (b_desc && i_last < i_rowid) {
        cx.iter_next(it, true, i_last)?;
        if it.b_eof {
            return Ok(true);
        }
        i_rowid = it.i_rowid;
    }
    *pi_last = i_rowid;
    Ok(false)
}

/// `fts5ExprSynonymAdvanceto`. Returns true at EOF.
fn synonym_advance_to(
    cx: &mut Cx<'_>,
    chain: &mut [Fts5ExprTerm],
    b_desc: bool,
    pi_last: &mut i64,
) -> Result<bool> {
    let i_last = *pi_last;
    for p in chain.iter_mut() {
        if let Some(it) = p.iter.as_mut()
            && !it.b_eof
        {
            let i_rowid = it.i_rowid;
            if (!b_desc && i_last > i_rowid) || (b_desc && i_last < i_rowid) {
                cx.iter_next(it, true, i_last)?;
            }
        }
    }
    let (r, eof) = synonym_rowid(chain, b_desc);
    *pi_last = r;
    Ok(eof)
}

/// `fts5ExprColsetTest`.
fn colset_test(colset: &Fts5Colset, i_col: i32) -> bool {
    colset.ai_col.contains(&i_col)
}

/// `fts5QueryTerm`: the length of `tok` up to an embedded 0x00.
fn query_term_len(tok: &[u8]) -> usize {
    tok.iter().position(|&b| b == 0).unwrap_or(tok.len())
}

/// `fts5ParseTokenize` (the tokenizer callback building a phrase):
/// `*cur` is `sCtx.pPhrase` (an index in `phrases`, created on demand).
pub(crate) fn parse_tokenize(
    phrases: &mut Vec<Fts5ExprPhrase>,
    cur: &mut Option<usize>,
    b_tokendata: bool,
    tflags: i32,
    token: &[u8],
) {
    let n_token = token.len().min(super::config::FTS5_MAX_TOKEN_SIZE);
    let tok = &token[..n_token];
    let n_query = if b_tokendata {
        query_term_len(tok)
    } else {
        n_token
    };
    let term = Fts5ExprTerm {
        term: tok.to_vec(),
        n_query_term: n_query,
        ..Default::default()
    };
    if let Some(pid) = *cur
        && let Some(ph) = phrases.get_mut(pid)
        && (tflags & FTS5_TOKEN_COLOCATED) != 0
        && let Some(last) = ph.a_term.last_mut()
    {
        // A synonym: linked in right after the term.
        last.insert(1, term);
        return;
    }
    let pid = match *cur {
        Some(p) if p < phrases.len() => p,
        _ => {
            phrases.push(Fts5ExprPhrase::default());
            let p = phrases.len() - 1;
            *cur = Some(p);
            p
        }
    };
    phrases[pid].a_term.push(alloc::vec![term]);
}

impl Fts5Expr {
    /// `sqlite3Fts5ExprNew`: parse `z_expr` (the column restriction is
    /// `i_col`, `nCol` for none). Errors are `Error::Error(<the C
    /// message>)`, e.g. `fts5: syntax error near "…"`.
    pub fn new(
        cfg: &Fts5Config,
        b_phrase_to_and: bool,
        i_col: i32,
        z_expr: &str,
    ) -> Result<Fts5Expr> {
        parse::expr_new(cfg, b_phrase_to_and, i_col, z_expr.as_bytes())
    }

    /// `sqlite3Fts5ExprPattern` (LIKE / GLOB on a trigram table): `None`
    /// when the pattern yields no expression.
    pub fn pattern(
        cfg: &Fts5Config,
        b_glob: bool,
        i_col: i32,
        z_text: &[u8],
    ) -> Result<Option<Fts5Expr>> {
        // The pattern is a C string: it ends at the first 0x00.
        let n_text = query_term_len(z_text);
        let z_text = &z_text[..n_text];
        let at = |i: usize| z_text.get(i).copied().unwrap_or(0);
        let mut z_expr: Vec<u8> = Vec::with_capacity(n_text * 4 + 1);
        let a_spec: [u8; 3] = if !b_glob { [b'_', b'%', 0] } else { *b"*?[" };
        let mut i = 0usize;
        let mut i_first = 0usize;
        while i <= n_text {
            if i == n_text || at(i) == a_spec[0] || at(i) == a_spec[1] || at(i) == a_spec[2] {
                let seg = z_text.get(i_first..i).unwrap_or(&[]);
                if count_char(seg) >= 3 {
                    z_expr.push(b'"');
                    for &c in seg {
                        z_expr.push(c);
                        if c == b'"' {
                            z_expr.push(b'"');
                        }
                    }
                    z_expr.push(b'"');
                    z_expr.push(b' ');
                }
                if i < n_text && at(i) == a_spec[2] {
                    i += 2;
                    if at(i - 1) == b'^' {
                        i += 1;
                    }
                    while i < n_text && at(i) != b']' {
                        i += 1;
                    }
                }
                i_first = i + 1;
            }
            i += 1;
        }
        if !z_expr.is_empty() {
            let mut b_and = false;
            let mut i_col = i_col;
            if cfg.e_detail != FTS5_DETAIL_FULL {
                b_and = true;
                if cfg.e_detail == FTS5_DETAIL_NONE {
                    i_col = cfg.n_col;
                }
            }
            match parse::expr_new(cfg, b_and, i_col, &z_expr) {
                Ok(e) => Ok(Some(e)),
                Err(e) => {
                    // sqlite3Fts5ExprNew(..., pConfig->pzErrmsg)
                    if let Error::Error(m) = &e {
                        cfg.errmsg(m.clone());
                    }
                    Err(e)
                }
            }
        } else {
            Ok(None)
        }
    }

    /// `sqlite3Fts5ExprAnd`: AND two expressions together (the phrases of
    /// `p2` come first). The only error is an expression tree that would
    /// be too deep, reported (as in C, without a message) as
    /// `SQL logic error`.
    pub fn and(p1: Option<Fts5Expr>, p2: Option<Fts5Expr>) -> Result<Option<Fts5Expr>> {
        match (p1, p2) {
            (Some(a), Some(b)) => parse::expr_and(a, b).map(Some),
            (None, p2) => Ok(p2),
            (p1, None) => Ok(p1),
        }
    }

    /// `sqlite3Fts5ExprFirst`.
    pub fn first(
        &mut self,
        idx: &mut Fts5Index,
        cfg: &Fts5Config,
        io: &mut dyn Fts5Io,
        i_first: i64,
        i_last: i64,
        b_desc: bool,
    ) -> Result<()> {
        let mut cx = Cx { idx, cfg, io };
        let root = self.root;
        if root >= self.nodes.len() {
            return Ok(());
        }
        self.b_desc = b_desc;
        let mut rc = self.node_first(&mut cx, root);

        // If not at EOF but the current rowid occurs earlier than iFirst in
        // the iteration order, move to document iFirst or later.
        if rc.is_ok()
            && !self.nodes[root].b_eof
            && rowid_cmp(self.b_desc, self.nodes[root].i_rowid, i_first) < 0
        {
            rc = self.node_next(&mut cx, root, true, i_first);
        }

        // If the iterator is not at a real match, skip forward until it is.
        while self.nodes[root].b_nomatch && rc.is_ok() {
            rc = self.node_next(&mut cx, root, false, 0);
        }
        if rowid_cmp(self.b_desc, self.nodes[root].i_rowid, i_last) > 0 {
            self.nodes[root].b_eof = true;
        }
        rc
    }

    /// `sqlite3Fts5ExprNext`.
    pub fn next(
        &mut self,
        idx: &mut Fts5Index,
        cfg: &Fts5Config,
        io: &mut dyn Fts5Io,
        i_last: i64,
    ) -> Result<()> {
        let mut cx = Cx { idx, cfg, io };
        let root = self.root;
        if root >= self.nodes.len() {
            return Ok(());
        }
        let mut rc;
        loop {
            rc = self.node_next(&mut cx, root, false, 0);
            if rc.is_err() || !self.nodes[root].b_nomatch {
                break;
            }
        }
        if rowid_cmp(self.b_desc, self.nodes[root].i_rowid, i_last) > 0 {
            self.nodes[root].b_eof = true;
        }
        rc
    }

    /// `sqlite3Fts5ExprEof`.
    pub fn eof(&self) -> bool {
        self.nodes.get(self.root).is_none_or(|n| n.b_eof)
    }

    /// `sqlite3Fts5ExprRowid`.
    pub fn rowid(&self) -> i64 {
        self.nodes.get(self.root).map_or(0, |n| n.i_rowid)
    }

    /// `sqlite3Fts5ExprPhraseCount`.
    pub fn phrase_count(&self) -> i32 {
        self.phrases.len() as i32
    }

    /// `sqlite3Fts5ExprPhraseSize`.
    pub fn phrase_size(&self, i_phrase: i32) -> i32 {
        self.phrase(i_phrase).map_or(0, |p| p.a_term.len() as i32)
    }

    /// The phrase `i_phrase` (bounds-checked).
    fn phrase(&self, i_phrase: i32) -> Option<&Fts5ExprPhrase> {
        usize::try_from(i_phrase)
            .ok()
            .and_then(|i| self.phrases.get(i))
    }

    /// Whether the node of phrase `ph` is positioned on the root's row
    /// (`pNode->bEof==0 && pNode->iRowid==pExpr->pRoot->iRowid`).
    fn phrase_node_live(&self, ph: &Fts5ExprPhrase) -> bool {
        match self.nodes.get(ph.node) {
            Some(n) => !n.b_eof && n.i_rowid == self.rowid(),
            None => false,
        }
    }

    /// `sqlite3Fts5ExprPoslist`: the position list of phrase `i_phrase` for
    /// the current row (empty when it does not match the row).
    pub fn poslist(&self, i_phrase: i32) -> &[u8] {
        match self.phrase(i_phrase) {
            Some(ph) if self.phrase_node_live(ph) => &ph.poslist,
            _ => &[],
        }
    }

    /// `sqlite3Fts5ExprClearPoslists`.
    pub fn clear_poslists(&mut self, b_live: bool) -> Vec<Fts5PoslistPopulator> {
        let root_rowid = self.rowid();
        let mut ret = alloc::vec![Fts5PoslistPopulator::default(); self.phrases.len()];
        for (i, ph) in self.phrases.iter_mut().enumerate() {
            let (n_rowid, n_eof) = self
                .nodes
                .get(ph.node)
                .map_or((0, true), |n| (n.i_rowid, n.b_eof));
            if b_live && (ph.poslist.is_empty() || n_rowid != root_rowid || n_eof) {
                ret[i].b_miss = true;
            } else {
                ph.poslist.clear();
            }
        }
        ret
    }

    /// `sqlite3Fts5ExprPopulatePoslists`.
    pub fn populate_poslists(
        &mut self,
        cfg: &Fts5Config,
        pop: &mut [Fts5PoslistPopulator],
        i_col: i32,
        text: &[u8],
    ) -> Result<()> {
        for (i, ph) in self.phrases.iter().enumerate() {
            let colset = self
                .nodes
                .get(ph.node)
                .and_then(|n| n.near.as_ref())
                .and_then(|n| n.colset.as_ref());
            if let Some(p) = pop.get_mut(i) {
                p.b_ok = !((colset.is_some_and(|c| !colset_test(c, i_col))) || p.b_miss);
            }
        }
        let i_rowid = self.rowid();
        let b_tokendata = cfg.b_tokendata;
        let phrases = &mut self.phrases;
        let mut i_off: i64 = (i64::from(i_col) << 32) - 1;
        cfg.tokenize(
            FTS5_TOKENIZE_DOCUMENT,
            Some(text),
            &mut |tflags, token, _, _| {
                populate_poslists_cb(
                    phrases,
                    pop,
                    &mut i_off,
                    b_tokendata,
                    i_rowid,
                    tflags,
                    token,
                )
            },
        )
    }

    /// `sqlite3Fts5ExprCheckPoslists`.
    pub fn check_poslists(&mut self, i_rowid: i64) {
        if self.root < self.nodes.len() {
            self.check_poslists_node(self.root, i_rowid);
        }
    }

    /// `sqlite3Fts5ExprClonePhrase`.
    pub fn clone_phrase(&self, i_phrase: i32) -> Result<Fts5Expr> {
        let orig = self.phrase(i_phrase).ok_or_else(sqlite_range)?;
        let colset = self
            .nodes
            .get(orig.node)
            .and_then(|n| n.near.as_ref())
            .and_then(|n| n.colset.clone());

        let mut phrases: Vec<Fts5ExprPhrase> = Vec::new();
        let mut cur: Option<usize> = None;
        // The callback reads bTokendata of sCtx.pConfig (pExpr->pConfig);
        // the term lengths were computed with it, so recompute alike: a
        // query term shorter than the full term means tokendata was on.
        let b_tokendata = orig
            .a_term
            .iter()
            .flatten()
            .any(|t| t.n_query_term < t.term.len());
        if !orig.a_term.is_empty() {
            for (i, chain) in orig.a_term.iter().enumerate() {
                let mut tflags = 0;
                for p in chain {
                    parse_tokenize(&mut phrases, &mut cur, b_tokendata, tflags, &p.term);
                    tflags = FTS5_TOKEN_COLOCATED;
                }
                if let Some(pid) = cur
                    && let Some(t) = phrases[pid].a_term.get_mut(i).and_then(|c| c.first_mut())
                {
                    t.b_prefix = chain[0].b_prefix;
                    t.b_first = chain[0].b_first;
                }
            }
        }
        let mut phrase = match cur {
            Some(pid) => core::mem::take(&mut phrases[pid]),
            None => Fts5ExprPhrase::default(),
        };
        phrase.node = 0;
        let e_type =
            if orig.a_term.len() == 1 && orig.a_term[0].len() == 1 && !orig.a_term[0][0].b_first {
                FTS5_TERM
            } else {
                FTS5_STRING
            };
        let root = Fts5ExprNode {
            e_type,
            near: Some(Fts5ExprNearset {
                n_near: 0,
                colset,
                phrases: alloc::vec![0],
            }),
            ..Default::default()
        };
        Ok(Fts5Expr {
            nodes: alloc::vec![root],
            root: 0,
            b_desc: false,
            phrases: alloc::vec![phrase],
        })
    }

    /// `sqlite3Fts5ExprPhraseCollist`: the column list of phrase
    /// `i_phrase` for the current row (detail=column).
    pub fn phrase_collist(&mut self, i_phrase: i32) -> Result<Vec<u8>> {
        let ph = self.phrase(i_phrase).ok_or_else(sqlite_range)?;
        if self.phrase_node_live(ph) && !ph.poslist.is_empty() {
            let Some(chain) = ph.a_term.first() else {
                return Ok(Vec::new());
            };
            if chain.len() > 1 {
                let i_rowid = self.nodes.get(ph.node).map_or(0, |n| n.i_rowid);
                Ok(synonym_list(chain, i_rowid))
            } else {
                Ok(chain[0]
                    .iter
                    .as_ref()
                    .map_or(Vec::new(), |i| i.data().to_vec()))
            }
        } else {
            Ok(Vec::new())
        }
    }

    /// `sqlite3Fts5ExprQueryToken`.
    pub fn query_token(&self, i_phrase: i32, i_token: i32) -> Result<Vec<u8>> {
        let ph = self.phrase(i_phrase).ok_or_else(sqlite_range)?;
        let t = usize::try_from(i_token)
            .ok()
            .and_then(|i| ph.a_term.get(i))
            .and_then(|c| c.first())
            .ok_or_else(sqlite_range)?;
        Ok(t.term.clone())
    }

    /// `sqlite3Fts5ExprInstToken`.
    #[allow(clippy::too_many_arguments)]
    pub fn inst_token(
        &mut self,
        idx: &mut Fts5Index,
        cfg: &Fts5Config,
        io: &mut dyn Fts5Io,
        i_rowid: i64,
        i_phrase: i32,
        i_col: i32,
        i_off: i32,
        i_token: i32,
    ) -> Result<Vec<u8>> {
        let ph = usize::try_from(i_phrase)
            .ok()
            .and_then(|i| self.phrases.get_mut(i))
            .ok_or_else(sqlite_range)?;
        let t = usize::try_from(i_token)
            .ok()
            .and_then(|i| ph.a_term.get_mut(i))
            .and_then(|c| c.first_mut())
            .ok_or_else(sqlite_range)?;
        if cfg.b_tokendata || t.b_prefix {
            let q = t.query_term().to_vec();
            match t.iter.as_mut() {
                Some(it) => it.token(
                    idx,
                    cfg,
                    io,
                    &q,
                    i_rowid,
                    i_col,
                    i_off.wrapping_add(i_token),
                ),
                None => Ok(Vec::new()),
            }
        } else {
            Ok(t.term.clone())
        }
    }

    /// `sqlite3Fts5ExprClearTokens`.
    pub fn clear_tokens(&mut self) {
        for ph in self.phrases.iter_mut() {
            if let Some(chain) = ph.a_term.first_mut() {
                for t in chain.iter_mut() {
                    if let Some(it) = t.iter.as_mut() {
                        it.clear_tokendata();
                    }
                }
            }
        }
    }

    // ---- evaluation -----------------------------------------------------

    /// The phrase indices of node `id`'s nearset.
    fn near_phrases(&self, id: usize) -> Vec<usize> {
        self.nodes[id]
            .near
            .as_ref()
            .map_or(Vec::new(), |n| n.phrases.clone())
    }

    /// `fts5ExprNearTest`.
    fn near_test(&mut self, cx: &Cx<'_>, id: usize) -> bool {
        let node_rowid = self.nodes[id].i_rowid;
        let Some(near) = self.nodes[id].near.as_ref() else {
            return false;
        };
        let Some(&ip0) = near.phrases.first() else {
            return false;
        };
        if cx.cfg.e_detail != FTS5_DETAIL_FULL {
            let ph = &mut self.phrases[ip0];
            ph.poslist.clear();
            if let Some(chain) = ph.a_term.first() {
                for t in chain {
                    if let Some(it) = &t.iter
                        && !it.b_eof
                        && it.i_rowid == node_rowid
                        && !it.data().is_empty()
                    {
                        // `poslist.n = 1`: a flag, the content is unused.
                        ph.poslist.clear();
                        ph.poslist.push(0);
                    }
                }
            }
            !ph.poslist.is_empty()
        } else {
            let has_colset = near.colset.is_some();
            let n_phrase = near.phrases.len();
            let mut i = 0;
            while i < n_phrase {
                let ph = &mut self.phrases[near.phrases[i]];
                if ph.a_term.len() > 1 || ph.first_has_synonym() || has_colset || ph.first_b_first()
                {
                    if !phrase_is_match(ph, node_rowid) {
                        break;
                    }
                } else {
                    let data = ph
                        .a_term
                        .first()
                        .and_then(|c| c.first())
                        .and_then(|t| t.iter.as_ref())
                        .map_or(&[][..], |it| it.data());
                    ph.poslist.clear();
                    ph.poslist.extend_from_slice(data);
                }
                i += 1;
            }
            if i == n_phrase && (i == 1 || near_is_match(&mut self.phrases, near)) {
                return true;
            }
            // Not a match. Clear the position lists of all phrases.
            for &ip in &near.phrases {
                self.phrases[ip].poslist.clear();
            }
            false
        }
    }

    /// `fts5ExprNearInitAll`.
    fn near_init_all(&mut self, cx: &mut Cx<'_>, id: usize) -> Result<()> {
        let flags_desc = if self.b_desc { FTS5INDEX_QUERY_DESC } else { 0 };
        let Fts5Expr { nodes, phrases, .. } = self;
        let node = &mut nodes[id];
        let Some(near) = node.near.as_ref() else {
            node.b_eof = true;
            return Ok(());
        };
        for &ip in &near.phrases {
            let ph = &mut phrases[ip];
            if ph.a_term.is_empty() {
                node.b_eof = true;
                return Ok(());
            }
            for chain in ph.a_term.iter_mut() {
                let b_prefix = chain.first().is_some_and(|t| t.b_prefix);
                let flags = (if b_prefix { FTS5INDEX_QUERY_PREFIX } else { 0 }) | flags_desc;
                let mut b_hit = false;
                for p in chain.iter_mut() {
                    p.iter = None;
                    let it =
                        cx.idx
                            .query(cx.cfg, cx.io, p.query_term(), flags, near.colset.as_ref())?;
                    if !it.b_eof {
                        b_hit = true;
                    }
                    p.iter = Some(it);
                }
                if !b_hit {
                    node.b_eof = true;
                    return Ok(());
                }
            }
        }
        node.b_eof = false;
        Ok(())
    }

    /// `fts5ExprSetEof`.
    fn set_eof(&mut self, id: usize) {
        let n = &mut self.nodes[id];
        n.b_eof = true;
        n.b_nomatch = false;
        for c in self.nodes[id].children.clone() {
            self.set_eof(c);
        }
    }

    /// `fts5ExprNodeZeroPoslist`.
    fn zero_poslist(&mut self, id: usize) {
        if self.nodes[id].is_string() {
            for ip in self.near_phrases(id) {
                self.phrases[ip].poslist.clear();
            }
        } else {
            for c in self.nodes[id].children.clone() {
                self.zero_poslist(c);
            }
        }
    }

    /// `fts5ExprNodeZeroPoslistAt`.
    fn zero_poslist_at(&mut self, id: usize, i_rowid: i64) {
        if self.nodes[id].i_rowid != i_rowid {
            return;
        }
        if self.nodes[id].is_string() {
            self.zero_poslist(id);
        } else {
            for c in self.nodes[id].children.clone() {
                self.zero_poslist_at(c, i_rowid);
            }
        }
    }

    /// `fts5NodeCompare`.
    fn node_compare(&self, p1: usize, p2: usize) -> i32 {
        let (n1, n2) = (&self.nodes[p1], &self.nodes[p2]);
        if n2.b_eof {
            return -1;
        }
        if n1.b_eof {
            return 1;
        }
        rowid_cmp(self.b_desc, n1.i_rowid, n2.i_rowid)
    }

    /// `fts5ExprNodeTest_STRING`.
    fn node_test_string(&mut self, cx: &mut Cx<'_>, id: usize) -> Result<()> {
        let b_desc = self.b_desc;
        let near_ph = self.near_phrases(id);
        let Some(&ip_left) = near_ph.first() else {
            self.nodes[id].b_eof = true;
            return Ok(());
        };
        let mut i_last = {
            let left = &self.phrases[ip_left];
            match left.a_term.first() {
                Some(chain) if chain.len() > 1 => synonym_rowid(chain, b_desc).0,
                Some(chain) => chain[0].iter.as_ref().map_or(0, |i| i.i_rowid),
                None => 0,
            }
        };

        loop {
            let mut b_match = true;
            for &ip in &near_ph {
                let n_term = self.phrases[ip].a_term.len();
                for j in 0..n_term {
                    let chain = &mut self.phrases[ip].a_term[j];
                    if chain.len() > 1 {
                        let i_rowid = synonym_rowid(chain, b_desc).0;
                        if i_rowid == i_last {
                            continue;
                        }
                        b_match = false;
                        match synonym_advance_to(cx, chain, b_desc, &mut i_last) {
                            Ok(false) => {}
                            Ok(true) => {
                                let n = &mut self.nodes[id];
                                n.b_nomatch = false;
                                n.b_eof = true;
                                return Ok(());
                            }
                            Err(e) => {
                                let n = &mut self.nodes[id];
                                n.b_nomatch = false;
                                n.b_eof = true;
                                return Err(e);
                            }
                        }
                    } else {
                        let Some(it) = chain.first_mut().and_then(|t| t.iter.as_mut()) else {
                            self.nodes[id].b_eof = true;
                            return Ok(());
                        };
                        if it.i_rowid == i_last {
                            continue;
                        }
                        b_match = false;
                        match advance_to(cx, it, b_desc, &mut i_last) {
                            Ok(false) => {}
                            Ok(true) => {
                                self.nodes[id].b_eof = true;
                                return Ok(());
                            }
                            Err(e) => {
                                self.nodes[id].b_eof = true;
                                return Err(e);
                            }
                        }
                    }
                }
            }
            if b_match {
                break;
            }
        }

        self.nodes[id].i_rowid = i_last;
        let m = self.near_test(cx, id);
        self.nodes[id].b_nomatch = !m;
        Ok(())
    }

    /// `fts5ExprNodeNext_STRING`.
    fn node_next_string(
        &mut self,
        cx: &mut Cx<'_>,
        id: usize,
        b_from_valid: bool,
        i_from: i64,
    ) -> Result<()> {
        let b_desc = self.b_desc;
        self.nodes[id].b_nomatch = false;
        let Some(ip0) = self.near_phrases(id).first().copied() else {
            self.nodes[id].b_eof = true;
            return Ok(());
        };
        let Some(chain) = self.phrases[ip0].a_term.first_mut() else {
            self.nodes[id].b_eof = true;
            return Ok(());
        };
        let mut rc = Ok(());
        let b_eof_now;
        if chain.len() > 1 {
            let mut b_eof = true;
            // Find the firstest rowid any synonym points to.
            let i_rowid = synonym_rowid(chain, b_desc).0;
            // Advance each iterator that currently points to iRowid. Or, if
            // iFrom is valid - each iterator that points to a rowid before
            // iFrom.
            for p in chain.iter_mut() {
                if let Some(it) = p.iter.as_mut()
                    && !it.b_eof
                {
                    let ii = it.i_rowid;
                    if ii == i_rowid || (b_from_valid && ii != i_from && (ii > i_from) == b_desc) {
                        rc = cx.iter_next(it, b_from_valid, i_from);
                        if rc.is_err() {
                            break;
                        }
                        if !it.b_eof {
                            b_eof = false;
                        }
                    } else {
                        b_eof = false;
                    }
                }
            }
            b_eof_now = rc.is_err() || b_eof;
        } else {
            match chain.first_mut().and_then(|t| t.iter.as_mut()) {
                Some(it) => {
                    rc = cx.iter_next(it, b_from_valid, i_from);
                    b_eof_now = rc.is_err() || it.b_eof;
                }
                None => b_eof_now = true,
            }
        }
        self.nodes[id].b_eof = b_eof_now;
        if !b_eof_now {
            rc = self.node_test_string(cx, id);
        }
        rc
    }

    /// `fts5ExprNodeTest_TERM`.
    fn node_test_term(&mut self, id: usize) {
        let Some(ip0) = self.near_phrases(id).first().copied() else {
            return;
        };
        let ph = &mut self.phrases[ip0];
        let (data, rowid) = match ph
            .a_term
            .first()
            .and_then(|c| c.first())
            .and_then(|t| t.iter.as_ref())
        {
            Some(it) => (it.data(), it.i_rowid),
            None => (&[][..], 0),
        };
        ph.poslist.clear();
        ph.poslist.extend_from_slice(data);
        let nomatch = ph.poslist.is_empty();
        let n = &mut self.nodes[id];
        n.i_rowid = rowid;
        n.b_nomatch = nomatch;
    }

    /// `fts5ExprNodeNext_TERM`.
    fn node_next_term(
        &mut self,
        cx: &mut Cx<'_>,
        id: usize,
        b_from_valid: bool,
        i_from: i64,
    ) -> Result<()> {
        let ip0 = self.near_phrases(id).first().copied();
        let it = ip0.and_then(|ip| {
            self.phrases[ip]
                .a_term
                .first_mut()
                .and_then(|c| c.first_mut())
                .and_then(|t| t.iter.as_mut())
        });
        let (rc, live) = match it {
            Some(it) => {
                let rc = cx.iter_next(it, b_from_valid, i_from);
                let live = rc.is_ok() && !it.b_eof;
                (rc, live)
            }
            None => (Ok(()), false),
        };
        if live {
            self.node_test_term(id);
        } else {
            let n = &mut self.nodes[id];
            n.b_eof = true;
            n.b_nomatch = false;
        }
        rc
    }

    /// `fts5ExprNodeTest_OR`.
    fn node_test_or(&mut self, id: usize) {
        let children = self.nodes[id].children.clone();
        let Some(&first) = children.first() else {
            return;
        };
        let mut p_next = first;
        for &c in &children[1..] {
            let cmp = self.node_compare(p_next, c);
            if cmp > 0 || (cmp == 0 && !self.nodes[c].b_nomatch) {
                p_next = c;
            }
        }
        let (r, e, nm) = {
            let n = &self.nodes[p_next];
            (n.i_rowid, n.b_eof, n.b_nomatch)
        };
        let n = &mut self.nodes[id];
        n.i_rowid = r;
        n.b_eof = e;
        n.b_nomatch = nm;
    }

    /// `fts5ExprNodeNext_OR`.
    fn node_next_or(
        &mut self,
        cx: &mut Cx<'_>,
        id: usize,
        b_from_valid: bool,
        i_from: i64,
    ) -> Result<()> {
        let i_last = self.nodes[id].i_rowid;
        for c in self.nodes[id].children.clone() {
            let (eof, rowid) = (self.nodes[c].b_eof, self.nodes[c].i_rowid);
            if !eof
                && (rowid == i_last || (b_from_valid && rowid_cmp(self.b_desc, rowid, i_from) < 0))
                && let Err(e) = self.node_next(cx, c, b_from_valid, i_from)
            {
                self.nodes[id].b_nomatch = false;
                return Err(e);
            }
        }
        self.node_test_or(id);
        Ok(())
    }

    /// `fts5ExprNodeTest_AND`.
    fn node_test_and(&mut self, cx: &mut Cx<'_>, id: usize) -> Result<()> {
        let mut i_last = self.nodes[id].i_rowid;
        let children = self.nodes[id].children.clone();
        loop {
            self.nodes[id].b_nomatch = false;
            let mut b_match = true;
            for &c in &children {
                let cmp = rowid_cmp(self.b_desc, i_last, self.nodes[c].i_rowid);
                if cmp > 0 {
                    // Advance pChild until it points to iLast or laster.
                    if let Err(e) = self.node_next(cx, c, true, i_last) {
                        self.nodes[id].b_nomatch = false;
                        return Err(e);
                    }
                }

                // If the child node is now at EOF, so is the parent AND node.
                if self.nodes[c].b_eof {
                    self.set_eof(id);
                    b_match = true;
                    break;
                } else if i_last != self.nodes[c].i_rowid {
                    b_match = false;
                    i_last = self.nodes[c].i_rowid;
                }

                if self.nodes[c].b_nomatch {
                    self.nodes[id].b_nomatch = true;
                }
            }
            if b_match {
                break;
            }
        }

        self.nodes[id].i_rowid = i_last;
        if self.nodes[id].b_nomatch && id != self.root {
            self.zero_poslist_at(id, i_last);
        }
        Ok(())
    }

    /// `fts5ExprNodeNext_AND`.
    fn node_next_and(
        &mut self,
        cx: &mut Cx<'_>,
        id: usize,
        b_from_valid: bool,
        i_from: i64,
    ) -> Result<()> {
        let Some(&c0) = self.nodes[id].children.first() else {
            self.nodes[id].b_eof = true;
            return Ok(());
        };
        match self.node_next(cx, c0, b_from_valid, i_from) {
            Ok(()) => self.node_test_and(cx, id),
            Err(e) => {
                self.nodes[id].b_nomatch = false;
                Err(e)
            }
        }
    }

    /// `fts5ExprNodeTest_NOT`.
    fn node_test_not(&mut self, cx: &mut Cx<'_>, id: usize) -> Result<()> {
        let pair = match self.nodes[id].children[..] {
            [a, b] => Some((a, b)),
            _ => None,
        };
        let Some((p1, p2)) = pair else {
            self.nodes[id].b_eof = true;
            return Ok(());
        };
        let mut rc = Ok(());
        while rc.is_ok() && !self.nodes[p1].b_eof {
            let mut cmp = self.node_compare(p1, p2);
            if cmp > 0 {
                let r1 = self.nodes[p1].i_rowid;
                rc = self.node_next(cx, p2, true, r1);
                cmp = self.node_compare(p1, p2);
            }
            if rc.is_err() || cmp != 0 || self.nodes[p2].b_nomatch {
                break;
            }
            rc = self.node_next(cx, p1, false, 0);
        }
        let (e, nm, r) = {
            let n = &self.nodes[p1];
            (n.b_eof, n.b_nomatch, n.i_rowid)
        };
        {
            let n = &mut self.nodes[id];
            n.b_eof = e;
            n.b_nomatch = nm;
            n.i_rowid = r;
        }
        if e {
            self.zero_poslist(p2);
        }
        rc
    }

    /// `fts5ExprNodeNext_NOT`.
    fn node_next_not(
        &mut self,
        cx: &mut Cx<'_>,
        id: usize,
        b_from_valid: bool,
        i_from: i64,
    ) -> Result<()> {
        let Some(&c0) = self.nodes[id].children.first() else {
            self.nodes[id].b_eof = true;
            return Ok(());
        };
        let mut rc = self.node_next(cx, c0, b_from_valid, i_from);
        if rc.is_ok() {
            rc = self.node_test_not(cx, id);
        }
        if rc.is_err() {
            self.nodes[id].b_nomatch = false;
        }
        rc
    }

    /// `fts5ExprNodeNext` (the node's `xNext` method).
    fn node_next(
        &mut self,
        cx: &mut Cx<'_>,
        id: usize,
        b_from_valid: bool,
        i_from: i64,
    ) -> Result<()> {
        match self.nodes[id].e_type {
            FTS5_STRING => self.node_next_string(cx, id, b_from_valid, i_from),
            FTS5_TERM => self.node_next_term(cx, id, b_from_valid, i_from),
            FTS5_AND => self.node_next_and(cx, id, b_from_valid, i_from),
            FTS5_OR => self.node_next_or(cx, id, b_from_valid, i_from),
            FTS5_NOT => self.node_next_not(cx, id, b_from_valid, i_from),
            _ => {
                // No xNext: never called on such a node in C.
                self.nodes[id].b_eof = true;
                Ok(())
            }
        }
    }

    /// `fts5ExprNodeTest`.
    fn node_test(&mut self, cx: &mut Cx<'_>, id: usize) -> Result<()> {
        if self.nodes[id].b_eof {
            return Ok(());
        }
        match self.nodes[id].e_type {
            FTS5_STRING => self.node_test_string(cx, id),
            FTS5_TERM => {
                self.node_test_term(id);
                Ok(())
            }
            FTS5_AND => self.node_test_and(cx, id),
            FTS5_OR => {
                self.node_test_or(id);
                Ok(())
            }
            FTS5_NOT => self.node_test_not(cx, id),
            _ => Ok(()),
        }
    }

    /// `fts5ExprNodeFirst`.
    fn node_first(&mut self, cx: &mut Cx<'_>, id: usize) -> Result<()> {
        let mut rc = Ok(());
        {
            let n = &mut self.nodes[id];
            n.b_eof = false;
            n.b_nomatch = false;
        }
        let e_type = self.nodes[id].e_type;
        if self.nodes[id].is_string() {
            // Initialize all term iterators in the NEAR object.
            rc = self.near_init_all(cx, id);
        } else if !has_xnext(e_type) {
            self.nodes[id].b_eof = true;
        } else {
            let children = self.nodes[id].children.clone();
            let mut n_eof = 0usize;
            for &c in &children {
                if rc.is_err() {
                    break;
                }
                rc = self.node_first(cx, c);
                n_eof += usize::from(self.nodes[c].b_eof);
            }
            if let Some(&c0) = children.first() {
                self.nodes[id].i_rowid = self.nodes[c0].i_rowid;
            }
            match e_type {
                FTS5_AND => {
                    if n_eof > 0 {
                        self.set_eof(id);
                    }
                }
                FTS5_OR => {
                    if children.len() == n_eof {
                        self.set_eof(id);
                    }
                }
                _ => {
                    let e = children.first().is_none_or(|&c| self.nodes[c].b_eof);
                    self.nodes[id].b_eof = e;
                    if e && let Some(&c1) = children.get(1) {
                        self.zero_poslist(c1);
                    }
                }
            }
        }
        if rc.is_ok() {
            rc = self.node_test(cx, id);
        }
        rc
    }

    /// `fts5ExprClearPoslists`.
    fn clear_poslists_node(&mut self, id: usize) {
        if self.nodes[id].is_string() {
            if let Some(&ip) = self.nodes[id].near.as_ref().and_then(|n| n.phrases.first()) {
                self.phrases[ip].poslist.clear();
            }
        } else {
            for c in self.nodes[id].children.clone() {
                self.clear_poslists_node(c);
            }
        }
    }

    /// `fts5ExprCheckPoslists`.
    fn check_poslists_node(&mut self, id: usize, i_rowid: i64) -> bool {
        {
            let n = &mut self.nodes[id];
            n.i_rowid = i_rowid;
            n.b_eof = false;
        }
        match self.nodes[id].e_type {
            FTS5_EOF | FTS5_TERM | FTS5_STRING => self.nodes[id]
                .near
                .as_ref()
                .and_then(|n| n.phrases.first())
                .is_some_and(|&ip| !self.phrases[ip].poslist.is_empty()),
            FTS5_AND => {
                for c in self.nodes[id].children.clone() {
                    if !self.check_poslists_node(c, i_rowid) {
                        self.clear_poslists_node(id);
                        return false;
                    }
                }
                true
            }
            FTS5_OR => {
                let mut b_ret = false;
                for c in self.nodes[id].children.clone() {
                    if self.check_poslists_node(c, i_rowid) {
                        b_ret = true;
                    }
                }
                b_ret
            }
            _ => {
                let children = self.nodes[id].children.clone();
                let (Some(&c0), Some(&c1)) = (children.first(), children.get(1)) else {
                    return false;
                };
                if !self.check_poslists_node(c0, i_rowid) || self.check_poslists_node(c1, i_rowid) {
                    self.clear_poslists_node(id);
                    return false;
                }
                true
            }
        }
    }
}

/// `fts5ExprCountChar`: the number of characters of the UTF-8 text `z`.
fn count_char(z: &[u8]) -> usize {
    z.iter().filter(|&&b| (b & 0xC0) != 0x80).count()
}

/// `fts5ExprPopulatePoslistsCb`.
fn populate_poslists_cb(
    phrases: &mut [Fts5ExprPhrase],
    pop: &mut [Fts5PoslistPopulator],
    i_off: &mut i64,
    b_tokendata: bool,
    i_rowid: i64,
    tflags: i32,
    token: &[u8],
) -> Result<()> {
    let mut n_query = token.len().min(super::config::FTS5_MAX_TOKEN_SIZE);
    if b_tokendata {
        n_query = query_term_len(&token[..n_query]);
    }
    if (tflags & FTS5_TOKEN_COLOCATED) == 0 {
        *i_off += 1;
    }
    let off = *i_off;
    for (i, ph) in phrases.iter_mut().enumerate() {
        let Some(p) = pop.get_mut(i) else {
            continue;
        };
        if !p.b_ok {
            continue;
        }
        let Fts5ExprPhrase {
            poslist, a_term, ..
        } = ph;
        match a_term.first_mut() {
            Some(chain) => {
                for t in chain.iter_mut() {
                    let nq = t.n_query_term;
                    if (nq == n_query || (nq < n_query && t.b_prefix))
                        && token.get(..nq) == Some(t.query_term())
                    {
                        p.writer.append(poslist, off);
                        if b_tokendata || t.b_prefix {
                            let i_col = (off >> 32) as i32;
                            let i_tok_off = (off & 0x7FFF_FFFF) as i32;
                            if let Some(it) = t.iter.as_mut() {
                                it.write_tokendata(token, i_rowid, i_col, i_tok_off)?;
                            }
                        }
                        break;
                    }
                }
            }
            None => {
                // An empty phrase: C reads a zeroed aTerm[0] (an empty,
                // non-prefix term with no iterator).
                if n_query == 0 {
                    p.writer.append(poslist, off);
                }
            }
        }
    }
    Ok(())
}
