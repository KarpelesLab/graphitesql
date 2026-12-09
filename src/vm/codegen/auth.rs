//! The authorizer (auth.c): `sqlite3AuthCheck`, `sqlite3AuthReadCol`,
//! `sqlite3AuthRead` and the authorization context
//! (`sqlite3AuthContextPush` / `Pop`).
//!
//! The code generators call these at the points the C code does, so the
//! callback sees SQLite's exact sequence of actions while a statement is
//! prepared. An `SQLITE_IGNORE` answer to a column read makes the column a
//! NULL (`pExpr->op = TK_NULL`); to a statement-level action it abandons the
//! statement's code generation without an error; `SQLITE_DENY` fails the
//! statement with `not authorized` (`access to tbl.col is prohibited` for a
//! read).

use super::Parse;
use crate::error::{Error, Result};
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use core::cell::{Cell, RefCell};

/// `SQLITE_OK`.
pub const SQLITE_OK: i32 = 0;
/// `SQLITE_DENY`.
pub const SQLITE_DENY: i32 = 1;
/// `SQLITE_IGNORE`.
pub const SQLITE_IGNORE: i32 = 2;

/// The authorizer action codes (`SQLITE_CREATE_INDEX` …).
#[allow(missing_docs)]
pub mod action {
    pub const CREATE_INDEX: i32 = 1;
    pub const CREATE_TABLE: i32 = 2;
    pub const CREATE_TEMP_INDEX: i32 = 3;
    pub const CREATE_TEMP_TABLE: i32 = 4;
    pub const CREATE_TEMP_TRIGGER: i32 = 5;
    pub const CREATE_TEMP_VIEW: i32 = 6;
    pub const CREATE_TRIGGER: i32 = 7;
    pub const CREATE_VIEW: i32 = 8;
    pub const DELETE: i32 = 9;
    pub const DROP_INDEX: i32 = 10;
    pub const DROP_TABLE: i32 = 11;
    pub const DROP_TEMP_INDEX: i32 = 12;
    pub const DROP_TEMP_TABLE: i32 = 13;
    pub const DROP_TEMP_TRIGGER: i32 = 14;
    pub const DROP_TEMP_VIEW: i32 = 15;
    pub const DROP_TRIGGER: i32 = 16;
    pub const DROP_VIEW: i32 = 17;
    pub const INSERT: i32 = 18;
    pub const PRAGMA: i32 = 19;
    pub const READ: i32 = 20;
    pub const SELECT: i32 = 21;
    pub const TRANSACTION: i32 = 22;
    pub const UPDATE: i32 = 23;
    pub const ATTACH: i32 = 24;
    pub const DETACH: i32 = 25;
    pub const ALTER_TABLE: i32 = 26;
    pub const REINDEX: i32 = 27;
    pub const ANALYZE: i32 = 28;
    pub const CREATE_VTABLE: i32 = 29;
    pub const DROP_VTABLE: i32 = 30;
    pub const FUNCTION: i32 = 31;
    pub const SAVEPOINT: i32 = 32;
    pub const RECURSIVE: i32 = 33;
}

/// The callback signature of `sqlite3_set_authorizer`: action code, the two
/// action arguments, the database name and the trigger / view context.
pub type AuthFn = dyn FnMut(i32, Option<&str>, Option<&str>, Option<&str>, Option<&str>) -> i32;

/// `db->xAuth`: the connection's authorizer while a statement is prepared.
/// Remembers whether it answered `SQLITE_IGNORE` (the legacy engine, should
/// it end up running the statement, approximates that answer).
#[derive(Clone)]
pub struct Authorizer {
    cb: Rc<RefCell<Box<AuthFn>>>,
    ignored: Rc<Cell<bool>>,
}

impl core::fmt::Debug for Authorizer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Authorizer")
    }
}

impl Authorizer {
    /// Wrap a callback.
    pub fn new(cb: Box<AuthFn>) -> Authorizer {
        Authorizer {
            cb: Rc::new(RefCell::new(cb)),
            ignored: Rc::new(Cell::new(false)),
        }
    }

    /// An authorizer that allows everything (a dry run of the code
    /// generator: same code, no callback).
    pub fn allow_all() -> Authorizer {
        Authorizer::new(Box::new(|_, _, _, _, _| SQLITE_OK))
    }

    /// Whether some call was answered `SQLITE_IGNORE`.
    pub fn ignored(&self) -> bool {
        self.ignored.get()
    }

    /// The callback back, once no parse holds this authorizer any more.
    pub fn into_inner(self) -> Option<Box<AuthFn>> {
        Rc::try_unwrap(self.cb).ok().map(RefCell::into_inner)
    }

    fn call(
        &self,
        code: i32,
        a1: Option<&str>,
        a2: Option<&str>,
        a3: Option<&str>,
        ctx: Option<&str>,
    ) -> i32 {
        // A callback cannot prepare statements on this connection, so it is
        // never re-entered.
        let rc = match self.cb.try_borrow_mut() {
            Ok(mut cb) => cb(code, a1, a2, a3, ctx),
            Err(_) => SQLITE_OK,
        };
        if rc == SQLITE_IGNORE {
            self.ignored.set(true);
        }
        rc
    }
}

/// The authorizer state of a [`Parse`].
#[derive(Debug, Clone, Default)]
pub struct AuthParse {
    /// `db->xAuth` (`None`: no authorizer).
    pub x_auth: Option<Authorizer>,
    /// `zAuthContext`: the innermost trigger or view being coded.
    pub z_auth_context: Option<String>,
}

/// `sqliteAuthBadReturnCode`.
fn sqlite_auth_bad_return_code(p: &mut Parse) {
    p.error_msg(String::from("authorizer malfunction"));
}

/// `sqlite3AuthCheck`: consult the authorizer about action `code`. Returns
/// `SQLITE_OK`, `SQLITE_IGNORE` or `SQLITE_DENY` (the error message is then
/// set on the parse).
pub fn sqlite3_auth_check(
    p: &mut Parse,
    code: i32,
    a1: Option<&str>,
    a2: Option<&str>,
    a3: Option<&str>,
) -> i32 {
    let Some(auth) = p.auth.x_auth.clone() else {
        return SQLITE_OK;
    };
    let mut rc = auth.call(code, a1, a2, a3, p.auth.z_auth_context.as_deref());
    if rc == SQLITE_DENY {
        p.error_msg(String::from("not authorized"));
    } else if rc != SQLITE_OK && rc != SQLITE_IGNORE {
        rc = SQLITE_DENY;
        sqlite_auth_bad_return_code(p);
    }
    rc
}

/// [`sqlite3_auth_check`] in the shape of the C idiom
/// `if( sqlite3AuthCheck(...) ) goto exit;`: `Ok(true)` to go on,
/// `Ok(false)` when the action is ignored (the caller abandons the
/// statement without an error), `Err` when it is denied.
pub fn auth_check(
    p: &mut Parse,
    code: i32,
    a1: Option<&str>,
    a2: Option<&str>,
    a3: Option<&str>,
) -> Result<bool> {
    match sqlite3_auth_check(p, code, a1, a2, a3) {
        SQLITE_OK => Ok(true),
        SQLITE_IGNORE => Ok(false),
        _ => Err(auth_error(p)),
    }
}

/// The error of a denied action (the message the parse recorded).
pub fn auth_error(p: &Parse) -> Error {
    Error::Error(
        p.z_err_msg
            .clone()
            .unwrap_or_else(|| String::from("not authorized")),
    )
}

/// `sqlite3AuthReadCol`: may column `z_col` of table `z_tab` of database
/// `i_db` be read?
pub fn sqlite3_auth_read_col(p: &mut Parse, z_tab: &str, z_col: &str, i_db: i32) -> i32 {
    let Some(auth) = p.auth.x_auth.clone() else {
        return SQLITE_OK;
    };
    let z_db = String::from(p.db_name(i_db));
    let rc = auth.call(
        action::READ,
        Some(z_tab),
        Some(z_col),
        Some(&z_db),
        p.auth.z_auth_context.as_deref(),
    );
    if rc == SQLITE_DENY {
        let mut z = format!("{z_tab}.{z_col}");
        if p.n_db() > 2 || i_db != 0 {
            z = format!("{z_db}.{z}");
        }
        p.error_msg(format!("access to {z} is prohibited"));
    } else if rc != SQLITE_IGNORE && rc != SQLITE_OK {
        sqlite_auth_bad_return_code(p);
    }
    rc
}

/// `sqlite3AuthContextPush`: make `ctx` the context of the actions
/// authorized until the matching [`sqlite3_auth_context_pop`]. Returns the
/// previous context.
pub fn sqlite3_auth_context_push(p: &mut Parse, ctx: Option<&str>) -> Option<String> {
    if p.auth.x_auth.is_none() {
        return p.auth.z_auth_context.clone();
    }
    core::mem::replace(&mut p.auth.z_auth_context, ctx.map(String::from))
}

/// `sqlite3AuthContextPop`.
pub fn sqlite3_auth_context_pop(p: &mut Parse, saved: Option<String>) {
    if p.auth.x_auth.is_some() {
        p.auth.z_auth_context = saved;
    }
}
