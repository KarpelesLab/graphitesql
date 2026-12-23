//! The authorizer (`sqlite3_set_authorizer`): a statement is authorized
//! the way SQLite does it, by preparing it — the VM's code generator consults
//! the callback at every point the C code does (`crate::vm::codegen::auth`).

use super::{Connection, auth_action as a};
use crate::sql::ast::Statement;
use alloc::string::String;

impl Connection {
    /// Run `f` with the authorizer detached (for the inner execution of a
    /// statement whose authorization already ran), restoring it afterwards
    /// unless `f` installed another.
    ///
    /// The callback stays reachable by the virtual tables the statement
    /// runs ([`ConnMisc::auth_detached`](crate::vtab::vm_stmt::ConnMisc)):
    /// their internal statements are prepared with it, as in SQLite.
    pub(super) fn without_authorizer<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let saved = self.authorizer.borrow_mut().take();
        let outer = self.misc.auth_detached.0.replace(saved);
        let r = f(self);
        let saved = self.misc.auth_detached.0.replace(outer);
        let mut slot = self.authorizer.borrow_mut();
        if slot.is_none() {
            *slot = saved;
        }
        r
    }

    /// Lend the authorizer (attached, else detached by
    /// [`without_authorizer`](Self::without_authorizer)) to a virtual table
    /// preparing an internal statement.
    pub(super) fn auth_lend(&self) -> Option<alloc::boxed::Box<crate::vm::codegen::auth::AuthFn>> {
        auth_lend(&self.authorizer, &self.misc)
    }

    /// Give back what [`auth_lend`](Self::auth_lend) lent.
    pub(super) fn auth_unlend(&self, cb: alloc::boxed::Box<crate::vm::codegen::auth::AuthFn>) {
        auth_unlend(&self.authorizer, &self.misc, cb);
    }

    /// The authorizer the VM compiles the statement with: the live callback
    /// while [`vm_authorize`](Self::vm_authorize) runs, else a replay of the
    /// answers of the last authorizer run when one was `SQLITE_IGNORE` (the
    /// application's callback is not called again; the compile makes the
    /// same calls in the same order, so the replay answers the n-th call with
    /// the n-th answer, falling back on a lookup by arguments).
    pub(super) fn vm_auth_replay(&self) -> Option<crate::vm::codegen::auth::Authorizer> {
        if let Some(live) = &*self.vm_auth_live.borrow() {
            return Some(live.clone());
        }
        if !self.auth_ignored.get() || self.authorizer.borrow().is_none() {
            return None;
        }
        let answers = self.auth_ignores.borrow().clone();
        let same = |a: &Option<String>, b: Option<&str>| match (a.as_deref(), b) {
            (None, None) => true,
            (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
            _ => false,
        };
        let next = core::cell::Cell::new(0usize);
        Some(crate::vm::codegen::auth::Authorizer::new(
            alloc::boxed::Box::new(move |code, a1, a2, db, _ctx| {
                let hit = |(c, x1, x2, xdb, _): &crate::vm::codegen::auth::AuthAnswer| {
                    *c == code && same(x1, a1) && same(x2, a2) && same(xdb, db)
                };
                let i = next.get();
                next.set(i + 1);
                match answers.get(i) {
                    Some(ans) if hit(ans) => ans.4,
                    _ => answers
                        .iter()
                        .find(|ans| hit(ans) && ans.4 == 2)
                        .map_or(0, |ans| ans.4),
                }
            }),
        ))
    }

    /// Whether a compile now connects the virtual tables it resolves
    /// ([`PrepareCtx::connect_vtabs`](crate::vm::codegen::PrepareCtx)):
    /// one consulting the live authorizer, or any when the connection has
    /// none — not one replaying the answers of an earlier compile.
    pub(super) fn vm_connect_vtabs(&self) -> bool {
        self.vm_auth_live.borrow().is_some() || self.authorizer.borrow().is_none()
    }

    /// VM-auth: authorize `stmt` (whose text is `sql`) the way SQLite does,
    /// by preparing it: the VM's code generator consults the authorizer at
    /// every point the C code does (auth.c).
    ///
    /// The answers are kept for the compile that runs the statement
    /// ([`vm_auth_replay`](Self::vm_auth_replay)); an `SQLITE_IGNORE` of a
    /// statement-level action whose program does nothing makes the statement
    /// a silent no-op ([`auth_noop`](Self::auth_noop)).
    pub(super) fn vm_authorize(&self, stmt: &Statement, sql: &str) -> crate::error::Result<()> {
        use crate::vm::codegen::auth::{Authorizer, SQLITE_IGNORE, SQLITE_OK};
        // `EXPLAIN` prepares the statement it explains.
        let (stmt, explain) = match stmt {
            Statement::Explain { stmt, .. } => (&**stmt, true),
            s => (s, false),
        };
        let compile = |c: &Self| {
            if super::vm_route_ddl::is_ddl_kind(stmt) {
                c.vm_compile_ddl(stmt, sql, explain)
            } else {
                c.vm_compile(stmt)
            }
        };
        let Some(cb) = self.authorizer.borrow_mut().take() else {
            return Ok(());
        };
        let live = Authorizer::new(cb);
        *self.vm_auth_live.borrow_mut() = Some(live.clone());
        let r = compile(self);
        *self.vm_auth_live.borrow_mut() = None;
        let answers = live.answers();
        let connect_failed = live.connect_failed();
        if let Some(cb) = live.into_inner() {
            let mut slot = self.authorizer.borrow_mut();
            if slot.is_none() {
                *slot = Some(cb);
            }
        }
        let ignored = answers.iter().any(|a| a.4 == SQLITE_IGNORE);
        let denied = answers
            .iter()
            .any(|a| a.4 != SQLITE_OK && a.4 != SQLITE_IGNORE);
        let stmt_ignored = answers.iter().any(|a| {
            a.4 == SQLITE_IGNORE
                && a.0 != crate::vm::codegen::auth::action::READ
                && a.0 != crate::vm::codegen::auth::action::FUNCTION
        });
        self.auth_ignored.set(ignored);
        *self.auth_ignores.borrow_mut() = answers;
        match r {
            Ok(prog) => {
                self.auth_noop
                    .set(stmt_ignored && program_does_nothing(&prog));
                Ok(())
            }
            // A denial (or a malfunctioning authorizer) fails the statement;
            // any other error is the statement's own, reported when it runs.
            // (A virtual table's constructor failing on a denied internal
            // statement: `SQLITE_AUTH` too.)
            Err(e) if denied || connect_failed => Err(e),
            Err(_) => Ok(()),
        }
    }

    /// The authorizer calls of `sqlite3AnalysisLoad` after an ANALYZE
    /// (`OP_LoadAnalysis` of each database of `prog`): it reads the
    /// statistics back with `SELECT tbl,idx,stat FROM "db".sqlite_stat1`,
    /// prepared with the authorizer in place. The answers do not change
    /// the outcome (a failed load only leaves the estimates unchanged).
    pub(super) fn auth_analysis_load(&self, prog: &crate::vm::vdbe::Vdbe) {
        if !self.has_authorizer() {
            return;
        }
        for op in &prog.a_op {
            if op.opcode != crate::vm::opcodes::OP_LoadAnalysis {
                continue;
            }
            let db = match op.p1 {
                0 => String::from("main"),
                1 => String::from("temp"),
                i => match self.attached.get(i as usize - 2) {
                    Some(d) => d.name.clone(),
                    None => continue,
                },
            };
            let calls = [
                (a::SELECT, None, None, None),
                (
                    a::READ,
                    Some("sqlite_stat1"),
                    Some("tbl"),
                    Some(db.as_str()),
                ),
                (
                    a::READ,
                    Some("sqlite_stat1"),
                    Some("idx"),
                    Some(db.as_str()),
                ),
                (
                    a::READ,
                    Some("sqlite_stat1"),
                    Some("stat"),
                    Some(db.as_str()),
                ),
            ];
            for (code, a1, a2, a3) in calls {
                let taken = self.authorizer.borrow_mut().take();
                let Some(mut cb) = taken else { return };
                cb(code, a1, a2, a3, None);
                let mut slot = self.authorizer.borrow_mut();
                if slot.is_none() {
                    *slot = Some(cb);
                }
            }
        }
    }
}

/// Whether `prog` does nothing: what is left of a statement whose
/// statement-level action the authorizer answered `SQLITE_IGNORE`.
#[allow(non_upper_case_globals)]
fn program_does_nothing(prog: &crate::vm::vdbe::Vdbe) -> bool {
    use crate::vm::opcodes::{
        OP_Expire, OP_Goto, OP_Halt, OP_Init, OP_Noop, OP_TableLock, OP_Transaction,
    };
    prog.a_op.iter().all(|op| {
        matches!(
            op.opcode,
            OP_Init | OP_Halt | OP_Goto | OP_Noop | OP_Transaction | OP_TableLock | OP_Expire
        )
    })
}

/// The connection's authorizer slot.
pub(super) type AuthSlot =
    core::cell::RefCell<Option<alloc::boxed::Box<crate::vm::codegen::auth::AuthFn>>>;

/// [`Connection::auth_lend`] on the fields (for the field-wise view of a
/// running write program): the attached callback, else the detached one.
/// A callback lent is marked by leaving the detached slot holding nothing
/// while the attached one is empty too, so it goes back where it was.
pub(super) fn auth_lend(
    slot: &AuthSlot,
    misc: &crate::vtab::vm_stmt::ConnMisc,
) -> Option<alloc::boxed::Box<crate::vm::codegen::auth::AuthFn>> {
    if let Some(cb) = slot.borrow_mut().take() {
        misc.auth_lent_attached.set(true);
        return Some(cb);
    }
    misc.auth_lent_attached.set(false);
    misc.auth_detached.0.borrow_mut().take()
}

/// [`Connection::auth_unlend`] on the fields.
pub(super) fn auth_unlend(
    slot: &AuthSlot,
    misc: &crate::vtab::vm_stmt::ConnMisc,
    cb: alloc::boxed::Box<crate::vm::codegen::auth::AuthFn>,
) {
    let target = if misc.auth_lent_attached.get() {
        slot
    } else {
        &misc.auth_detached.0
    };
    let mut t = target.borrow_mut();
    if t.is_none() {
        *t = Some(cb);
    }
}
