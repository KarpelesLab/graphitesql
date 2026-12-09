//! The MATCH expression parser: `fts5ExprGetToken`, the lemon-generated
//! `sqlite3Fts5Parser` (fts5parse.y — the tables below are lemon's output
//! for that grammar, and the driver is a port of lempar.c as configured
//! there: `YYNOERRORRECOVERY`, a fixed 100-entry stack), and the
//! `sqlite3Fts5Parse*` functions its rules call to build the tree.
//!
//! Using lemon's own tables (rather than a hand-written recursive-descent
//! parser) keeps the accepted language, the reduction order (hence the
//! order in which semantic errors such as `no such column` are found) and
//! the token a syntax error is reported at identical to SQLite's.

use super::super::Fts5Colset;
use super::super::buffer::is_bareword;
use super::super::config::{
    FTS5_DEFAULT_NEARDIST, FTS5_DETAIL_FULL, FTS5_DETAIL_NONE, Fts5Config, dequote,
};
use super::super::tokenize::{FTS5_TOKENIZE_PREFIX, FTS5_TOKENIZE_QUERY};
use super::{
    FTS5_AND, FTS5_CARET, FTS5_COLON, FTS5_COMMA, FTS5_EOF, FTS5_LCP, FTS5_LP, FTS5_MINUS,
    FTS5_NOT, FTS5_OR, FTS5_PLUS, FTS5_RCP, FTS5_RP, FTS5_STAR, FTS5_STRING, FTS5_TERM, Fts5Expr,
    Fts5ExprNearset, Fts5ExprNode, Fts5ExprPhrase, Fts5ExprTerm, SQLITE_FTS5_MAX_EXPR_DEPTH,
    parse_tokenize,
};
use crate::error::{Error, Result};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// `Fts5Token`: `n` bytes at offset `p` of the expression text.
#[derive(Debug, Clone, Copy, Default)]
struct Tok {
    p: usize,
    n: usize,
}

/// The text of `tok` (`%.*s`: clipped to the text).
fn tok_text(z: &[u8], tok: Tok) -> &[u8] {
    let s = tok.p.min(z.len());
    let e = tok.p.saturating_add(tok.n).min(z.len());
    &z[s..e]
}

fn lossy(z: &[u8]) -> String {
    String::from_utf8_lossy(z).into_owned()
}

/// `fts5ExprIsspace`.
fn is_space(t: u8) -> bool {
    t == b' ' || t == b'\t' || t == b'\n' || t == b'\r'
}

/// The parse context (`struct Fts5Parse`) and the objects it builds.
pub(super) struct Parse<'a> {
    /// `pConfig` (`None` only for `sqlite3Fts5ExprAnd`, which builds an
    /// AND node only).
    cfg: Option<&'a Fts5Config>,
    /// `rc` / `zErr`: the first error.
    err: Option<Error>,
    /// The node arena.
    nodes: Vec<Fts5ExprNode>,
    /// The phrase arena (every phrase ever created).
    phrases: Vec<Fts5ExprPhrase>,
    /// `apPhrase` / `nPhrase`: indices in `phrases`.
    ap_phrase: Vec<usize>,
    /// `pExpr`.
    p_expr: Option<usize>,
    /// `bPhraseToAnd`.
    b_phrase_to_and: bool,
}

impl<'a> Parse<'a> {
    fn new(cfg: Option<&'a Fts5Config>, b_phrase_to_and: bool) -> Parse<'a> {
        Parse {
            cfg,
            err: None,
            nodes: Vec::new(),
            phrases: Vec::new(),
            ap_phrase: Vec::new(),
            p_expr: None,
            b_phrase_to_and,
        }
    }

    fn ok(&self) -> bool {
        self.err.is_none()
    }

    /// `sqlite3Fts5ParseError`.
    fn error(&mut self, msg: String) {
        if self.err.is_none() {
            self.err = Some(Error::Error(msg));
        }
    }

    fn e_detail(&self) -> i32 {
        self.cfg.map_or(FTS5_DETAIL_FULL, |c| c.e_detail)
    }

    fn push_node(&mut self, n: Fts5ExprNode) -> usize {
        self.nodes.push(n);
        self.nodes.len() - 1
    }

    /// `fts5ExprGetToken`: the next token of `z` at `*pos`.
    fn get_token(&mut self, z: &[u8], pos: &mut usize) -> (i32, Tok) {
        let at = |i: usize| z.get(i).copied().unwrap_or(0);
        let mut p = *pos;
        while is_space(at(p)) {
            p += 1;
        }
        let mut tok = Tok { p, n: 1 };
        let t = match at(p) {
            b'(' => FTS5_LP,
            b')' => FTS5_RP,
            b'{' => FTS5_LCP,
            b'}' => FTS5_RCP,
            b':' => FTS5_COLON,
            b',' => FTS5_COMMA,
            b'+' => FTS5_PLUS,
            b'*' => FTS5_STAR,
            b'-' => FTS5_MINUS,
            b'^' => FTS5_CARET,
            0 => FTS5_EOF,
            b'"' => {
                let mut z2 = p + 1;
                loop {
                    if at(z2) == b'"' {
                        z2 += 1;
                        if at(z2) != b'"' {
                            break;
                        }
                    }
                    if at(z2) == 0 {
                        self.error(String::from("unterminated string"));
                        *pos = z2;
                        return (FTS5_EOF, tok);
                    }
                    z2 += 1;
                }
                tok.n = z2 - p;
                FTS5_STRING
            }
            c => {
                if !is_bareword(c) {
                    self.error(format!("fts5: syntax error near \"{}\"", c as char));
                    *pos = p;
                    return (FTS5_EOF, tok);
                }
                let mut z2 = p + 1;
                while is_bareword(at(z2)) {
                    z2 += 1;
                }
                tok.n = z2 - p;
                match &z[p..z2] {
                    b"OR" => FTS5_OR,
                    b"NOT" => FTS5_NOT,
                    b"AND" => FTS5_AND,
                    _ => FTS5_STRING,
                }
            }
        };
        *pos = tok.p + tok.n;
        (t, tok)
    }

    // ---- sqlite3Fts5Parse* ----------------------------------------------

    /// `sqlite3Fts5ParseTerm`: tokenize the (possibly quoted) string `tok`
    /// into a new phrase, or onto the end of phrase `append`.
    fn parse_term(
        &mut self,
        z: &[u8],
        append: Option<usize>,
        tok: Tok,
        b_prefix: bool,
    ) -> Option<usize> {
        if !self.ok() {
            return None;
        }
        let cfg = self.cfg?;
        let text = dequote(tok_text(z, tok));
        let flags = FTS5_TOKENIZE_QUERY | if b_prefix { FTS5_TOKENIZE_PREFIX } else { 0 };
        let mut cur = append;
        let b_tokendata = cfg.b_tokendata;
        let rc = {
            let phrases = &mut self.phrases;
            cfg.tokenize(flags, Some(&text), &mut |tflags, token, _, _| {
                parse_tokenize(phrases, &mut cur, b_tokendata, tflags, token);
                Ok(())
            })
        };
        if let Err(e) = rc {
            if self.err.is_none() {
                self.err = Some(e);
            }
            return None;
        }
        let pid = match cur {
            Some(p) => {
                if let Some(t) = self.phrases[p]
                    .a_term
                    .last_mut()
                    .and_then(|c| c.first_mut())
                {
                    t.b_prefix = b_prefix;
                }
                p
            }
            None => {
                // A token or quoted phrase that contains no token
                // characters at all (e.g. MATCH '""').
                self.phrases.push(Fts5ExprPhrase::default());
                self.phrases.len() - 1
            }
        };
        if append.is_none() {
            self.ap_phrase.push(pid);
        } else if let Some(last) = self.ap_phrase.last_mut() {
            *last = pid;
        }
        Some(pid)
    }

    /// `sqlite3Fts5ParseSetCaret`.
    fn set_caret(&mut self, phrase: Option<usize>) {
        if let Some(t) = phrase
            .and_then(|p| self.phrases.get_mut(p))
            .and_then(|ph| ph.a_term.first_mut())
            .and_then(|c| c.first_mut())
        {
            t.b_first = true;
        }
    }

    /// `sqlite3Fts5ParseNearset`.
    fn parse_nearset(
        &mut self,
        near: Option<Fts5ExprNearset>,
        phrase: Option<usize>,
    ) -> Option<Fts5ExprNearset> {
        if !self.ok() {
            return None;
        }
        let mut p_phrase = phrase?;
        let mut ret = near.unwrap_or_default();
        if let Some(&last) = ret.phrases.last() {
            if self.phrases[p_phrase].a_term.is_empty() {
                ret.phrases.pop();
                self.ap_phrase.pop();
                p_phrase = last;
            } else if self.phrases[last].a_term.is_empty() {
                let n = self.ap_phrase.len();
                if n >= 2 {
                    self.ap_phrase[n - 2] = p_phrase;
                }
                self.ap_phrase.pop();
                ret.phrases.pop();
            }
        }
        ret.phrases.push(p_phrase);
        Some(ret)
    }

    /// `sqlite3Fts5ParseNear`.
    fn parse_near(&mut self, z: &[u8], tok: Tok) {
        let t = tok_text(z, tok);
        if t != b"NEAR" {
            self.error(format!("fts5: syntax error near \"{}\"", lossy(t)));
        }
    }

    /// `sqlite3Fts5ParseSetDistance`.
    fn set_distance(&mut self, z: &[u8], near: Option<&mut Fts5ExprNearset>, tok: Tok) {
        let Some(near) = near else {
            return;
        };
        let mut n_near: i32 = 0;
        if tok.n > 0 {
            let t = tok_text(z, tok);
            for &c in t {
                if !c.is_ascii_digit() {
                    self.error(format!("expected integer, got \"{}\"", lossy(t)));
                    return;
                }
                if n_near < 214_748_363 {
                    n_near = n_near * 10 + i32::from(c - b'0');
                }
            }
        } else {
            n_near = FTS5_DEFAULT_NEARDIST;
        }
        near.n_near = n_near;
    }

    /// `sqlite3Fts5ParseColsetInvert`.
    fn colset_invert(&mut self, p: Option<Fts5Colset>) -> Option<Fts5Colset> {
        if !self.ok() {
            return None;
        }
        let p = p?;
        let n_col = self.cfg.map_or(0, |c| c.n_col);
        let mut ret = Fts5Colset::default();
        let mut i_old = 0;
        for i in 0..n_col {
            if i_old >= p.ai_col.len() || p.ai_col[i_old] != i {
                ret.ai_col.push(i);
            } else {
                i_old += 1;
            }
        }
        Some(ret)
    }

    /// `sqlite3Fts5ParseColset`.
    fn parse_colset(
        &mut self,
        z: &[u8],
        colset: Option<Fts5Colset>,
        tok: Tok,
    ) -> Option<Fts5Colset> {
        if !self.ok() {
            return None;
        }
        let cfg = self.cfg?;
        let zc = dequote(tok_text(z, tok));
        let i_col = cfg
            .az_col
            .iter()
            .take(usize::try_from(cfg.n_col).unwrap_or(0))
            .position(|c| c.as_bytes().eq_ignore_ascii_case(&zc));
        match i_col {
            None => {
                self.error(format!("no such column: {}", lossy(&zc)));
                None
            }
            Some(i_col) => {
                // fts5ParseColset
                let i_col = i_col as i32;
                let mut p = colset.unwrap_or_default();
                let mut i = 0;
                while i < p.ai_col.len() {
                    if p.ai_col[i] == i_col {
                        return Some(p);
                    }
                    if p.ai_col[i] > i_col {
                        break;
                    }
                    i += 1;
                }
                p.ai_col.insert(i, i_col);
                Some(p)
            }
        }
    }

    /// `fts5ParseSetColset`.
    fn set_colset_rec(&mut self, id: usize, colset: &Fts5Colset, spare: &mut Option<Fts5Colset>) {
        if !self.ok() {
            return;
        }
        let e_type = self.nodes[id].e_type;
        if e_type == FTS5_STRING || e_type == FTS5_TERM {
            let node = &mut self.nodes[id];
            let Some(near) = node.near.as_mut() else {
                return;
            };
            if let Some(cs) = near.colset.as_mut() {
                // fts5MergeColset: keep the columns also in `colset`.
                let mut i_in = 0;
                let mut i_merge = 0;
                let mut i_out = 0;
                while i_in < cs.ai_col.len() && i_merge < colset.ai_col.len() {
                    let i_diff = cs.ai_col[i_in] - colset.ai_col[i_merge];
                    if i_diff == 0 {
                        cs.ai_col[i_out] = colset.ai_col[i_merge];
                        i_out += 1;
                        i_merge += 1;
                        i_in += 1;
                    } else if i_diff > 0 {
                        i_merge += 1;
                    } else {
                        i_in += 1;
                    }
                }
                cs.ai_col.truncate(i_out);
                if cs.ai_col.is_empty() {
                    node.e_type = FTS5_EOF;
                }
            } else if let Some(c) = spare.take() {
                near.colset = Some(c);
            } else {
                near.colset = Some(colset.clone());
            }
        } else {
            for c in self.nodes[id].children.clone() {
                self.set_colset_rec(c, colset, spare);
            }
        }
    }

    /// `sqlite3Fts5ParseSetColset`.
    fn set_colset(&mut self, node: Option<usize>, colset: Option<Fts5Colset>) {
        if self.e_detail() == FTS5_DETAIL_NONE {
            self.error(String::from(
                "fts5: column queries are not supported (detail=none)",
            ));
        } else if let (Some(id), Some(cs)) = (node, colset) {
            let mut spare = Some(cs.clone());
            self.set_colset_rec(id, &cs, &mut spare);
        }
    }

    /// `fts5ExprAddChildren`.
    fn add_children(&mut self, p: usize, sub: usize) {
        let ii = self.nodes[p].children.len();
        if self.nodes[p].e_type != FTS5_NOT && self.nodes[sub].e_type == self.nodes[p].e_type {
            let kids = core::mem::take(&mut self.nodes[sub].children);
            self.nodes[p].children.extend(kids);
        } else {
            self.nodes[p].children.push(sub);
        }
        let n = self.nodes[p].children.len();
        for k in ii..n {
            let c = self.nodes[p].children[k];
            let h = self.nodes[c].i_height + 1;
            if h > self.nodes[p].i_height {
                self.nodes[p].i_height = h;
            }
        }
    }

    /// `fts5ParsePhraseToAnd`: turn the phrase `a + b + c` into
    /// `a AND b AND c` (LIKE / GLOB on trigram tables with detail!=full).
    fn phrase_to_and(&mut self, near: Fts5ExprNearset) -> Option<usize> {
        let src = *near.phrases.first()?;
        let n_term = self.phrases[src].a_term.len();
        self.ap_phrase.pop();
        let mut children = Vec::with_capacity(n_term);
        for ii in 0..n_term {
            let (term, nq) = {
                let t = &self.phrases[src].a_term[ii][0];
                (t.term.clone(), t.n_query_term)
            };
            self.phrases.push(Fts5ExprPhrase {
                node: 0,
                poslist: Vec::new(),
                a_term: alloc::vec![alloc::vec![Fts5ExprTerm {
                    term,
                    n_query_term: nq,
                    ..Default::default()
                }]],
            });
            let pid = self.phrases.len() - 1;
            self.ap_phrase.push(pid);
            let ns = self.parse_nearset(None, Some(pid));
            let child = self.parse_node(FTS5_STRING, None, None, ns);
            children.push(child);
        }
        if !self.ok() {
            return None;
        }
        let children: Vec<usize> = children.into_iter().flatten().collect();
        Some(self.push_node(Fts5ExprNode {
            e_type: FTS5_AND,
            i_height: 1,
            children,
            ..Default::default()
        }))
    }

    /// `sqlite3Fts5ParseNode`.
    fn parse_node(
        &mut self,
        e_type: i32,
        left: Option<usize>,
        right: Option<usize>,
        near: Option<Fts5ExprNearset>,
    ) -> Option<usize> {
        if !self.ok() {
            return None;
        }
        if e_type == FTS5_STRING && near.is_none() {
            return None;
        }
        if e_type != FTS5_STRING && left.is_none() {
            return right;
        }
        if e_type != FTS5_STRING && right.is_none() {
            return left;
        }
        if e_type == FTS5_STRING {
            let near = near?;
            let first = *near.phrases.first()?;
            if self.b_phrase_to_and && self.phrases[first].a_term.len() > 1 {
                return self.phrase_to_and(near);
            }
            // fts5ExprAssignXNext
            let ph0 = &self.phrases[first];
            let mut t = FTS5_STRING;
            if near.phrases.len() == 1
                && ph0.a_term.len() == 1
                && ph0.a_term[0].len() == 1
                && !ph0.a_term[0][0].b_first
            {
                t = FTS5_TERM;
            }
            let id = self.nodes.len();
            for &ip in &near.phrases {
                self.phrases[ip].node = id;
                if self.phrases[ip].a_term.is_empty() {
                    t = FTS5_EOF;
                }
            }
            if self.e_detail() != FTS5_DETAIL_FULL {
                let ph = &self.phrases[first];
                if near.phrases.len() != 1
                    || ph.a_term.len() > 1
                    || ph.a_term.first().is_some_and(|c| c[0].b_first)
                {
                    let what = if near.phrases.len() == 1 {
                        "phrase"
                    } else {
                        "NEAR"
                    };
                    self.error(format!(
                        "fts5: {what} queries are not supported (detail!=full)"
                    ));
                    return None;
                }
            }
            Some(self.push_node(Fts5ExprNode {
                e_type: t,
                near: Some(near),
                ..Default::default()
            }))
        } else {
            let (l, r) = (left?, right?);
            let id = self.push_node(Fts5ExprNode {
                e_type,
                ..Default::default()
            });
            self.add_children(id, l);
            self.add_children(id, r);
            if self.nodes[id].i_height > SQLITE_FTS5_MAX_EXPR_DEPTH {
                self.error(format!(
                    "fts5 expression tree is too large (maximum depth {SQLITE_FTS5_MAX_EXPR_DEPTH})"
                ));
                return None;
            }
            Some(id)
        }
    }

    /// The number of phrases of the subtree `id` (`pNear->nPhrase` for a
    /// STRING node).
    fn subtree_phrases(&self, id: usize) -> usize {
        let n = &self.nodes[id];
        match &n.near {
            Some(near) => near.phrases.len(),
            None => n.children.iter().map(|&c| self.subtree_phrases(c)).sum(),
        }
    }

    /// `sqlite3Fts5ParseImplicitAnd`.
    fn implicit_and(&mut self, left: Option<usize>, right: Option<usize>) -> Option<usize> {
        if !self.ok() {
            return None;
        }
        let (Some(l), Some(r)) = (left, right) else {
            return self.parse_node(FTS5_AND, left, right, None);
        };
        let p_prev = if self.nodes[l].e_type == FTS5_AND {
            *self.nodes[l].children.last()?
        } else {
            l
        };
        if self.nodes[r].e_type == FTS5_EOF {
            self.ap_phrase.pop();
            Some(l)
        } else if self.nodes[p_prev].e_type == FTS5_EOF {
            let ret = if p_prev == l {
                r
            } else {
                if let Some(last) = self.nodes[l].children.last_mut() {
                    *last = r;
                }
                l
            };
            let n_right = self.subtree_phrases(r);
            if let Some(i) = self.ap_phrase.len().checked_sub(1 + n_right) {
                self.ap_phrase.remove(i);
            }
            Some(ret)
        } else {
            self.parse_node(FTS5_AND, Some(l), Some(r), None)
        }
    }

    /// Build the [`Fts5Expr`] rooted at `root`: the phrases in `apPhrase`
    /// order, the nodes reachable from the root.
    fn finish(mut self, root: usize) -> Fts5Expr {
        let mut map = alloc::vec![usize::MAX; self.phrases.len()];
        let mut phrases: Vec<Fts5ExprPhrase> = Vec::with_capacity(self.ap_phrase.len());
        for &pid in &self.ap_phrase {
            if pid < map.len() && map[pid] == usize::MAX {
                map[pid] = phrases.len();
                phrases.push(core::mem::take(&mut self.phrases[pid]));
            }
        }
        let mut nodes: Vec<Fts5ExprNode> = Vec::new();
        let new_root = copy_node(&mut self, root, &mut map, &mut phrases, &mut nodes);
        Fts5Expr {
            nodes,
            root: new_root,
            b_desc: false,
            phrases,
        }
    }
}

/// Move node `id` (and its subtree) of the parse arena into `nodes`,
/// remapping phrase indices with `map`.
fn copy_node(
    ps: &mut Parse<'_>,
    id: usize,
    map: &mut Vec<usize>,
    phrases: &mut Vec<Fts5ExprPhrase>,
    nodes: &mut Vec<Fts5ExprNode>,
) -> usize {
    let mut n = core::mem::take(&mut ps.nodes[id]);
    let children = core::mem::take(&mut n.children);
    let new_id = nodes.len();
    nodes.push(Fts5ExprNode::default());
    if let Some(near) = n.near.as_mut() {
        for ip in near.phrases.iter_mut() {
            if *ip >= map.len() {
                continue;
            }
            if map[*ip] == usize::MAX {
                // Not in apPhrase (cannot happen): keep it reachable.
                map[*ip] = phrases.len();
                phrases.push(core::mem::take(&mut ps.phrases[*ip]));
            }
            *ip = map[*ip];
            phrases[*ip].node = new_id;
        }
    }
    let mut kids = Vec::with_capacity(children.len());
    for c in children {
        kids.push(copy_node(ps, c, map, phrases, nodes));
    }
    n.children = kids;
    nodes[new_id] = n;
    new_id
}

// ---- the lemon parser ---------------------------------------------------

/// `YYNOCODE`.
const YYNOCODE: u8 = 27;
/// `YYSTACKDEPTH`.
const YYSTACKDEPTH: usize = 100;
/// `YYNSTATE`.
#[allow(dead_code)]
const YYNSTATE: u8 = 35;
/// `YY_MAX_SHIFT`.
const YY_MAX_SHIFT: u8 = 34;
/// `YY_MIN_SHIFTREDUCE`.
const YY_MIN_SHIFTREDUCE: u8 = 52;
/// `YY_MAX_SHIFTREDUCE`.
const YY_MAX_SHIFTREDUCE: u8 = 79;
/// `YY_ERROR_ACTION`.
const YY_ERROR_ACTION: u8 = 80;
/// `YY_ACCEPT_ACTION`.
const YY_ACCEPT_ACTION: u8 = 81;
/// `YY_MIN_REDUCE`.
const YY_MIN_REDUCE: u8 = 83;

/// `yy_action`.
const YY_ACTION: [u8; 105] = [
    81, 20, 96, 6, 28, 99, 98, 26, 26, 18, //
    96, 6, 28, 17, 98, 56, 26, 19, 96, 6, //
    28, 14, 98, 14, 26, 31, 92, 96, 6, 28, //
    108, 98, 25, 26, 21, 96, 6, 28, 78, 98, //
    58, 26, 29, 96, 6, 28, 107, 98, 22, 26, //
    24, 16, 12, 11, 1, 13, 13, 24, 16, 23, //
    11, 33, 34, 13, 97, 8, 27, 32, 98, 7, //
    26, 3, 4, 5, 3, 4, 5, 3, 83, 4, //
    5, 3, 63, 5, 3, 62, 12, 2, 86, 13, //
    9, 30, 10, 10, 54, 57, 75, 78, 78, 53, //
    57, 15, 82, 82, 71,
];

/// `yy_lookahead`.
const YY_LOOKAHEAD: [u8; 121] = [
    16, 17, 18, 19, 20, 22, 22, 24, 24, 17, //
    18, 19, 20, 7, 22, 9, 24, 17, 18, 19, //
    20, 9, 22, 9, 24, 13, 17, 18, 19, 20, //
    26, 22, 24, 24, 17, 18, 19, 20, 15, 22, //
    9, 24, 17, 18, 19, 20, 26, 22, 21, 24, //
    6, 7, 9, 9, 10, 12, 12, 6, 7, 21, //
    9, 24, 25, 12, 18, 5, 20, 14, 22, 5, //
    24, 3, 1, 2, 3, 1, 2, 3, 0, 1, //
    2, 3, 11, 2, 3, 11, 9, 10, 5, 12, //
    23, 24, 10, 10, 8, 9, 9, 15, 15, 8, //
    9, 9, 27, 27, 11, 27, 27, 27, 27, 27, //
    27, 27, 27, 27, 27, 27, 27, 27, 27, 27, //
    27,
];

/// `yy_shift_ofst`.
const YY_SHIFT_OFST: [u8; 35] = [
    44, 44, 44, 44, 44, 44, 51, 77, 43, 12, //
    14, 83, 82, 14, 23, 23, 31, 31, 71, 74, //
    78, 81, 86, 91, 6, 53, 53, 60, 64, 68, //
    53, 87, 92, 53, 93,
];

/// `yy_reduce_ofst`.
const YY_REDUCE_OFST: [i8; 18] = [
    -16, -8, 0, 9, 17, 25, 46, -17, -17, 37, //
    67, 4, 4, 8, 4, 20, 27, 38,
];

/// `yy_default`.
const YY_DEFAULT: [u8; 35] = [
    80, 80, 80, 80, 80, 80, 95, 80, 80, 105, //
    80, 110, 110, 80, 110, 110, 80, 80, 80, 80, //
    80, 91, 80, 80, 80, 101, 100, 80, 80, 90, //
    103, 80, 80, 104, 80,
];

/// `yyRuleInfoLhs`.
const YY_RULE_INFO_LHS: [u8; 28] = [
    16, 20, 20, 20, 20, 21, 21, 17, 17, 17, 17, 17, 17, 19, 19, 18, 18, 22, 22, 22, 23, 23, 25, 25,
    24, 24, 26, 26,
];

/// `yyRuleInfoNRhs` (negated: the number of right-hand-side symbols).
const YY_RULE_INFO_NRHS: [u8; 28] = [
    1, 4, 3, 1, 2, 2, 1, 3, 3, 3, 5, 3, 1, 1, 2, 1, 3, 1, 2, 5, 1, 2, 0, 2, 4, 2, 1, 0,
];

/// `YYMINORTYPE`: the semantic value of a stack entry.
#[derive(Debug, Default)]
enum Minor {
    #[default]
    None,
    /// `yy0`: a token.
    Tok(Tok),
    /// `yy4`: `star_opt`.
    Int(bool),
    /// `yy11`: `colset` / `colsetlist`.
    Colset(Option<Fts5Colset>),
    /// `yy24`: `expr` / `exprlist` / `cnearset`.
    Node(Option<usize>),
    /// `yy46`: `nearset` / `nearphrases`.
    Near(Option<Fts5ExprNearset>),
    /// `yy53`: `phrase`.
    Phrase(Option<usize>),
}

impl Minor {
    fn tok(self) -> Tok {
        match self {
            Minor::Tok(t) => t,
            _ => Tok::default(),
        }
    }
    fn int(self) -> bool {
        matches!(self, Minor::Int(true))
    }
    fn colset(self) -> Option<Fts5Colset> {
        match self {
            Minor::Colset(c) => c,
            _ => None,
        }
    }
    fn node(self) -> Option<usize> {
        match self {
            Minor::Node(n) => n,
            _ => None,
        }
    }
    fn near(self) -> Option<Fts5ExprNearset> {
        match self {
            Minor::Near(n) => n,
            _ => None,
        }
    }
    fn phrase(self) -> Option<usize> {
        match self {
            Minor::Phrase(p) => p,
            _ => None,
        }
    }
}

/// `yyStackEntry`.
#[derive(Debug)]
struct YyEntry {
    stateno: u8,
    #[allow(dead_code)]
    major: u8,
    minor: Minor,
}

/// `yyParser`.
struct Parser {
    stack: Vec<YyEntry>,
}

/// `yy_find_shift_action`.
fn find_shift_action(look: u8, stateno: u8) -> u8 {
    if stateno > YY_MAX_SHIFT {
        return stateno;
    }
    let i = usize::from(YY_SHIFT_OFST[usize::from(stateno)]) + usize::from(look);
    if YY_LOOKAHEAD.get(i).copied() != Some(look) {
        return YY_DEFAULT[usize::from(stateno)];
    }
    YY_ACTION.get(i).copied().unwrap_or(YY_ERROR_ACTION)
}

/// `yy_find_reduce_action`.
fn find_reduce_action(stateno: u8, look: u8) -> u8 {
    let Some(&ofst) = YY_REDUCE_OFST.get(usize::from(stateno)) else {
        return YY_ERROR_ACTION;
    };
    let i = i32::from(ofst) + i32::from(look);
    usize::try_from(i)
        .ok()
        .and_then(|i| YY_ACTION.get(i))
        .copied()
        .unwrap_or(YY_ERROR_ACTION)
}

impl Parser {
    /// `sqlite3Fts5ParserAlloc` + `sqlite3Fts5ParserInit`.
    fn new() -> Parser {
        let mut stack = Vec::with_capacity(16);
        stack.push(YyEntry {
            stateno: 0,
            major: 0,
            minor: Minor::None,
        });
        Parser { stack }
    }

    /// `yyStackOverflow`.
    fn stack_overflow(&mut self, ps: &mut Parse<'_>) {
        self.stack.truncate(1);
        ps.error(String::from("fts5: parser stack overflow"));
    }

    /// `yy_shift`.
    fn shift(&mut self, ps: &mut Parse<'_>, mut new_state: u8, major: u8, minor: Tok) {
        // yytos++; overflow when beyond yystack[YYSTACKDEPTH-1].
        if self.stack.len() > YYSTACKDEPTH - 1 {
            self.stack_overflow(ps);
            return;
        }
        if new_state > YY_MAX_SHIFT {
            new_state += YY_MIN_REDUCE - YY_MIN_SHIFTREDUCE;
        }
        self.stack.push(YyEntry {
            stateno: new_state,
            major,
            minor: Minor::Tok(minor),
        });
    }

    /// `yy_reduce`: reduce by rule `ruleno`; returns the next action.
    fn reduce(&mut self, ps: &mut Parse<'_>, z: &[u8], ruleno: usize) -> u8 {
        let nrhs = usize::from(YY_RULE_INFO_NRHS[ruleno]);
        let goto = YY_RULE_INFO_LHS[ruleno];
        let n = self.stack.len();
        // The right-hand side values (yymsp[-nrhs+1] .. yymsp[0]); never
        // the bottom entry.
        let base = n.saturating_sub(nrhs).max(1);
        let mut rhs: Vec<Minor> = self.stack.drain(base..).map(|e| e.minor).collect();
        while rhs.len() < nrhs {
            rhs.insert(0, Minor::None);
        }
        let mut take = |i: usize| core::mem::take(&mut rhs[i]);
        let lhs = match ruleno {
            // input ::= expr
            0 => {
                ps.p_expr = take(0).node();
                Minor::None
            }
            // colset ::= MINUS LCP colsetlist RCP
            1 => Minor::Colset(ps.colset_invert(take(2).colset())),
            // colset ::= LCP colsetlist RCP
            2 => Minor::Colset(take(1).colset()),
            // colset ::= STRING
            3 => Minor::Colset(ps.parse_colset(z, None, take(0).tok())),
            // colset ::= MINUS STRING
            4 => {
                let c = ps.parse_colset(z, None, take(1).tok());
                Minor::Colset(ps.colset_invert(c))
            }
            // colsetlist ::= colsetlist STRING
            5 => {
                let y = take(0).colset();
                Minor::Colset(ps.parse_colset(z, y, take(1).tok()))
            }
            // colsetlist ::= STRING
            6 => Minor::Colset(ps.parse_colset(z, None, take(0).tok())),
            // expr ::= expr AND|OR|NOT expr
            7..=9 => {
                let op = [FTS5_AND, FTS5_OR, FTS5_NOT][ruleno - 7];
                let x = take(0).node();
                let y = take(2).node();
                Minor::Node(ps.parse_node(op, x, y, None))
            }
            // expr ::= colset COLON LP expr RP
            10 => {
                let x = take(0).colset();
                let y = take(3).node();
                ps.set_colset(y, x);
                Minor::Node(y)
            }
            // expr ::= LP expr RP
            11 => Minor::Node(take(1).node()),
            // expr ::= exprlist; exprlist ::= cnearset
            12 | 13 => Minor::Node(take(0).node()),
            // exprlist ::= exprlist cnearset
            14 => {
                let x = take(0).node();
                let y = take(1).node();
                Minor::Node(ps.implicit_and(x, y))
            }
            // cnearset ::= nearset
            15 => Minor::Node(ps.parse_node(FTS5_STRING, None, None, take(0).near())),
            // cnearset ::= colset COLON nearset
            16 => {
                let x = take(0).colset();
                let a = ps.parse_node(FTS5_STRING, None, None, take(2).near());
                ps.set_colset(a, x);
                Minor::Node(a)
            }
            // nearset ::= phrase
            17 => Minor::Near(ps.parse_nearset(None, take(0).phrase())),
            // nearset ::= CARET phrase
            18 => {
                let y = take(1).phrase();
                ps.set_caret(y);
                Minor::Near(ps.parse_nearset(None, y))
            }
            // nearset ::= STRING LP nearphrases neardist_opt RP
            19 => {
                ps.parse_near(z, take(0).tok());
                let mut y = take(2).near();
                ps.set_distance(z, y.as_mut(), take(3).tok());
                Minor::Near(y)
            }
            // nearphrases ::= phrase
            20 => Minor::Near(ps.parse_nearset(None, take(0).phrase())),
            // nearphrases ::= nearphrases phrase
            21 => {
                let x = take(0).near();
                Minor::Near(ps.parse_nearset(x, take(1).phrase()))
            }
            // neardist_opt ::=
            22 => Minor::Tok(Tok { p: 0, n: 0 }),
            // neardist_opt ::= COMMA STRING
            23 => Minor::Tok(take(1).tok()),
            // phrase ::= phrase PLUS STRING star_opt
            24 => {
                let x = take(0).phrase();
                let t = take(2).tok();
                let s = take(3).int();
                Minor::Phrase(ps.parse_term(z, x, t, s))
            }
            // phrase ::= STRING star_opt
            25 => {
                let t = take(0).tok();
                let s = take(1).int();
                Minor::Phrase(ps.parse_term(z, None, t, s))
            }
            // star_opt ::= STAR
            26 => Minor::Int(true),
            // star_opt ::= (empty)
            _ => Minor::Int(false),
        };
        let stateno = self.stack.last().map_or(0, |e| e.stateno);
        let act = find_reduce_action(stateno, goto);
        self.stack.push(YyEntry {
            stateno: act,
            major: goto,
            minor: lhs,
        });
        act
    }

    /// `sqlite3Fts5Parser`: feed one token.
    fn parse(&mut self, ps: &mut Parse<'_>, z: &[u8], major: u8, minor: Tok) {
        let mut act = self.stack.last().map_or(0, |e| e.stateno);
        loop {
            act = find_shift_action(major, act);
            if act >= YY_MIN_REDUCE {
                let ruleno = usize::from(act - YY_MIN_REDUCE);
                if ruleno >= YY_RULE_INFO_LHS.len() {
                    // Not a rule (cannot happen with these tables).
                    ps.error(format!(
                        "fts5: syntax error near \"{}\"",
                        lossy(tok_text(z, minor))
                    ));
                    break;
                }
                // Check that the stack is large enough to grow by a single
                // entry if the RHS of the rule is empty.
                if YY_RULE_INFO_NRHS[ruleno] == 0 && self.stack.len() > YYSTACKDEPTH - 1 {
                    self.stack_overflow(ps);
                    break;
                }
                act = self.reduce(ps, z, ruleno);
            } else if act <= YY_MAX_SHIFTREDUCE {
                self.shift(ps, act, major, minor);
                break;
            } else if act == YY_ACCEPT_ACTION {
                self.stack.pop();
                return;
            } else {
                // YY_ERROR_ACTION (YYNOERRORRECOVERY): report, drop the
                // token.
                ps.error(format!(
                    "fts5: syntax error near \"{}\"",
                    lossy(tok_text(z, minor))
                ));
                break;
            }
        }
    }
}

/// The expression text as C sees it: up to the first 0x00.
fn c_str(z: &[u8]) -> &[u8] {
    match z.iter().position(|&b| b == 0) {
        Some(i) => &z[..i],
        None => z,
    }
}

/// `sqlite3Fts5ExprNew`.
pub(super) fn expr_new(
    cfg: &Fts5Config,
    b_phrase_to_and: bool,
    i_col: i32,
    z_expr: &[u8],
) -> Result<Fts5Expr> {
    let z = c_str(z_expr);
    let mut ps = Parse::new(Some(cfg), b_phrase_to_and);
    let mut parser = Parser::new();
    let mut pos = 0usize;
    loop {
        let (t, tok) = ps.get_token(z, &mut pos);
        // Token codes are 0..=15 (< YYNOCODE).
        let major = u8::try_from(t).unwrap_or(YYNOCODE);
        parser.parse(&mut ps, z, major, tok);
        if !ps.ok() || t == FTS5_EOF {
            break;
        }
    }

    // If the LHS of the MATCH expression was a user column, apply the
    // implicit column-filter.
    if ps.ok() && i_col < cfg.n_col {
        let cs = Fts5Colset {
            ai_col: alloc::vec![i_col],
        };
        let e = ps.p_expr;
        ps.set_colset(e, Some(cs));
    }

    if let Some(e) = ps.err.take() {
        return Err(e);
    }
    match ps.p_expr {
        Some(root) => Ok(ps.finish(root)),
        None => Err(Error::Error(String::from("fts5: syntax error near \"\""))),
    }
}

/// `sqlite3Fts5ExprAnd` for two expressions.
pub(super) fn expr_and(p1: Fts5Expr, p2: Fts5Expr) -> Result<Fts5Expr> {
    let mut ps = Parse::new(None, false);
    let n_ph2 = p2.phrases.len();
    let n_nodes1 = p1.nodes.len();
    // The phrases of p2 come first, then those of p1.
    let mut phrases = p2.phrases;
    for ph in phrases.iter_mut() {
        ph.node += n_nodes1;
    }
    // The nodes of p1 keep their indices.
    phrases.extend(p1.phrases);
    let mut nodes = p1.nodes;
    for n in nodes.iter_mut() {
        if let Some(near) = n.near.as_mut() {
            for ip in near.phrases.iter_mut() {
                *ip += n_ph2;
            }
        }
    }
    for mut n in p2.nodes {
        for c in n.children.iter_mut() {
            *c += n_nodes1;
        }
        nodes.push(n);
    }
    ps.ap_phrase = (0..phrases.len()).collect();
    ps.phrases = phrases;
    ps.nodes = nodes;
    let b_desc = p1.b_desc;
    let root = ps.parse_node(FTS5_AND, Some(p1.root), Some(p2.root + n_nodes1), None);
    match (ps.err.is_none(), root) {
        (true, Some(root)) => {
            let mut e = ps.finish(root);
            e.b_desc = b_desc;
            Ok(e)
        }
        _ => Err(Error::Error(String::from("SQL logic error"))),
    }
}
