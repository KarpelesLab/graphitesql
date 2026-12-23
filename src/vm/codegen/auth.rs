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
use alloc::vec::Vec;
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
/// Records its answers, which the connection replays when it compiles the
/// statement again to run it.
#[derive(Clone)]
pub struct Authorizer {
    cb: Rc<RefCell<Box<AuthFn>>>,
    ignored: Rc<Cell<bool>>,
    /// A virtual table's constructor failed while the statement was
    /// compiled ([`set_connect_failed`](Self::set_connect_failed)).
    connect_failed: Rc<Cell<bool>>,
    /// Every call made and its answer, in order (see [`Authorizer::answers`]).
    log: Rc<RefCell<Vec<AuthAnswer>>>,
}

/// One authorizer call and its answer: `(action, arg1, arg2, database,
/// answer)`.
pub type AuthAnswer = (i32, Option<String>, Option<String>, Option<String>, i32);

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
            connect_failed: Rc::new(Cell::new(false)),
            log: Rc::new(RefCell::new(Vec::new())),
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

    /// The calls made so far and their answers, in order.
    pub fn answers(&self) -> Vec<AuthAnswer> {
        self.log.borrow().clone()
    }

    /// The same callback with a log of its own: the authorizer of a
    /// statement a virtual table's constructor prepares while the outer
    /// statement is compiled (its answers are not the outer statement's).
    pub fn sibling(&self) -> Authorizer {
        Authorizer {
            cb: Rc::clone(&self.cb),
            ignored: Rc::new(Cell::new(false)),
            connect_failed: Rc::new(Cell::new(false)),
            log: Rc::new(RefCell::new(Vec::new())),
        }
    }

    /// Record that a virtual table's constructor failed during the compile
    /// (`sqlite3VtabCallConnect`): the prepare fails with its error.
    pub fn set_connect_failed(&self) {
        self.connect_failed.set(true);
    }

    /// Whether a virtual table's constructor failed during the compile.
    pub fn connect_failed(&self) -> bool {
        self.connect_failed.get()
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
        let own = |s: Option<&str>| s.map(String::from);
        self.log
            .borrow_mut()
            .push((code, own(a1), own(a2), own(a3), rc));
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
    /// The next [`auth_select`] is already made: the caller prepared the
    /// SELECT itself, after the check `sqlite3Select` makes before
    /// `sqlite3SelectPrep` ([`auth_select_before_prep`]).
    pub select_checked: bool,
    /// The compile connects the virtual tables it resolves
    /// (`sqlite3VtabCallConnect`): a module's constructor prepares its
    /// internal statements now, consulting the authorizer (see
    /// [`VtabModule::connect_prepare`](super::vtab::VtabModule::connect_prepare)).
    /// Off for a compile that replays the answers of an earlier one.
    pub connect_hook: bool,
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

/// The `SQLITE_SELECT` check at the top of `sqlite3Select`. `Ok(false)`:
/// ignored (`sqlite3Select` returns without coding anything).
pub fn auth_select(p: &mut Parse) -> Result<bool> {
    if core::mem::take(&mut p.auth.select_checked) {
        return Ok(true);
    }
    auth_check(p, action::SELECT, None, None, None)
}

/// The `SQLITE_SELECT` check of `sqlite3Select` for a caller that prepares
/// the SELECT (`sqlite3SelectPrep`, which C runs inside `sqlite3Select`
/// right after the check) before calling `sqlite3_select`: made now, and
/// skipped by that call.
pub fn auth_select_before_prep(p: &mut Parse) -> Result<bool> {
    let ok = auth_check(p, action::SELECT, None, None, None)?;
    p.auth.select_checked = ok;
    Ok(ok)
}

/// `sqlite3AuthCheck(pParse, code, a1, a2, db->aDb[i_db].zDbSName)` in the
/// `goto cleanup` idiom of [`auth_check`].
pub fn auth_check_db(
    p: &mut Parse,
    code: i32,
    a1: &str,
    a2: Option<&str>,
    i_db: i32,
) -> Result<bool> {
    if p.auth.x_auth.is_none() {
        return Ok(true);
    }
    let z_db = String::from(p.db_name(i_db));
    auth_check(p, code, Some(a1), a2, Some(&z_db))
}

/// Run `f` with no authorizer (`db->xAuth = 0` around it, as
/// `sqlite3ViewGetColumnNames` and the ALTER TABLE checks do).
pub fn without_auth<T>(p: &mut Parse, f: impl FnOnce(&mut Parse) -> T) -> T {
    let saved = p.auth.x_auth.take();
    let r = f(p);
    p.auth.x_auth = saved;
    r
}

/// Run `f` with `ctx` as the authorization context
/// ([`sqlite3_auth_context_push`] / [`sqlite3_auth_context_pop`]).
pub fn with_auth_context<T>(
    p: &mut Parse,
    ctx: Option<&str>,
    f: impl FnOnce(&mut Parse) -> T,
) -> T {
    let saved = sqlite3_auth_context_push(p, ctx);
    let r = f(p);
    sqlite3_auth_context_pop(p, saved);
    r
}

/// The `SQLITE_READ` of a FROM table none of whose columns is used, with an
/// empty column name (`sqlite3Select`, tag-select-0410).
pub fn auth_unused_table(p: &mut Parse, it: &super::tree::SrcItem) -> Result<()> {
    if p.auth.x_auth.is_none() || it.col_used != 0 || it.z_name.is_empty() {
        return Ok(());
    }
    let z_db = match it.fixed_schema {
        Some(i_db) => Some(String::from(p.db_name(i_db))),
        None if it.p_select.is_some() => None,
        None => it.z_database.clone(),
    };
    let z_name = it.z_name.clone();
    match sqlite3_auth_check(p, action::READ, Some(&z_name), Some(""), z_db.as_deref()) {
        SQLITE_DENY => Err(auth_error(p)),
        _ => Ok(()),
    }
}

/// The `SQLITE_SELECT` check of a subquery `flattenSubquery` merges into
/// its parent, under the subquery's name (`z_name`, empty for none).
pub fn auth_flattened_subquery(p: &mut Parse, z_name: &str) -> Result<()> {
    if p.auth.x_auth.is_none() {
        return Ok(());
    }
    let ctx = (!z_name.is_empty()).then_some(z_name);
    let rc = with_auth_context(p, ctx, |p| {
        sqlite3_auth_check(p, action::SELECT, None, None, None)
    });
    if rc == SQLITE_DENY {
        return Err(auth_error(p));
    }
    Ok(())
}

/// `sqlite3FuncAuth` (build.c): consult the authorizer about every function
/// a column's `DEFAULT` (or generated) expression `e` calls
/// (`sqlite3ColumnExprAuth`); any answer but `SQLITE_OK` fails the
/// statement with `not authorized to use function: NAME`.
pub fn sqlite3_func_auth(p: &mut Parse, e: &crate::sql::ast::Expr) -> Result<()> {
    if p.auth.x_auth.is_none() {
        return Ok(());
    }
    let mut names: Vec<String> = Vec::new();
    crate::sql::ast::walk_shallow(e, &mut |x| {
        if let crate::sql::ast::Expr::Function { name, .. } = x {
            names.push(name.clone());
        }
    });
    for z in names {
        if sqlite3_auth_check(p, action::FUNCTION, None, Some(&z), None) != SQLITE_OK {
            let msg = format!("not authorized to use function: {z}");
            p.error_msg(msg.clone());
            return Err(Error::Error(msg));
        }
    }
    Ok(())
}
