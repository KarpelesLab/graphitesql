//! Collating sequences: SQLite's `CollSeq` objects and the per-connection
//! table of them (`db->aCollSeq`, callback.c / main.c `createCollation`).
//!
//! Every connection owns a [`Collations`] registry. An application-defined
//! sequence is a [`CustomCollation`]: its name, the text encoding its
//! comparator expects, and the comparator itself. Resolving `COLLATE name`
//! while a statement is prepared (`sqlite3LocateCollSeq`) yields a
//! [`Collation`] that *carries* the comparator — the program's `P4_COLLSEQ`
//! operands and `KeyInfo`s hold it, so the record / sorter / b-tree compares
//! need no global lookup and the whole model works in `no_std` builds.
//!
//! The built-in `BINARY`, `NOCASE` and `RTRIM` stay plain enum variants of
//! [`Collation`], compared without any dynamic dispatch.
//!
//! Resolution is lazy, like SQLite's: a schema may name a sequence the
//! connection does not have; only a statement that needs it fails to prepare
//! (`no such collation sequence: X`), after the connection's
//! collation-needed callback ([`Collations::set_collation_needed`],
//! `sqlite3_collation_needed`) had a chance to register it.

pub use crate::format::TextEncoding;
use crate::value::Collation;
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::cmp::Ordering;

/// `SQLITE_UTF8`.
const UTF8: u8 = 1;

/// The `SQLITE_UTF8` / `SQLITE_UTF16LE` / `SQLITE_UTF16BE` code of `enc`.
pub(crate) fn enc_code(enc: TextEncoding) -> u8 {
    match enc {
        TextEncoding::Utf8 => 1,
        TextEncoding::Utf16Le => 2,
        TextEncoding::Utf16Be => 3,
    }
}

/// The [`TextEncoding`] of an `SQLITE_UTF*` code (anything else is UTF-8).
pub(crate) fn enc_of(code: u8) -> TextEncoding {
    match code {
        2 => TextEncoding::Utf16Le,
        3 => TextEncoding::Utf16Be,
        _ => TextEncoding::Utf8,
    }
}

/// A comparator over two strings in the collation's encoding.
type CmpFn = dyn Fn(&[u8], &[u8]) -> Ordering;

struct Inner {
    /// `zName`, as registered.
    name: String,
    /// `enc`: the encoding `cmp` receives its text in (`SQLITE_UTF8` = 1,
    /// `SQLITE_UTF16LE` = 2, `SQLITE_UTF16BE` = 3).
    enc: u8,
    /// `xCmp`.
    cmp: Box<CmpFn>,
}

/// An application-defined collating sequence (`struct CollSeq` with an
/// `xCmp`): a name, the text encoding the comparator works in, and the
/// comparator. Cheap to clone (reference counted).
///
/// Register one on a connection with
/// [`Connection::create_collation`](crate::Connection::create_collation).
#[derive(Clone)]
pub struct CustomCollation(Rc<Inner>);

impl CustomCollation {
    /// A sequence comparing UTF-8 text with `cmp`. Text that is not valid
    /// UTF-8 is passed through `String::from_utf8_lossy`.
    pub fn new<F>(name: &str, cmp: F) -> CustomCollation
    where
        F: Fn(&str, &str) -> Ordering + 'static,
    {
        CustomCollation::with_encoding(name, TextEncoding::Utf8, move |a, b| {
            let a = String::from_utf8_lossy(a);
            let b = String::from_utf8_lossy(b);
            cmp(&a, &b)
        })
    }

    /// A sequence whose comparator receives the raw bytes of both strings
    /// in encoding `enc` (what `sqlite3_create_collation`'s `eTextRep`
    /// requests): values are translated to `enc` before each call.
    pub fn with_encoding<F>(name: &str, enc: TextEncoding, cmp: F) -> CustomCollation
    where
        F: Fn(&[u8], &[u8]) -> Ordering + 'static,
    {
        CustomCollation(Rc::new(Inner {
            name: String::from(name),
            enc: enc_code(enc),
            cmp: Box::new(cmp),
        }))
    }

    /// The name the sequence was registered under.
    pub fn name(&self) -> &str {
        &self.0.name
    }

    /// The encoding the comparator receives its text in.
    pub fn encoding(&self) -> TextEncoding {
        enc_of(self.0.enc)
    }

    /// The `SQLITE_UTF*` code of [`encoding`](Self::encoding).
    pub(crate) fn enc(&self) -> u8 {
        self.0.enc
    }

    /// Compare two UTF-8 strings: translated to the comparator's encoding
    /// first when that is UTF-16 (`vdbeCompareMemString`).
    pub fn compare(&self, a: &[u8], b: &[u8]) -> Ordering {
        if self.0.enc == UTF8 {
            return (self.0.cmp)(a, b);
        }
        let mut x = Vec::with_capacity(a.len() * 2);
        let mut y = Vec::with_capacity(b.len() * 2);
        crate::vm::vdbe::mem::sqlite3_vdbe_mem_translate(a, UTF8, self.0.enc, &mut x);
        crate::vm::vdbe::mem::sqlite3_vdbe_mem_translate(b, UTF8, self.0.enc, &mut y);
        (self.0.cmp)(&x, &y)
    }
}

impl PartialEq for CustomCollation {
    /// The same registration (or one of the same name and encoding).
    fn eq(&self, other: &CustomCollation) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
            || (self.0.enc == other.0.enc && self.0.name.eq_ignore_ascii_case(&other.0.name))
    }
}

impl Eq for CustomCollation {}

impl core::fmt::Debug for CustomCollation {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CustomCollation")
            .field("name", &self.0.name)
            .field("encoding", &self.encoding())
            .finish()
    }
}

/// The collation-needed callback (`xCollNeeded`): called with the
/// connection's registry, the database encoding and the missing name.
type NeededFn = dyn Fn(&Collations, TextEncoding, &str);

/// A connection's collating sequences (`db->aCollSeq`) and its
/// collation-needed callback (`db->xCollNeeded`).
///
/// Interior-mutable, so a collation-needed callback can register the
/// missing sequence while a statement is being prepared.
#[derive(Default)]
pub struct Collations {
    /// The registered sequences, at most one per (name, encoding).
    entries: RefCell<Vec<CustomCollation>>,
    /// `xCollNeeded`.
    needed: RefCell<Option<Rc<NeededFn>>>,
}

impl core::fmt::Debug for Collations {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Collations")
            .field("entries", &*self.entries.borrow())
            .field("collation_needed", &self.needed.borrow().is_some())
            .finish()
    }
}

impl Collations {
    /// An empty registry (the built-in sequences are always available).
    pub fn new() -> Collations {
        Collations::default()
    }

    /// Register (or replace) a UTF-8 sequence `name` (`sqlite3_create_collation`
    /// with `SQLITE_UTF8`). Names are case-insensitive.
    pub fn create_collation<F>(&self, name: &str, cmp: F)
    where
        F: Fn(&str, &str) -> Ordering + 'static,
    {
        self.add(CustomCollation::new(name, cmp));
    }

    /// Register (or replace) `name` for encoding `enc`, its comparator taking
    /// the raw text bytes in that encoding. A name may be registered once per
    /// encoding; the one matching the database encoding is preferred.
    pub fn create_collation_with_encoding<F>(&self, name: &str, enc: TextEncoding, cmp: F)
    where
        F: Fn(&[u8], &[u8]) -> Ordering + 'static,
    {
        self.add(CustomCollation::with_encoding(name, enc, cmp));
    }

    /// Register (or replace, by name and encoding) `coll`.
    pub fn add(&self, coll: CustomCollation) {
        let mut e = self.entries.borrow_mut();
        match e
            .iter_mut()
            .find(|c| c.enc() == coll.enc() && c.name().eq_ignore_ascii_case(coll.name()))
        {
            Some(slot) => *slot = coll,
            None => e.push(coll),
        }
    }

    /// Remove every encoding of `name`. Returns whether one was registered.
    /// The built-in sequences cannot be removed.
    pub fn remove_collation(&self, name: &str) -> bool {
        let mut e = self.entries.borrow_mut();
        let n = e.len();
        e.retain(|c| !c.name().eq_ignore_ascii_case(name));
        e.len() != n
    }

    /// Remove the registration of `name` for encoding `enc` only
    /// (`sqlite3_create_collation` with a NULL `xCompare`).
    pub fn remove_collation_encoding(&self, name: &str, enc: TextEncoding) -> bool {
        let code = enc_code(enc);
        let mut e = self.entries.borrow_mut();
        let n = e.len();
        e.retain(|c| !(c.enc() == code && c.name().eq_ignore_ascii_case(name)));
        e.len() != n
    }

    /// Install (`Some`) or clear (`None`) the collation-needed callback
    /// (`sqlite3_collation_needed`). It runs when a statement being prepared
    /// names a sequence the connection lacks, and may register it on the
    /// registry it is given.
    pub fn set_collation_needed(&self, f: Option<Rc<NeededFn>>) {
        *self.needed.borrow_mut() = f;
    }

    /// Whether registering (or removing) `name` for encoding `enc` would
    /// replace a sequence the connection has: `createCollation`'s
    /// `sqlite3FindCollSeq(db, enc, zName, 0)` finding one with an `xCmp` —
    /// an application registration in that encoding, or a built-in
    /// (`BINARY` in every encoding, `NOCASE` and `RTRIM` in UTF-8).
    pub fn replaces(&self, name: &str, enc: TextEncoding) -> bool {
        let code = enc_code(enc);
        name.eq_ignore_ascii_case("BINARY")
            || (code == UTF8
                && (name.eq_ignore_ascii_case("NOCASE") || name.eq_ignore_ascii_case("RTRIM")))
            || self.find_code(name, code).is_some()
    }

    /// Whether any encoding of `name` is registered by the application.
    pub(crate) fn has_name(&self, name: &str) -> bool {
        self.entries
            .borrow()
            .iter()
            .any(|c| c.name().eq_ignore_ascii_case(name))
    }

    /// Whether any application sequence is registered.
    pub fn is_empty(&self) -> bool {
        self.entries.borrow().is_empty()
    }

    /// `sqlite3FindCollSeq` + `synthCollSeq`: the registration of `name`
    /// for encoding `enc`, else one for another encoding (UTF-16BE,
    /// UTF-16LE, then UTF-8, as `synthCollSeq` tries them).
    pub fn find(&self, name: &str, enc: TextEncoding) -> Option<CustomCollation> {
        self.find_code(name, enc_code(enc))
            .or_else(|| self.find_synth(name))
    }

    fn find_code(&self, name: &str, enc: u8) -> Option<CustomCollation> {
        let e = self.entries.borrow();
        e.iter()
            .find(|c| c.enc() == enc && c.name().eq_ignore_ascii_case(name))
            .cloned()
    }

    fn find_synth(&self, name: &str) -> Option<CustomCollation> {
        [3u8, 2, 1]
            .iter()
            .find_map(|&enc| self.find_code(name, enc))
    }

    /// `sqlite3LocateCollSeq` / `sqlite3GetCollSeq`: the sequence `name`
    /// for a database in encoding `enc` (an `SQLITE_UTF*` code). An
    /// application registration in the database encoding wins (it may
    /// override a built-in), then the built-ins, then the collation-needed
    /// callback is asked, then a registration in another encoding is used
    /// (`synthCollSeq`). `None`: "no such collation sequence".
    pub fn locate(&self, name: &str, enc: u8) -> Option<Collation> {
        let enc = enc.clamp(1, 3);
        if !self.is_empty()
            && let Some(c) = self.find_code(name, enc)
        {
            return Some(Collation::Custom(c));
        }
        if let Some(c) = Collation::parse(name) {
            return Some(c);
        }
        let needed = self.needed.borrow().clone();
        if let Some(f) = needed {
            f(self, enc_of(enc), name);
            if let Some(c) = self.find_code(name, enc) {
                return Some(Collation::Custom(c));
            }
        }
        self.find_synth(name).map(Collation::Custom)
    }
}

/// [`Collations::locate`] on an optional registry (`None`: the built-ins
/// only).
pub(crate) fn locate(colls: Option<&Collations>, name: &str, enc: u8) -> Option<Collation> {
    match colls {
        Some(c) => c.locate(name, enc),
        None => crate::value::resolve_collation_name(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_registry_and_builtins() {
        let a = Collations::new();
        let b = Collations::new();
        a.create_collation("rev", |x, y| y.cmp(x));
        b.create_collation("rev", |x, y| x.cmp(y));
        let ca = a.locate("REV", 1).unwrap();
        let cb = b.locate("rev", 1).unwrap();
        assert_eq!(crate::value::cmp_text("a", "b", ca), Ordering::Greater);
        assert_eq!(crate::value::cmp_text("a", "b", cb), Ordering::Less);
        assert_eq!(a.locate("nocase", 1), Some(Collation::NoCase));
        assert!(a.remove_collation("Rev"));
        assert!(a.locate("rev_missing_xyz", 1).is_none());
    }

    #[test]
    fn needed_callback_and_utf16() {
        let c = Collations::new();
        c.set_collation_needed(Some(Rc::new(|r: &Collations, _e, name: &str| {
            if name.eq_ignore_ascii_case("len16") {
                // Compare by UTF-16 code-unit count.
                r.create_collation_with_encoding(name, TextEncoding::Utf16Be, |a, b| {
                    a.len().cmp(&b.len())
                });
            }
        })));
        let coll = c.locate("len16", 1).unwrap();
        // "é" is 2 UTF-8 bytes but one UTF-16 unit, like "a".
        assert_eq!(
            crate::value::cmp_text("é", "a", coll),
            Ordering::Equal,
            "compared in UTF-16"
        );
        assert!(c.locate("other_missing_xyz", 1).is_none());
    }

    /// The Connection API end to end; runs in `no_std` builds too
    /// (`cargo test --no-default-features --lib collation`).
    #[test]
    fn connection_custom_collation_index() {
        use crate::{Connection, Value};
        use alloc::vec::Vec;
        let mut conn = Connection::open_memory().unwrap();
        conn.create_collation("rev", |x, y| y.cmp(x));
        conn.execute("CREATE TABLE t(a TEXT COLLATE rev)").unwrap();
        conn.execute("CREATE UNIQUE INDEX i ON t(a)").unwrap();
        conn.execute("INSERT INTO t VALUES('b'),('c'),('a')")
            .unwrap();
        let got: Vec<Value> = conn
            .query("SELECT a FROM t ORDER BY a")
            .unwrap()
            .rows
            .into_iter()
            .map(|mut r| r.remove(0))
            .collect();
        assert_eq!(
            got,
            [
                Value::Text("c".into()),
                Value::Text("b".into()),
                Value::Text("a".into())
            ]
        );
        assert!(conn.execute("INSERT INTO t VALUES('b')").is_err());
        let ic = conn.query("PRAGMA integrity_check").unwrap();
        assert_eq!(ic.rows[0][0], Value::Text("ok".into()));
        // A second connection does not see it.
        let other = Connection::open_memory().unwrap();
        let e = other.query("SELECT 'x' = 'y' COLLATE rev").unwrap_err();
        assert!(alloc::format!("{e}").contains("no such collation sequence: rev"));
        // Removal.
        assert!(conn.remove_collation("REV"));
        let e = conn.query("SELECT a FROM t ORDER BY a").unwrap_err();
        assert!(alloc::format!("{e}").contains("no such collation sequence: rev"));
    }
}
