//! Function lookup for the authorizer's `SQLITE_FUNCTION` action: SQLite
//! consults the authorizer for every SQL function call it resolves (arg1
//! `NULL`, arg2 the function name, database `NULL`); an unknown name fails
//! with "no such function" before reaching it. The call sequence itself is
//! built in [`super::auth_seq`].

use super::Connection;

impl Connection {
    /// Whether `name` (lowercase) resolves to a built-in or registered
    /// function.
    pub(super) fn function_known(&self, name: &str) -> bool {
        self.functions.contains_key(name)
            || self.conn_functions.contains_key(name)
            || self.aggregates.contains_key(name)
            || super::func::function_list()
                .iter()
                .any(|(n, _, _)| *n == name)
    }
}
