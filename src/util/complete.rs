//! `sqlite3_incomplete()` / `sqlite3_complete()` — decide whether SQL text forms
//! one or more complete statements, and if not, what is missing.
//!
//! A faithful port of SQLite 3.55's `complete.c`: an eight-state machine over a
//! coarse tokenization (semicolons, whitespace/comments, quoted literals,
//! parentheses, and the keywords `EXPLAIN`/`CREATE`/`TEMP`/`TRIGGER`/`END`) that
//! knows a `CREATE TRIGGER` body must end in `;END;`.

/// `SQLITE_OK` — the input is complete.
pub const COMPLETE: i64 = 0;
/// `SQLITE_EMPTY` — the input is only whitespace and/or comments.
pub const EMPTY: i64 = 16;

const TK_SEMI: usize = 0;
const TK_WS: usize = 1;
const TK_OTHER: usize = 2;
const TK_EXPLAIN: usize = 3;
const TK_CREATE: usize = 4;
const TK_TEMP: usize = 5;
const TK_TRIGGER: usize = 6;
const TK_END: usize = 7;

const TRANS: [[u8; 8]; 8] = [
    /* 0 NOTHING */ [1, 0, 2, 3, 4, 2, 2, 2],
    /* 1   START */ [1, 1, 2, 3, 4, 2, 2, 2],
    /* 2  NORMAL */ [1, 2, 2, 2, 2, 2, 2, 2],
    /* 3 EXPLAIN */ [1, 3, 3, 2, 4, 2, 2, 2],
    /* 4  CREATE */ [1, 4, 2, 2, 2, 4, 5, 2],
    /* 5 TRIGGER */ [6, 5, 5, 5, 5, 5, 5, 5],
    /* 6    SEMI */ [6, 6, 5, 5, 5, 5, 5, 7],
    /* 7     END */ [1, 7, 5, 5, 5, 5, 5, 5],
];

/// The "what is needed" (`yy`) byte for each final state.
const STATEMAP: [u8; 8] = [0, 0, 1, 1, 1, 3, 2, 1];

/// SQLite's `IdChar()`: alphanumerics, `_`, `$`, and any byte `>= 0x80`.
fn id_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

/// `sqlite3_incomplete(sql)`. Returns `0` if `sql` is complete, `16`
/// (`SQLITE_EMPTY`) if it is only whitespace/comments, and otherwise a packed
/// value `0xwwwwwwww00xxyyzz`:
///
/// * `zz` — `1` (incomplete);
/// * `yy` — `1` a `;` is needed, `2` `END;` is needed, `3` `;END;` is needed;
/// * `xx` — the unterminated construct: `'`, `"`, `` ` ``, `]`, `-` (line
///   comment), or `/` (block comment), else 0;
/// * `wwwwwwww` — the signed count of unmatched `(`.
///
/// Scanning stops at the first NUL byte, as the C routine does.
pub fn incomplete(sql: &[u8]) -> i64 {
    let end = sql.iter().position(|&b| b == 0).unwrap_or(sql.len());
    let z = &sql[..end];
    let at = |i: usize| -> u8 { z.get(i).copied().unwrap_or(0) };
    let mut state: u8 = 0;
    let mut pending: u8 = 0;
    let mut n_paren: i32 = 0;
    let mut i = 0usize;
    'scan: while i < z.len() {
        let token = match z[i] {
            b';' => TK_SEMI,
            b' ' | b'\r' | b'\t' | b'\n' | 0x0c => TK_WS,
            b'/' => {
                if at(i + 1) != b'*' {
                    TK_OTHER
                } else {
                    i += 2;
                    while i < z.len() && !(z[i] == b'*' && at(i + 1) == b'/') {
                        i += 1;
                    }
                    if i >= z.len() {
                        pending = b'/';
                        break 'scan;
                    }
                    i += 1;
                    TK_WS
                }
            }
            b'-' => {
                if at(i + 1) != b'-' {
                    TK_OTHER
                } else {
                    while i < z.len() && z[i] != b'\n' {
                        i += 1;
                    }
                    if i >= z.len() {
                        pending = b'-';
                        break 'scan;
                    }
                    TK_WS
                }
            }
            b'[' => {
                i += 1;
                while i < z.len() && z[i] != b']' {
                    i += 1;
                }
                if i >= z.len() {
                    pending = b']';
                    break 'scan;
                }
                TK_OTHER
            }
            c @ (b'`' | b'"' | b'\'') => {
                i += 1;
                while i < z.len() && z[i] != c {
                    i += 1;
                }
                if i >= z.len() {
                    pending = c;
                    break 'scan;
                }
                TK_OTHER
            }
            b'(' => {
                n_paren += 1;
                TK_OTHER
            }
            b')' => {
                n_paren -= 1;
                TK_OTHER
            }
            c if id_char(c) => {
                let mut n = 1;
                while id_char(at(i + n)) {
                    n += 1;
                }
                let word = &z[i..i + n];
                let tk = if word.eq_ignore_ascii_case(b"create") {
                    TK_CREATE
                } else if word.eq_ignore_ascii_case(b"trigger") {
                    TK_TRIGGER
                } else if word.eq_ignore_ascii_case(b"temp")
                    || word.eq_ignore_ascii_case(b"temporary")
                {
                    TK_TEMP
                } else if word.eq_ignore_ascii_case(b"end") {
                    TK_END
                } else if word.eq_ignore_ascii_case(b"explain") {
                    TK_EXPLAIN
                } else {
                    TK_OTHER
                };
                i += n - 1;
                tk
            }
            _ => TK_OTHER,
        };
        state = TRANS[state as usize][token];
        i += 1;
    }
    if state == 0 && pending == 0 {
        return EMPTY;
    }
    if state == 1 {
        n_paren = 0;
    }
    let low = ((pending as u64) << 16)
        | ((STATEMAP[state as usize] as u64) << 8)
        | (state > 1 || pending != 0) as u64;
    (((n_paren as u32 as u64) << 32) | low) as i64
}

/// `sqlite3_complete(sql)`: true when [`incomplete`] reports the input complete.
pub fn complete(sql: &[u8]) -> bool {
    incomplete(sql) == COMPLETE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_states() {
        assert_eq!(incomplete(b""), EMPTY);
        assert_eq!(incomplete(b"  -- c\n"), EMPTY);
        assert_eq!(incomplete(b"SELECT 1;"), COMPLETE);
        assert_eq!(incomplete(b"SELECT 1"), 0x0101);
        assert_eq!(incomplete(b"SELECT 'a"), 0x27_01_01);
        assert_eq!(incomplete(b"SELECT (1"), (1i64 << 32) | 0x0101);
        assert_eq!(incomplete(b"SELECT 1 /* x"), 0x2f_01_01);
        assert!(!complete(
            b"CREATE TRIGGER t AFTER INSERT ON x BEGIN SELECT 1;"
        ));
        assert!(complete(
            b"CREATE TRIGGER t AFTER INSERT ON x BEGIN SELECT 1; END;"
        ));
        assert_eq!(
            incomplete(b"CREATE TRIGGER t AFTER INSERT ON x BEGIN SELECT 1;") & 0xff00,
            0x0200
        );
    }
}
