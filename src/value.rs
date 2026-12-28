//! The dynamic value model and SQLite "serial types".
//!
//! Every cell in a SQLite table or index stores a *record*: a header of serial
//! type codes (varints) followed by the concatenated value bodies. This module
//! models the five SQLite storage classes ([`Value`]) and the serial-type codes
//! ([`SerialType`]) that describe how each value is laid out on disk.
//!
//! Record (de)serialization itself lives in the `format` module and builds on
//! these types; keeping the value model here lets the rest of the engine reason
//! about values without pulling in disk-format details.

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;
use core::cmp::Ordering;

pub use crate::collation::CustomCollation;

/// A SQL text value — a byte string that is *usually* UTF-8.
///
/// SQLite text is a sequence of bytes (compared with `memcmp` under `BINARY`),
/// and the vast majority of values are valid UTF-8. But a few operations produce
/// text whose bytes are not — `x'ff' || x'00'` (concatenation coerces to text),
/// `CAST(<blob> AS TEXT)`, or `char(…)` with lone surrogates. Storing the raw
/// bytes (rather than a Rust `String`) lets those round-trip and report
/// `typeof() = 'text'` exactly as SQLite does, instead of falling back to a blob.
///
/// [`Deref`](core::ops::Deref) gives ergonomic `&str` access for the common valid
/// case; non-UTF-8 bytes read as the empty string through that path (a further
/// niche edge), so anything that must be byte-exact — record encoding, its byte
/// length, and comparison — uses [`as_bytes`](Text::as_bytes) /
/// [`byte_len`](Text::byte_len) instead.
#[derive(Clone, Default, Eq)]
pub struct Text(Vec<u8>);

impl Text {
    /// The raw bytes (byte-exact; used for comparison and record encoding).
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    /// The number of bytes (the record body length — not the character count).
    pub fn byte_len(&self) -> usize {
        self.0.len()
    }
    /// Whether the text is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// A `&str` view: the exact text for valid UTF-8, else the empty string.
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.0).unwrap_or("")
    }
    /// A lossy `&str` view replacing invalid bytes with U+FFFD (for display).
    pub fn to_str_lossy(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.0)
    }
    /// Take ownership of the underlying bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
    /// Wrap raw bytes as text without a UTF-8 check (the bytes may be non-UTF-8).
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Text(bytes)
    }
}

impl core::ops::Deref for Text {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl core::fmt::Debug for Text {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Preserve the `Text("abc")`-style rendering for valid UTF-8 (lossy for
        // the rare non-UTF-8 value) so `{:?}` output stays stable.
        core::fmt::Debug::fmt(&self.to_str_lossy(), f)
    }
}

impl core::fmt::Display for Text {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.to_str_lossy())
    }
}

impl From<String> for Text {
    fn from(s: String) -> Self {
        Text(s.into_bytes())
    }
}
impl From<&str> for Text {
    fn from(s: &str) -> Self {
        Text(s.as_bytes().to_vec())
    }
}
impl From<Cow<'_, str>> for Text {
    fn from(s: Cow<'_, str>) -> Self {
        Text(s.into_owned().into_bytes())
    }
}
impl PartialEq for Text {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl PartialEq<str> for Text {
    fn eq(&self, other: &str) -> bool {
        self.0 == other.as_bytes()
    }
}
impl PartialEq<&str> for Text {
    fn eq(&self, other: &&str) -> bool {
        self.0 == other.as_bytes()
    }
}
impl PartialEq<String> for Text {
    fn eq(&self, other: &String) -> bool {
        self.0 == other.as_bytes()
    }
}
impl PartialEq<Text> for String {
    fn eq(&self, other: &Text) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}
impl PartialEq<Text> for str {
    fn eq(&self, other: &Text) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

/// A value's storage class, owning its data.
///
/// These are the five SQLite storage classes. Note that SQLite stores `BOOLEAN`
/// as integers and has no separate date/time class — those are conventions on
/// top of these five.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// SQL `NULL`.
    Null,
    /// A signed 64-bit integer.
    Integer(i64),
    /// An IEEE-754 double.
    Real(f64),
    /// A text value — usually UTF-8, but any byte string (see [`Text`]).
    Text(Text),
    /// A binary blob.
    Blob(Vec<u8>),
}

impl Default for Value {
    /// `NULL`.
    fn default() -> Value {
        Value::Null
    }
}

impl Value {
    /// The value's storage class (`sqlite3_value_type`).
    pub fn value_type(&self) -> ValueType {
        match self {
            Value::Null => ValueType::Null,
            Value::Integer(_) => ValueType::Integer,
            Value::Real(_) => ValueType::Real,
            Value::Text(_) => ValueType::Text,
            Value::Blob(_) => ValueType::Blob,
        }
    }
}

/// The storage class of a value, without its data (`sqlite3_column_type`,
/// `sqlite3_value_type`): the datatype the value has, not the declared type
/// of the column it came from. [`code`](Self::code) is the C API's
/// `SQLITE_INTEGER` … `SQLITE_NULL` constant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueType {
    /// `SQLITE_INTEGER`: a signed 64-bit integer.
    Integer,
    /// `SQLITE_FLOAT`: an IEEE-754 double.
    Real,
    /// `SQLITE_TEXT`: text.
    Text,
    /// `SQLITE_BLOB`: a binary blob.
    Blob,
    /// `SQLITE_NULL`: SQL `NULL`.
    Null,
}

impl ValueType {
    /// The C API constant: `SQLITE_INTEGER` (1), `SQLITE_FLOAT` (2),
    /// `SQLITE_TEXT` (3), `SQLITE_BLOB` (4) or `SQLITE_NULL` (5).
    pub fn code(self) -> i32 {
        match self {
            ValueType::Integer => 1,
            ValueType::Real => 2,
            ValueType::Text => 3,
            ValueType::Blob => 4,
            ValueType::Null => 5,
        }
    }
}

/// A borrowed view of a [`Value`], used on hot decode paths to avoid copying.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ValueRef<'a> {
    /// SQL `NULL`.
    Null,
    /// A signed 64-bit integer.
    Integer(i64),
    /// An IEEE-754 double.
    Real(f64),
    /// Borrowed UTF-8 text.
    Text(&'a str),
    /// Borrowed binary blob.
    Blob(&'a [u8]),
}

impl ValueRef<'_> {
    /// The value's storage class (`sqlite3_value_type`).
    pub fn value_type(&self) -> ValueType {
        match self {
            ValueRef::Null => ValueType::Null,
            ValueRef::Integer(_) => ValueType::Integer,
            ValueRef::Real(_) => ValueType::Real,
            ValueRef::Text(_) => ValueType::Text,
            ValueRef::Blob(_) => ValueType::Blob,
        }
    }

    /// Copy this borrowed value into an owned [`Value`].
    pub fn to_owned(&self) -> Value {
        match *self {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(i) => Value::Integer(i),
            ValueRef::Real(r) => Value::Real(r),
            ValueRef::Text(s) => Value::Text(String::from(s).into()),
            ValueRef::Blob(b) => Value::Blob(Vec::from(b)),
        }
    }
}

/// A text collating sequence. `BINARY` (the default) compares bytes; `NOCASE`
/// folds ASCII letters; `RTRIM` ignores trailing spaces. `Custom` is an
/// application-defined sequence ([`CustomCollation`]) that carries its own
/// comparator, registered per connection with
/// [`Connection::create_collation`](crate::Connection::create_collation).
/// Collations only affect text-vs-text comparison; storage-class ordering is
/// unchanged.
///
/// The built-in sequences are plain variants, compared without dynamic
/// dispatch. Cloning a `Custom` sequence bumps a reference count.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Collation {
    /// `BINARY` — `memcmp` on the UTF-8 bytes.
    #[default]
    Binary,
    /// `NOCASE` — ASCII case-insensitive.
    NoCase,
    /// `RTRIM` — like `BINARY` but trailing spaces are ignored.
    RTrim,
    /// An application-defined collating sequence and its comparator.
    Custom(CustomCollation),
}

impl Collation {
    /// Parse a *built-in* collation name (`BINARY`/`NOCASE`/`RTRIM`,
    /// case-insensitive). Does not resolve custom collations (those are
    /// per connection).
    pub fn parse(name: &str) -> Option<Collation> {
        if name.eq_ignore_ascii_case("binary") {
            Some(Collation::Binary)
        } else if name.eq_ignore_ascii_case("nocase") {
            Some(Collation::NoCase)
        } else if name.eq_ignore_ascii_case("rtrim") {
            Some(Collation::RTrim)
        } else {
            None
        }
    }

    /// Whether this is the built-in `BINARY` sequence.
    #[inline]
    pub fn is_binary(&self) -> bool {
        matches!(self, Collation::Binary)
    }

    /// The sequence's name (`BINARY`/`NOCASE`/`RTRIM`, or as registered).
    pub fn name(&self) -> &str {
        match self {
            Collation::Binary => "BINARY",
            Collation::NoCase => "NOCASE",
            Collation::RTrim => "RTRIM",
            Collation::Custom(c) => c.name(),
        }
    }
}

/// Resolve a collation name to a [`Collation`] without a connection: the
/// built-ins only. Connections resolve through their own registry
/// ([`Collations::locate`](crate::Collations::locate)).
pub(crate) fn resolve_collation_name(name: &str) -> Option<Collation> {
    Collation::parse(name)
}

/// Compare two text strings under `coll`.
pub fn cmp_text(x: &str, y: &str, coll: Collation) -> Ordering {
    cmp_text_bytes(x.as_bytes(), y.as_bytes(), &coll)
}

/// Compare two UTF-8 byte strings under `coll` (the crate's single text
/// comparison; the built-ins never dispatch dynamically).
#[inline]
/// `nocaseCollatingFunc`: `sqlite3StrNICmp` over the shorter length — which
/// stops at a NUL in the first string — then the lengths.
pub(crate) fn nocase_cmp(x: &[u8], y: &[u8]) -> Ordering {
    let n = x.len().min(y.len());
    for i in 0..n {
        let (a, b) = (x[i].to_ascii_lowercase(), y[i].to_ascii_lowercase());
        if a != b {
            return a.cmp(&b);
        }
        if x[i] == 0 {
            // Both at a NUL: sqlite3StrNICmp returns 0, and the lengths
            // decide.
            break;
        }
    }
    x.len().cmp(&y.len())
}

pub(crate) fn cmp_text_bytes(x: &[u8], y: &[u8], coll: &Collation) -> Ordering {
    match coll {
        Collation::Binary => x.cmp(y),
        // NOCASE folds ASCII letters to *lower* case, matching SQLite's
        // `sqlite3UpperToLower[]` (used by `nocaseCollatingFunc`): only bytes
        // 'A'..='Z' change (`c | 0x20`); everything else — including the
        // punctuation bytes 0x5B..=0x60 (`[ \ ] ^ _ ` `) — is left as-is.
        // Rust's `u8::to_ascii_lowercase` is exactly this ASCII table. Folding
        // to *upper* case (as an earlier version did) inverted the order of
        // keys mixing letters with those punctuation bytes, and — because
        // NOCASE builds on-disk index keys — wrote NOCASE indexes in an order
        // sqlite considers malformed. Equality is unaffected either way.
        Collation::NoCase => nocase_cmp(x, y),
        Collation::RTrim => {
            let t = |s: &'_ [u8]| s.len() - s.iter().rev().take_while(|&&b| b == b' ').count();
            x[..t(x)].cmp(&y[..t(y)])
        }
        Collation::Custom(c) => c.compare(x, y),
    }
}

/// Like [`cmp_values`] but applying `coll` to text-vs-text comparison.
pub fn cmp_values_coll(a: &Value, b: &Value, coll: Collation) -> Ordering {
    cmp_values_coll_ref(a, b, &coll)
}

/// [`cmp_values_coll`] borrowing the collation.
pub(crate) fn cmp_values_coll_ref(a: &Value, b: &Value, coll: &Collation) -> Ordering {
    match (a, b) {
        // Compare text through its raw bytes: non-UTF-8 text's `&str` view
        // is empty.
        (Value::Text(x), Value::Text(y)) => cmp_text_bytes(x.as_bytes(), y.as_bytes(), coll),
        _ => cmp_values(a, b),
    }
}

/// Compare two values in SQLite's total ordering: `NULL` < numbers < text <
/// blobs; numbers compared numerically, text by byte (the `BINARY` collation),
/// blobs by `memcmp`. This is the order used for index keys, `ORDER BY`, and
/// comparisons (collation refinements are layered on top elsewhere).
pub fn cmp_values(a: &Value, b: &Value) -> Ordering {
    fn class(v: &Value) -> u8 {
        match v {
            Value::Null => 0,
            Value::Integer(_) | Value::Real(_) => 1,
            Value::Text(_) => 2,
            Value::Blob(_) => 3,
        }
    }
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        // Two integers compare exactly as `i64`; coercing both through `f64`
        // (as this used to) collapses values above 2^53 — e.g. `10^16` and
        // `10^16 + 1` would wrongly read equal.
        (Value::Integer(x), Value::Integer(y)) => x.cmp(y),
        (Value::Real(x), Value::Real(y)) => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        // A mixed integer/real comparison uses SQLite's exact algorithm, which
        // never loses the integer's low bits to a lossy `f64` round-trip.
        (Value::Integer(i), Value::Real(r)) => int_float_cmp(*i, *r),
        (Value::Real(r), Value::Integer(i)) => int_float_cmp(*i, *r).reverse(),
        (Value::Text(x), Value::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Value::Blob(x), Value::Blob(y)) => x.cmp(y),
        _ => class(a).cmp(&class(b)),
    }
}

/// Compare an `i64` with an `f64` exactly, mirroring SQLite's
/// `sqlite3IntFloatCompare` (the 8-byte-`double` branch). Returns the ordering
/// of `i` relative to `r`. The naive `i as f64` comparison loses precision once
/// `|i| > 2^53`; this truncates the real toward zero, compares integer parts
/// first, then disambiguates an equal-integer-part tie by the real's fraction.
pub(crate) fn int_float_cmp(i: i64, r: f64) -> Ordering {
    if r.is_nan() {
        // SQLite never stores a NaN (it becomes NULL); match the prior
        // `partial_cmp(..).unwrap_or(Equal)` fallback defensively.
        return Ordering::Equal;
    }
    // `r` entirely outside the `i64` range: any finite integer is on the near
    // side. (`2^63` is not representable as `i64`, so the upper bound is `>=`.)
    if r < -9_223_372_036_854_775_808.0 {
        return Ordering::Greater;
    }
    if r >= 9_223_372_036_854_775_808.0 {
        return Ordering::Less;
    }
    let y = r as i64; // truncates toward zero; exact since `r` is in range
    match i.cmp(&y) {
        Ordering::Equal => (i as f64).partial_cmp(&r).unwrap_or(Ordering::Equal),
        other => other,
    }
}

/// A SQLite record serial type code.
///
/// The mapping from code to meaning (file-format spec, "Serial Type Codes Of
/// The Record Format"):
///
/// | code | meaning | body bytes |
/// |------|---------|------------|
/// | 0 | NULL | 0 |
/// | 1 | int, big-endian | 1 |
/// | 2 | int | 2 |
/// | 3 | int | 3 |
/// | 4 | int | 4 |
/// | 5 | int | 6 |
/// | 6 | int | 8 |
/// | 7 | IEEE-754 float | 8 |
/// | 8 | integer 0 | 0 |
/// | 9 | integer 1 | 0 |
/// | 10, 11 | reserved | — |
/// | N≥12 even | BLOB | (N-12)/2 |
/// | N≥13 odd | TEXT | (N-13)/2 |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SerialType(pub u64);

impl SerialType {
    /// Number of bytes this serial type occupies in the record body, or `None`
    /// for the reserved codes 10 and 11.
    pub fn content_len(self) -> Option<usize> {
        Some(match self.0 {
            0 | 8 | 9 => 0,
            1 => 1,
            2 => 2,
            3 => 3,
            4 => 4,
            5 => 6,
            6 | 7 => 8,
            10 | 11 => return None,
            n if n % 2 == 0 => ((n - 12) / 2) as usize,
            n => ((n - 13) / 2) as usize,
        })
    }

    /// The smallest serial type that can losslessly represent `value`.
    ///
    /// This matches SQLite's choice: small integers collapse to the 0/1 literals
    /// (codes 8/9) and otherwise to the narrowest of the 1/2/3/4/6/8-byte forms.
    pub fn for_value(value: &Value) -> SerialType {
        SerialType(match value {
            Value::Null => 0,
            Value::Integer(0) => 8,
            Value::Integer(1) => 9,
            Value::Integer(i) => {
                let i = *i;
                if (-0x80..=0x7f).contains(&i) {
                    1
                } else if (-0x8000..=0x7fff).contains(&i) {
                    2
                } else if (-0x80_0000..=0x7f_ffff).contains(&i) {
                    3
                } else if (-0x8000_0000..=0x7fff_ffff).contains(&i) {
                    4
                } else if (-0x8000_0000_0000..=0x7fff_ffff_ffff).contains(&i) {
                    5
                } else {
                    6
                }
            }
            Value::Real(_) => 7,
            Value::Blob(b) => 12 + 2 * b.len() as u64,
            Value::Text(s) => 13 + 2 * s.byte_len() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    #[test]
    fn content_lengths() {
        assert_eq!(SerialType(0).content_len(), Some(0));
        assert_eq!(SerialType(1).content_len(), Some(1));
        assert_eq!(SerialType(5).content_len(), Some(6));
        assert_eq!(SerialType(6).content_len(), Some(8));
        assert_eq!(SerialType(7).content_len(), Some(8));
        assert_eq!(SerialType(8).content_len(), Some(0));
        assert_eq!(SerialType(9).content_len(), Some(0));
        assert_eq!(SerialType(10).content_len(), None);
        assert_eq!(SerialType(11).content_len(), None);
        // BLOB of 4 bytes -> 12 + 2*4 = 20.
        assert_eq!(SerialType(20).content_len(), Some(4));
        // TEXT of 5 bytes -> 13 + 2*5 = 23.
        assert_eq!(SerialType(23).content_len(), Some(5));
    }

    #[test]
    fn serial_type_selection_matches_sqlite() {
        assert_eq!(SerialType::for_value(&Value::Null), SerialType(0));
        assert_eq!(SerialType::for_value(&Value::Integer(0)), SerialType(8));
        assert_eq!(SerialType::for_value(&Value::Integer(1)), SerialType(9));
        assert_eq!(SerialType::for_value(&Value::Integer(2)), SerialType(1));
        assert_eq!(SerialType::for_value(&Value::Integer(127)), SerialType(1));
        assert_eq!(SerialType::for_value(&Value::Integer(128)), SerialType(2));
        assert_eq!(SerialType::for_value(&Value::Integer(-1)), SerialType(1));
        assert_eq!(
            SerialType::for_value(&Value::Integer(i64::MAX)),
            SerialType(6)
        );
        assert_eq!(SerialType::for_value(&Value::Real(1.5)), SerialType(7));
        assert_eq!(
            SerialType::for_value(&Value::Text("abc".to_string().into())),
            SerialType(19) // 13 + 2*3
        );
        assert_eq!(
            SerialType::for_value(&Value::Blob(vec![0u8; 4])),
            SerialType(20) // 12 + 2*4
        );
    }

    #[test]
    fn nocase_folds_to_lowercase_like_sqlite() {
        use core::cmp::Ordering;
        // SQLite's NOCASE (`sqlite3UpperToLower[]`) folds letters to lower
        // case: 'A' -> 0x61, which sorts *after* the punctuation bytes
        // 0x5B..=0x60. Folding to upper case would put 'A' (0x41) *before*
        // them — the bug this guards against.
        assert_eq!(cmp_text("A", "[", Collation::NoCase), Ordering::Greater);
        assert_eq!(cmp_text("A", "_", Collation::NoCase), Ordering::Greater);
        assert_eq!(cmp_text("A", "`", Collation::NoCase), Ordering::Greater);
        // '9' (0x39) < '[' (0x5B) < 'a'/'A' either way.
        assert_eq!(cmp_text("9", "[", Collation::NoCase), Ordering::Less);
        // Case-insensitive equality is unaffected.
        assert_eq!(
            cmp_text("Apple", "apple", Collation::NoCase),
            Ordering::Equal
        );
        assert_eq!(cmp_text("Z", "z", Collation::NoCase), Ordering::Equal);
        // Non-letter bytes never fold.
        assert_eq!(cmp_text("[", "[", Collation::NoCase), Ordering::Equal);
    }

    #[test]
    fn value_ref_round_trips() {
        assert_eq!(ValueRef::Integer(5).to_owned(), Value::Integer(5));
        assert_eq!(
            ValueRef::Text("x").to_owned(),
            Value::Text("x".to_string().into())
        );
    }
}
