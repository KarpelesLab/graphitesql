//! Bound statement parameters (`sqlite3_bind_*`).

use crate::value::Value;
use alloc::string::String;
use alloc::vec::Vec;

/// Bound parameter values, by position (1-based) and by name.
#[derive(Debug, Default, Clone)]
pub struct Params {
    /// Positional parameters; index 0 is `?1`.
    pub positional: Vec<Value>,
    /// Named parameters, including the sigil (e.g. `:id`).
    pub named: Vec<(String, Value)>,
}

impl Params {}
