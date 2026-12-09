//! fts3_tokenize_vtab.c: the `fts3tokenize` module, a read-only virtual
//! table over the tokens of an `input` string:
//!
//! ```sql
//! CREATE VIRTUAL TABLE tok USING fts3tokenize(porter);
//! SELECT token, start, end, position FROM tok WHERE input = 'some text';
//! ```
//!
//! `xCreate` is `xConnect`, so the module is also eponymous
//! (`SELECT … FROM fts3tokenize WHERE input = …` uses `simple`).

use super::tokenizer::{
    Fts3Token, Fts3Tokenizer, Fts3TokenizerCursor, create_tokenizer_raw, dequote, mem_text,
    tokenizer_exists,
};
use crate::error::{Error, Result};
use crate::vm::codegen::vtab::*;
use crate::vm::vdbe::mem::Mem;
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// The module definition.
pub(crate) const FTS3TOKENIZE_MODULE: VtabModuleDef = VtabModuleDef {
    name: "fts3tokenize",
    x_connect: fts3tok_connect,
    b_constraint: false,
    e_vtab_risk: SQLITE_VTABRISK_NORMAL,
};

/// `FTS3_TOK_SCHEMA`.
const FTS3_TOK_SCHEMA: &str = "CREATE TABLE x(input, token, start, end, position)";

/// `Fts3tokTable`.
#[derive(Debug)]
pub(crate) struct Fts3tokTable {
    /// `pTok`.
    tok: Rc<dyn Fts3Tokenizer>,
}

/// `fts3tokConnectMethod`: the arguments, dequoted, are the tokenizer name
/// (default `simple`) and its arguments.
pub(crate) fn fts3tok_connect(a: &VtabArgs<'_>) -> Result<VtabConnect> {
    // fts3tokDequoteArray.
    let az: Vec<Vec<u8>> = a.args.iter().map(|s| dequote(s.as_bytes())).collect();
    let z_module: &[u8] = match az.first() {
        Some(m) => m,
        None => b"simple",
    };
    // fts3tokQueryTokenizer: the name as a C string (strlen).
    let z_module = match z_module.iter().position(|&c| c == 0) {
        Some(i) => &z_module[..i],
        None => z_module,
    };
    if !tokenizer_exists(z_module) {
        return Err(Error::Error(format!(
            "unknown tokenizer: {}",
            String::from_utf8_lossy(z_module)
        )));
    }
    let args: Vec<&[u8]> = az.iter().skip(1).map(|v| v.as_slice()).collect();
    match create_tokenizer_raw(z_module, &args) {
        Some(Ok(tok)) => Ok(VtabConnect::new(
            String::from(FTS3_TOK_SCHEMA),
            Box::new(Fts3tokTable { tok }),
        )),
        // xCreate failed without a message.
        _ => Err(Error::Error(format!(
            "vtable constructor failed: {}",
            a.z_tab
        ))),
    }
}

/// The eponymous `fts3tokenize` table (no arguments).
pub(crate) fn fts3tok_eponymous(z_name: &str) -> Option<VtabConnect> {
    fts3tok_connect(&VtabArgs {
        z_module: z_name,
        z_tab: z_name,
        args: &[],
        i_db: 0,
        schema: None,
    })
    .ok()
}

impl VtabModule for Fts3tokTable {
    /// `fts3tokBestIndexMethod`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let n = info.a_constraint.len();
        if info.a_constraint_usage.len() < n {
            info.a_constraint_usage
                .resize(n, IndexConstraintUsage::default());
        }
        for i in 0..n {
            let c = info.a_constraint[i];
            if c.usable && c.i_column == 0 && c.op == SQLITE_INDEX_CONSTRAINT_EQ {
                info.idx_num = 1;
                info.a_constraint_usage[i].argv_index = 1;
                info.a_constraint_usage[i].omit = true;
                info.estimated_cost = 1.0;
                return Ok(BEST_INDEX_OK);
            }
        }
        info.idx_num = 0;
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(Fts3tokCursor {
            tok: Rc::clone(&self.tok),
            state: None,
        }))
    }
}

/// The tokenization in progress: the input copy and every token already
/// produced up to the current one.
struct TokState {
    /// `zInput` (`nByte` bytes; `xColumn` reads it as a C string).
    z_input: Vec<u8>,
    /// The tokens of `z_input`, produced eagerly (the tokenizer cursor
    /// borrows the input, which the state owns).
    tokens: Vec<Fts3Token>,
    /// Index of the current token in `tokens` (`iRowid - 1`).
    i: usize,
}

/// `Fts3tokCursor`.
struct Fts3tokCursor {
    tok: Rc<dyn Fts3Tokenizer>,
    /// `None` once reset (EOF: `zToken == 0`).
    state: Option<TokState>,
}

impl VtabCursor for Fts3tokCursor {
    /// `fts3tokFilterMethod`.
    fn filter(
        &mut self,
        _ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        self.state = None;
        if idx_num != 1 {
            // rc = SQLITE_ERROR without a message.
            return Err(Error::Error(String::from("SQL logic error")));
        }
        let z_input = argv.first().and_then(mem_text).unwrap_or_default();
        let mut tokens = Vec::new();
        {
            let mut c: Box<dyn Fts3TokenizerCursor + '_> = self.tok.open(&z_input)?;
            let mut t = Fts3Token::default();
            while c.next(&mut t)? {
                tokens.push(t.clone());
            }
        }
        if tokens.is_empty() {
            return Ok(());
        }
        self.state = Some(TokState {
            z_input,
            tokens,
            i: 0,
        });
        Ok(())
    }

    /// `fts3tokNextMethod`.
    fn next(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        if let Some(s) = &mut self.state {
            s.i += 1;
            if s.i >= s.tokens.len() {
                self.state = None;
            }
        }
        Ok(())
    }

    /// `fts3tokEofMethod`.
    fn eof(&self) -> bool {
        self.state.is_none()
    }

    /// `fts3tokColumnMethod`.
    fn column(&mut self, _ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        let Some(s) = &self.state else {
            return Ok(());
        };
        let t = &s.tokens[s.i];
        match i {
            0 => {
                let z = &s.z_input;
                let n = z.iter().position(|&c| c == 0).unwrap_or(z.len());
                out.set_str(&z[..n]);
            }
            1 => out.set_str(&t.token),
            2 => out.set_int(i64::from(t.i_start)),
            3 => out.set_int(i64::from(t.i_end)),
            _ => out.set_int(i64::from(t.i_pos)),
        }
        Ok(())
    }

    /// `fts3tokRowidMethod`.
    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(match &self.state {
            Some(s) => s.i as i64 + 1,
            None => 0,
        })
    }
}
