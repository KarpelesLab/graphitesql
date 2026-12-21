//! fts3_expr.c: the MATCH expression parser, standard query syntax (the
//! oracle is not built with `SQLITE_ENABLE_FTS3_PARENTHESIS`), the
//! rebalancing of AND/OR trees and the depth limit.
//!
//! The tree (`Fts3Expr` nodes linked by `pParent` / `pLeft` / `pRight`)
//! lives in an arena ([`ExprTree`]); links are node indices. The nodes
//! also carry the evaluation state of fts3.c ([`super::eval`]).

use super::segment::MultiSegReader;
use super::tokenizer::{Fts3Token, Fts3Tokenizer};
use super::write::open_tokenizer;
use super::*;
use crate::error::{Error, Result};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// `SQLITE_FTS3_DEFAULT_NEAR_PARAM`.
const SQLITE_FTS3_DEFAULT_NEAR_PARAM: i32 = 10;
/// `sqlite3_fts3_enable_parentheses` (standard query syntax).
const ENABLE_PARENTHESES: bool = false;
/// `SQLITE_MAX_EXPR_DEPTH`.
const SQLITE_MAX_EXPR_DEPTH: i32 = 1000;

/// Where a phrase's current position list lives (`Fts3Doclist.pList`).
#[derive(Debug, Clone)]
pub(crate) enum PList {
    /// Within the phrase's full doclist (`aAll`), at this offset.
    All(usize),
    /// A buffer of its own (`bFreeList`, or a copy of an incremental
    /// list), followed by zero padding.
    Own(Vec<u8>),
    /// A copy of the list a single-token incremental phrase reads straight
    /// out of a segment's node buffer (`sqlite3Fts3MsrIncrNext()` hands
    /// out a pointer into `aNode`): `(copy, iIdx of the segment, offset in
    /// its node)`. Edits to the list (`fts3EvalNearTrim()`) are mirrored
    /// into the node, where C makes them, so a restarted query sees them.
    Seg(Vec<u8>, i32, usize),
}

/// `struct Fts3Doclist`.
#[derive(Debug, Default, Clone)]
pub(crate) struct Fts3Doclist {
    /// `aAll` / `nAll` (`None`: NULL).
    pub a_all: Option<Vec<u8>>,
    /// `pNextDocid` (offset in `a_all`).
    pub p_next_docid: Option<usize>,
    /// `iDocid`.
    pub i_docid: i64,
    /// `pList` (`None`: NULL).
    pub p_list: Option<PList>,
    /// `nList`.
    pub n_list: usize,
}

impl Fts3Doclist {
    /// `nAll`.
    pub fn n_all(&self) -> usize {
        self.a_all.as_ref().map_or(0, Vec::len)
    }
    /// The buffer and offset of `pList`.
    pub fn list(&self) -> Option<(&[u8], usize)> {
        match &self.p_list {
            None => None,
            Some(PList::All(o)) => Some((self.a_all.as_deref().unwrap_or(&[]), *o)),
            Some(PList::Own(v) | PList::Seg(v, ..)) => Some((v, 0)),
        }
    }
    /// A copy of `pList[0..nList]` followed by zero padding.
    pub fn list_copy(&self) -> Option<Vec<u8>> {
        self.list().map(|(b, o)| {
            let mut v: Vec<u8> = (0..self.n_list).map(|i| at(b, o + i)).collect();
            v.extend_from_slice(&[0; FTS3_BUFFER_PADDING]);
            v
        })
    }
    /// `memset(pList, 0, nList)`.
    pub fn zero_list(&mut self) {
        let n = self.n_list;
        match &mut self.p_list {
            None => {}
            Some(PList::All(o)) => {
                let o = *o;
                if let Some(a) = self.a_all.as_mut() {
                    let e = (o + n).min(a.len());
                    for b in &mut a[o.min(e)..e] {
                        *b = 0;
                    }
                }
            }
            Some(PList::Own(v) | PList::Seg(v, ..)) => {
                let e = n.min(v.len());
                for b in &mut v[..e] {
                    *b = 0;
                }
            }
        }
    }
    /// Overwrite `pList` with `out` (in place, as the C code writes over
    /// the list).
    pub fn write_list(&mut self, out: &[u8]) {
        match &mut self.p_list {
            None => {}
            Some(PList::All(o)) => {
                let o = *o;
                if let Some(a) = self.a_all.as_mut() {
                    for (i, &b) in out.iter().enumerate() {
                        if o + i < a.len() {
                            a[o + i] = b;
                        } else {
                            a.push(b);
                        }
                    }
                }
            }
            Some(PList::Own(v) | PList::Seg(v, ..)) => {
                for (i, &b) in out.iter().enumerate() {
                    if i < v.len() {
                        v[i] = b;
                    } else {
                        v.push(b);
                    }
                }
            }
        }
    }
}

/// `struct Fts3PhraseToken`.
#[derive(Debug, Default, Clone)]
pub(crate) struct Fts3PhraseToken {
    /// `z` / `n`.
    pub z: Vec<u8>,
    /// `isPrefix`.
    pub is_prefix: bool,
    /// `bFirst`.
    pub b_first: bool,
    /// `pDeferred` (index in the cursor's deferred tokens).
    pub deferred: Option<usize>,
    /// `pSegcsr`.
    pub segcsr: Option<MultiSegReader>,
}

/// `struct Fts3Phrase`.
#[derive(Debug, Default, Clone)]
pub(crate) struct Fts3Phrase {
    /// `doclist`.
    pub doclist: Fts3Doclist,
    /// `bIncr`.
    pub b_incr: bool,
    /// `iDoclistToken`.
    pub i_doclist_token: i32,
    /// `pOrPoslist` (offset in `doclist.a_all`).
    pub p_or_poslist: Option<usize>,
    /// `iOrDocid`.
    pub i_or_docid: i64,
    /// `iColumn`.
    pub i_column: i32,
    /// `aToken` (`nToken` is its length).
    pub a_token: Vec<Fts3PhraseToken>,
}

impl Fts3Phrase {
    /// `nToken`.
    pub fn n_token(&self) -> i32 {
        self.a_token.len() as i32
    }
    /// After an in-place edit of the first `n` bytes of `pList`: when the
    /// list is the one C points at inside a segment's node buffer
    /// ([`PList::Seg`]), make the same edit there.
    pub fn mirror_list(&mut self, n: usize) {
        let Some(PList::Seg(v, i_idx, off)) = &self.doclist.p_list else {
            return;
        };
        let (i_idx, off) = (*i_idx, *off);
        let bytes: Vec<u8> = (0..n).map(|i| at(v, i)).collect();
        if let Some(c) = self.a_token.first_mut().and_then(|t| t.segcsr.as_mut())
            && let Some(seg) = c.ap_segment.iter_mut().find(|s| s.i_idx == i_idx)
        {
            seg.write_node(off, &bytes);
        }
    }
}

/// `struct Fts3Expr`.
#[derive(Debug, Default, Clone)]
pub(crate) struct Fts3Expr {
    /// `eType`.
    pub e_type: i32,
    /// `nNear`.
    pub n_near: i32,
    /// `pParent`.
    pub parent: Option<usize>,
    /// `pLeft`.
    pub left: Option<usize>,
    /// `pRight`.
    pub right: Option<usize>,
    /// `pPhrase`.
    pub phrase: Option<Fts3Phrase>,
    /// `iDocid`.
    pub i_docid: i64,
    /// `bEof`.
    pub b_eof: bool,
    /// `bStart`.
    pub b_start: bool,
    /// `bDeferred`.
    pub b_deferred: bool,
    /// `iPhrase`.
    pub i_phrase: i32,
    /// `aMI`.
    pub a_mi: Option<Vec<u32>>,
}

/// An expression tree: the arena and its root.
#[derive(Debug, Default, Clone)]
pub(crate) struct ExprTree {
    /// The nodes (unreachable ones are left behind by rebalancing).
    pub nodes: Vec<Fts3Expr>,
    /// The root node.
    pub root: Option<usize>,
}

impl ExprTree {
    fn add(&mut self, e: Fts3Expr) -> usize {
        self.nodes.push(e);
        self.nodes.len() - 1
    }
    /// The phrase of node `i`.
    pub fn phrase(&self, i: usize) -> &Fts3Phrase {
        self.nodes[i].phrase.as_ref().expect("phrase")
    }
    /// The phrase of node `i`, mutably.
    pub fn phrase_mut(&mut self, i: usize) -> &mut Fts3Phrase {
        self.nodes[i].phrase.as_mut().expect("phrase")
    }
}

/// `ParseContext`.
struct ParseContext<'a> {
    tokenizer: &'a dyn Fts3Tokenizer,
    i_langid: i32,
    az_col: &'a [String],
    b_fts4: bool,
    i_default_col: i32,
    is_not: bool,
    n_nest: i32,
}

/// The outcome of a parsing step (`SQLITE_OK` / `SQLITE_DONE` /
/// `SQLITE_ERROR` / another error).
enum Step {
    Ok,
    Done,
}

/// The parse failure codes (`SQLITE_ERROR` → "malformed MATCH
/// expression", `SQLITE_TOOBIG` → too deep), or a tokenizer error.
enum PErr {
    Syntax,
    TooBig,
    Other(Error),
}

impl From<Error> for PErr {
    fn from(e: Error) -> PErr {
        PErr::Other(e)
    }
}

/// `fts3isspace`.
fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// `findBarredChar`.
fn find_barred_char(z: &[u8], n: usize) -> Option<usize> {
    (0..n).find(|&i| {
        let c = at(z, i);
        c == b'"' || (ENABLE_PARENTHESES && (c == b'(' || c == b')'))
    })
}

/// `getNextToken`: a single-token phrase from `z[..n]`.
fn get_next_token(
    pp: &mut ParseContext<'_>,
    tree: &mut ExprTree,
    i_col: i32,
    z: &[u8],
    n: usize,
) -> core::result::Result<(Option<usize>, usize), PErr> {
    let mut consumed = n;
    let mut ret = None;
    let input = &z[..n.min(z.len())];
    let mut csr = open_tokenizer(pp.tokenizer, pp.i_langid, input)?;
    let mut tok = Fts3Token::default();
    if csr.next(&mut tok)? {
        let i_end0 = tok.i_end as usize;
        if let Some(b) = find_barred_char(z, i_end0) {
            drop(csr);
            return get_next_token(pp, tree, i_col, z, b);
        }
        let mut i_start = tok.i_start as usize;
        let mut i_end = i_end0;
        let mut t = Fts3PhraseToken {
            z: tok.token.clone(),
            ..Fts3PhraseToken::default()
        };
        if i_end < n && at(z, i_end) == b'*' {
            t.is_prefix = true;
            i_end += 1;
        }
        loop {
            if !ENABLE_PARENTHESES && i_start > 0 && at(z, i_start - 1) == b'-' {
                pp.is_not = true;
                i_start -= 1;
            } else if pp.b_fts4 && i_start > 0 && at(z, i_start - 1) == b'^' {
                t.b_first = true;
                i_start -= 1;
            } else {
                break;
            }
        }
        ret = Some(tree.add(Fts3Expr {
            e_type: FTSQUERY_PHRASE,
            phrase: Some(Fts3Phrase {
                i_column: i_col,
                a_token: alloc::vec![t],
                ..Fts3Phrase::default()
            }),
            ..Fts3Expr::default()
        }));
        consumed = i_end;
    } else if n > 0
        && let Some(b) = find_barred_char(z, n)
    {
        consumed = b;
    }
    Ok((ret, consumed))
}

/// `getNextString`: a quoted phrase.
fn get_next_string(
    pp: &mut ParseContext<'_>,
    tree: &mut ExprTree,
    input: &[u8],
) -> core::result::Result<usize, PErr> {
    let mut csr = open_tokenizer(pp.tokenizer, pp.i_langid, input)?;
    let mut tokens = Vec::new();
    let mut tok = Fts3Token::default();
    while csr.next(&mut tok)? {
        let i_end = tok.i_end as usize;
        let i_begin = tok.i_start as usize;
        tokens.push(Fts3PhraseToken {
            z: tok.token.clone(),
            is_prefix: i_end < input.len() && input[i_end] == b'*',
            b_first: i_begin > 0 && at(input, i_begin - 1) == b'^',
            ..Fts3PhraseToken::default()
        });
    }
    Ok(tree.add(Fts3Expr {
        e_type: FTSQUERY_PHRASE,
        phrase: Some(Fts3Phrase {
            i_column: pp.i_default_col,
            a_token: tokens,
            ..Fts3Phrase::default()
        }),
        ..Fts3Expr::default()
    }))
}

/// `getNextNode`: `(step, node, bytes consumed)`.
fn get_next_node(
    pp: &mut ParseContext<'_>,
    tree: &mut ExprTree,
    z: &[u8],
    n: usize,
) -> core::result::Result<(Step, Option<usize>, usize), PErr> {
    struct Kw {
        z: &'static [u8],
        paren_only: bool,
        e_type: i32,
    }
    const KEYWORDS: [Kw; 4] = [
        Kw {
            z: b"OR",
            paren_only: false,
            e_type: FTSQUERY_OR,
        },
        Kw {
            z: b"AND",
            paren_only: true,
            e_type: FTSQUERY_AND,
        },
        Kw {
            z: b"NOT",
            paren_only: true,
            e_type: FTSQUERY_NOT,
        },
        Kw {
            z: b"NEAR",
            paren_only: false,
            e_type: FTSQUERY_NEAR,
        },
    ];
    pp.is_not = false;
    let mut off = 0usize;
    let mut n_input = n;
    while n_input > 0 && is_space(at(z, off)) {
        n_input -= 1;
        off += 1;
    }
    if n_input == 0 {
        return Ok((Step::Done, None, 0));
    }
    let zi = &z[off..];
    for kw in &KEYWORDS {
        if kw.paren_only && !ENABLE_PARENTHESES {
            continue;
        }
        let n_kw = kw.z.len();
        if n_input >= n_kw && &zi[..n_kw] == kw.z {
            let mut n_near = SQLITE_FTS3_DEFAULT_NEAR_PARAM;
            let mut n_key = n_kw;
            if kw.e_type == FTSQUERY_NEAR && at(zi, 4) == b'/' && at(zi, 5).is_ascii_digit() {
                // sqlite3Fts3ReadInt returns -1 (and leaves nNear) on
                // overflow.
                if let Some((v, k)) = read_int(zi, n_key + 1) {
                    n_key += 1 + k;
                    n_near = v.min(1_000_000_000);
                }
            }
            let c_next = at(zi, n_key);
            if is_space(c_next) || c_next == b'"' || c_next == b'(' || c_next == b')' || c_next == 0
            {
                let node = tree.add(Fts3Expr {
                    e_type: kw.e_type,
                    n_near,
                    ..Fts3Expr::default()
                });
                return Ok((Step::Ok, Some(node), off + n_key));
            }
        }
    }
    if zi[0] == b'"' {
        let mut ii = 1;
        while ii < n_input && zi[ii] != b'"' {
            ii += 1;
        }
        let consumed = off + ii + 1;
        if ii == n_input {
            return Err(PErr::Syntax);
        }
        let node = get_next_string(pp, tree, &zi[1..ii])?;
        return Ok((Step::Ok, Some(node), consumed));
    }
    if ENABLE_PARENTHESES {
        if zi[0] == b'(' {
            pp.n_nest += 1;
            if pp.n_nest > SQLITE_MAX_EXPR_DEPTH {
                return Err(PErr::Syntax);
            }
            let (node, n_consumed) = expr_parse(pp, tree, &zi[1..], n_input - 1)?;
            return Ok((Step::Ok, node, off + 1 + n_consumed));
        } else if zi[0] == b')' {
            pp.n_nest -= 1;
            return Ok((Step::Done, None, off + 1));
        }
    }
    let mut i_col = pp.i_default_col;
    let mut i_col_len = 0usize;
    for (ii, z_str) in pp.az_col.iter().enumerate() {
        let s = z_str.as_bytes();
        let n_str = s.len();
        if n_input > n_str && at(zi, n_str) == b':' && strnicmp_eq(s, zi, n_str) {
            i_col = ii as i32;
            i_col_len = off + n_str + 1;
            break;
        }
    }
    let (node, consumed) = get_next_token(pp, tree, i_col, &z[i_col_len..], n - i_col_len)?;
    Ok((Step::Ok, node, consumed + i_col_len))
}

/// `sqlite3Fts3ReadInt`: the decimal integer at `z[i..]` and its length
/// (`None` when it overflows 0x7FFFFFFF: the C function returns -1).
pub(crate) fn read_int(z: &[u8], i: usize) -> Option<(i32, usize)> {
    let mut v: u64 = 0;
    let mut k = 0;
    while at(z, i + k).is_ascii_digit() {
        v = v * 10 + u64::from(at(z, i + k) - b'0');
        if v > 0x7FFF_FFFF {
            return None;
        }
        k += 1;
    }
    Some((v as i32, k))
}

/// `opPrecedence`.
fn op_precedence(e: &Fts3Expr) -> i32 {
    if ENABLE_PARENTHESES {
        e.e_type
    } else if e.e_type == FTSQUERY_NEAR {
        1
    } else if e.e_type == FTSQUERY_OR {
        2
    } else {
        3
    }
}

/// `insertBinaryOperator`.
fn insert_binary_operator(tree: &mut ExprTree, head: &mut Option<usize>, prev: usize, new: usize) {
    let mut split = prev;
    while let Some(par) = tree.nodes[split].parent {
        if op_precedence(&tree.nodes[par]) <= op_precedence(&tree.nodes[new]) {
            split = par;
        } else {
            break;
        }
    }
    if let Some(par) = tree.nodes[split].parent {
        tree.nodes[par].right = Some(new);
        tree.nodes[new].parent = Some(par);
    } else {
        *head = Some(new);
    }
    tree.nodes[new].left = Some(split);
    tree.nodes[split].parent = Some(new);
}

/// `fts3ExprParse`: `(root, bytes consumed)`.
fn expr_parse(
    pp: &mut ParseContext<'_>,
    tree: &mut ExprTree,
    z: &[u8],
    n: usize,
) -> core::result::Result<(Option<usize>, usize), PErr> {
    let mut ret: Option<usize> = None;
    let mut prev: Option<usize> = None;
    let mut not_branch: Option<usize> = None;
    let mut n_in = n;
    let mut off = 0usize;
    let mut is_require_phrase = true;
    loop {
        let (step, node, n_byte) = get_next_node(pp, tree, &z[off..], n_in)?;
        if let Step::Done = step {
            break;
        }
        if let Some(mut p) = node {
            if !ENABLE_PARENTHESES && tree.nodes[p].e_type == FTSQUERY_PHRASE && pp.is_not {
                // An implicit NOT operator.
                let not = tree.add(Fts3Expr {
                    e_type: FTSQUERY_NOT,
                    right: Some(p),
                    ..Fts3Expr::default()
                });
                tree.nodes[p].parent = Some(not);
                if let Some(nb) = not_branch {
                    tree.nodes[not].left = Some(nb);
                    tree.nodes[nb].parent = Some(not);
                }
                not_branch = Some(not);
                match prev {
                    Some(pv) => p = pv,
                    None => {
                        prev = None;
                        n_in -= n_byte;
                        off += n_byte;
                        continue;
                    }
                }
            } else {
                let e_type = tree.nodes[p].e_type;
                let is_phrase = e_type == FTSQUERY_PHRASE || tree.nodes[p].left.is_some();
                if !is_phrase && is_require_phrase {
                    return Err(PErr::Syntax);
                }
                if is_phrase && !is_require_phrase {
                    let and = tree.add(Fts3Expr {
                        e_type: FTSQUERY_AND,
                        ..Fts3Expr::default()
                    });
                    insert_binary_operator(tree, &mut ret, prev.expect("prev"), and);
                    prev = Some(and);
                }
                if let Some(pv) = prev
                    && ((e_type == FTSQUERY_NEAR
                        && !is_phrase
                        && tree.nodes[pv].e_type != FTSQUERY_PHRASE)
                        || (e_type != FTSQUERY_PHRASE
                            && is_phrase
                            && tree.nodes[pv].e_type == FTSQUERY_NEAR))
                {
                    return Err(PErr::Syntax);
                }
                if is_phrase {
                    if ret.is_some() {
                        let pv = prev.expect("prev");
                        tree.nodes[pv].right = Some(p);
                        tree.nodes[p].parent = Some(pv);
                    } else {
                        ret = Some(p);
                    }
                } else {
                    insert_binary_operator(tree, &mut ret, prev.expect("prev"), p);
                }
                is_require_phrase = !is_phrase;
            }
            prev = Some(p);
        }
        n_in -= n_byte;
        off += n_byte;
    }
    if ret.is_some() && is_require_phrase {
        return Err(PErr::Syntax);
    }
    if !ENABLE_PARENTHESES && let Some(nb) = not_branch {
        match ret {
            None => return Err(PErr::Syntax),
            Some(r) => {
                let mut it = nb;
                while let Some(l) = tree.nodes[it].left {
                    it = l;
                }
                tree.nodes[it].left = Some(r);
                tree.nodes[r].parent = Some(it);
                ret = Some(nb);
            }
        }
    }
    Ok((ret, n - n_in))
}

/// `fts3ExprCheckDepth`.
fn check_depth(
    tree: &ExprTree,
    p: Option<usize>,
    n_max_depth: i32,
) -> core::result::Result<(), PErr> {
    if let Some(i) = p {
        if n_max_depth < 0 {
            return Err(PErr::TooBig);
        }
        check_depth(tree, tree.nodes[i].left, n_max_depth - 1)?;
        check_depth(tree, tree.nodes[i].right, n_max_depth - 1)?;
    }
    Ok(())
}

/// `fts3ExprBalance`.
fn balance(
    tree: &mut ExprTree,
    pp: &mut Option<usize>,
    n_max_depth: i32,
) -> core::result::Result<(), PErr> {
    let Some(mut root) = *pp else {
        return Ok(());
    };
    let e_type = tree.nodes[root].e_type;
    if n_max_depth == 0 {
        return Err(PErr::Syntax);
    }
    if e_type == FTSQUERY_AND || e_type == FTSQUERY_OR {
        let n = n_max_depth as usize;
        let mut ap_leaf: Vec<Option<usize>> = alloc::vec![None; n];
        let mut free: Option<usize> = None;
        // The left-most leaf of the tree of eType nodes.
        let mut p = root;
        while tree.nodes[p].e_type == e_type {
            p = tree.nodes[p].left.expect("left");
        }
        let mut root_opt = Some(root);
        loop {
            let parent = tree.nodes[p].parent;
            tree.nodes[p].parent = None;
            match parent {
                Some(par) => tree.nodes[par].left = None,
                None => root_opt = None,
            }
            let mut sub = Some(p);
            balance(tree, &mut sub, n_max_depth - 1)?;
            let mut pv = sub;
            let mut i_lvl = 0;
            while let Some(x) = pv {
                if i_lvl >= n {
                    break;
                }
                match ap_leaf[i_lvl] {
                    None => {
                        ap_leaf[i_lvl] = Some(x);
                        pv = None;
                    }
                    Some(l) => {
                        let f = free.expect("free node");
                        tree.nodes[f].left = Some(l);
                        tree.nodes[f].right = Some(x);
                        tree.nodes[l].parent = Some(f);
                        tree.nodes[x].parent = Some(f);
                        free = tree.nodes[f].parent;
                        tree.nodes[f].parent = None;
                        pv = Some(f);
                        ap_leaf[i_lvl] = None;
                    }
                }
                i_lvl += 1;
            }
            if pv.is_some() {
                return Err(PErr::TooBig);
            }
            let Some(par) = parent else { break };
            // The next leaf.
            let mut q = tree.nodes[par].right.expect("right");
            while tree.nodes[q].e_type == e_type {
                q = tree.nodes[q].left.expect("left");
            }
            p = q;
            // Remove par from the original tree.
            let pr = tree.nodes[par].right.expect("right");
            let pp_ = tree.nodes[par].parent;
            tree.nodes[pr].parent = pp_;
            match pp_ {
                Some(g) => tree.nodes[g].left = Some(pr),
                None => root_opt = Some(pr),
            }
            tree.nodes[par].parent = free;
            free = Some(par);
        }
        let _ = root_opt;
        let mut pv: Option<usize> = None;
        for leaf in ap_leaf.iter().take(n) {
            if let Some(l) = *leaf {
                match pv {
                    None => {
                        tree.nodes[l].parent = None;
                        pv = Some(l);
                    }
                    Some(x) => {
                        let f = free.expect("free node");
                        tree.nodes[f].right = Some(x);
                        tree.nodes[f].left = Some(l);
                        tree.nodes[l].parent = Some(f);
                        tree.nodes[x].parent = Some(f);
                        free = tree.nodes[f].parent;
                        tree.nodes[f].parent = None;
                        pv = Some(f);
                    }
                }
            }
        }
        root = pv.expect("root");
        *pp = Some(root);
    } else if e_type == FTSQUERY_NOT {
        let mut left = tree.nodes[root].left;
        let mut right = tree.nodes[root].right;
        tree.nodes[root].left = None;
        tree.nodes[root].right = None;
        if let Some(l) = left {
            tree.nodes[l].parent = None;
        }
        if let Some(r) = right {
            tree.nodes[r].parent = None;
        }
        balance(tree, &mut left, n_max_depth - 1)?;
        balance(tree, &mut right, n_max_depth - 1)?;
        tree.nodes[root].left = left;
        tree.nodes[root].right = right;
        if let Some(l) = left {
            tree.nodes[l].parent = Some(root);
        }
        if let Some(r) = right {
            tree.nodes[r].parent = Some(root);
        }
    }
    Ok(())
}

/// `sqlite3Fts3ExprParse`: parse MATCH query `z` (`None`: NULL, no
/// expression).
#[allow(clippy::too_many_arguments)]
pub(crate) fn expr_parse_top(
    tokenizer: &dyn Fts3Tokenizer,
    i_langid: i32,
    az_col: &[String],
    b_fts4: bool,
    i_default_col: i32,
    z: Option<&[u8]>,
) -> Result<Option<ExprTree>> {
    let Some(z) = z else {
        return Ok(None);
    };
    // z is a C string (n = strlen(z)).
    let n = z.iter().position(|&c| c == 0).unwrap_or(z.len());
    let zz = &z[..n];
    let mut pp = ParseContext {
        tokenizer,
        i_langid,
        az_col,
        b_fts4,
        i_default_col,
        is_not: false,
        n_nest: 0,
    };
    let mut tree = ExprTree::default();
    let r = (|| -> core::result::Result<(), PErr> {
        let (root, _) = expr_parse(&mut pp, &mut tree, zz, n)?;
        if pp.n_nest != 0 {
            return Err(PErr::Syntax);
        }
        let mut root = root;
        if root.is_some() {
            balance(&mut tree, &mut root, SQLITE_FTS3_MAX_EXPR_DEPTH)?;
            check_depth(&tree, root, SQLITE_FTS3_MAX_EXPR_DEPTH)?;
        }
        tree.root = root;
        Ok(())
    })();
    match r {
        Ok(()) => Ok(tree.root.map(|_| tree)),
        Err(PErr::TooBig) => Err(Error::Error(format!(
            "FTS expression tree is too large (maximum depth {SQLITE_FTS3_MAX_EXPR_DEPTH})"
        ))),
        Err(PErr::Syntax) => Err(Error::Error(format!(
            "malformed MATCH expression: [{}]",
            String::from_utf8_lossy(zz)
        ))),
        Err(PErr::Other(e)) => Err(e),
    }
}

/// `sqlite3Fts3ExprIterate`: call `f(node, iPhrase)` on each phrase,
/// left to right; stops at the first error.
pub(crate) fn expr_iterate<F>(tree: &ExprTree, root: Option<usize>, f: &mut F) -> Result<()>
where
    F: FnMut(usize, i32) -> Result<()>,
{
    let mut i_phrase = 0;
    iterate_inner(tree, root, &mut i_phrase, f)
}

fn iterate_inner<F>(
    tree: &ExprTree,
    node: Option<usize>,
    i_phrase: &mut i32,
    f: &mut F,
) -> Result<()>
where
    F: FnMut(usize, i32) -> Result<()>,
{
    let Some(i) = node else {
        return Ok(());
    };
    let e = &tree.nodes[i];
    if e.e_type != FTSQUERY_PHRASE {
        iterate_inner(tree, e.left, i_phrase, f)?;
        if e.e_type != FTSQUERY_NOT {
            iterate_inner(tree, e.right, i_phrase, f)?;
        }
        Ok(())
    } else {
        let k = *i_phrase;
        *i_phrase += 1;
        f(i, k)
    }
}
