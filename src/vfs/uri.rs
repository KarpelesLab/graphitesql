//! SQLite URI filenames (`file:` URIs), as `sqlite3ParseUri` reads them.
//!
//! When URI filenames are enabled (`SQLITE_OPEN_URI`, or
//! [`Connection::open_uri`](crate::Connection::open_uri)), a name starting
//! with `file:` is a URI: an optional authority (empty or `localhost`), a
//! percent-encoded path, and `name=value` query parameters. SQLite acts on
//! some of them where it opens the file:
//!
//! * `mode=ro|rw|rwc|memory` — open read-only, read-write, read-write
//!   creating the file, or as an in-memory database. A mode may not ask for
//!   more than the open's own flags allow (`access mode not allowed: rwc`);
//! * `cache=shared|private` — the shared cache (graphitesql shares in-memory
//!   databases; a file opened with `cache=shared` gets a private cache);
//! * `vfs=NAME` — the VFS (`no such vfs: NAME` for an unknown one);
//! * `immutable=1` — the file never changes: read it with no locks, no
//!   journal, no `-wal`, read-only;
//! * `nolock=1` — take no file locks.
//!
//! Anything else is ignored. Without URI filenames — or for a name that
//! does not start with `file:` — the name is the path as it is.

use alloc::string::String;
use alloc::vec::Vec;

/// `SQLITE_OPEN_READONLY`.
pub const OPEN_READONLY: u32 = 0x0000_0001;
/// `SQLITE_OPEN_READWRITE`.
pub const OPEN_READWRITE: u32 = 0x0000_0002;
/// `SQLITE_OPEN_CREATE`.
pub const OPEN_CREATE: u32 = 0x0000_0004;
/// `SQLITE_OPEN_URI`.
pub const OPEN_URI: u32 = 0x0000_0040;
/// `SQLITE_OPEN_MEMORY`.
pub const OPEN_MEMORY: u32 = 0x0000_0080;
/// `SQLITE_OPEN_SHAREDCACHE`.
pub const OPEN_SHAREDCACHE: u32 = 0x0002_0000;
/// `SQLITE_OPEN_PRIVATECACHE`.
pub const OPEN_PRIVATECACHE: u32 = 0x0004_0000;

/// The VFS names `vfs=` accepts: the ones SQLite registers on this platform
/// (`sqlite3_vfs_find`), plus `memdb`.
#[cfg(windows)]
pub const VFS_NAMES: &[&str] = &[
    "win32",
    "win32-longpath",
    "win32-none",
    "win32-longpath-none",
    "memdb",
];
/// The VFS names `vfs=` accepts: the ones SQLite registers on this platform
/// (`sqlite3_vfs_find`), plus `memdb`.
#[cfg(not(windows))]
pub const VFS_NAMES: &[&str] = &["unix", "unix-none", "unix-dotfile", "unix-excl", "memdb"];

/// A database name as `sqlite3ParseUri` leaves it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ParsedUri {
    /// The file name: the URI's percent-decoded path, or the name as given
    /// when it is not a URI.
    pub path: String,
    /// The query parameters in order, percent-decoded (every one of them,
    /// those acted on included).
    pub params: Vec<(String, String)>,
    /// The `SQLITE_OPEN_*` flags after `mode=` and `cache=`, with
    /// [`OPEN_URI`] set when the name was a URI (cleared otherwise).
    pub flags: u32,
    /// The VFS a `vfs=` parameter names, if any.
    pub vfs: Option<String>,
}

/// Why a URI filename was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UriError {
    /// The SQLite result code: `SQLITE_ERROR` (1), or `SQLITE_PERM` (3) for
    /// a mode the open's flags do not allow.
    pub code: i32,
    /// SQLite's message (`no such access mode: x`, `invalid uri authority:
    /// host`, `no such vfs: x`, ...).
    pub message: String,
}

impl UriError {
    fn new(code: i32, message: String) -> UriError {
        UriError { code, message }
    }
}

impl ParsedUri {
    /// The value of query parameter `name` (its first occurrence), as
    /// `sqlite3_uri_parameter` finds it.
    pub fn parameter(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// `sqlite3_uri_boolean`: query parameter `name` read as a boolean
    /// (`1`/`yes`/`true`/`on` or a nonzero number), `default` when it is
    /// absent or none of those words.
    pub fn boolean(&self, name: &str, default: bool) -> bool {
        self.parameter(name)
            .map_or(default, |v| uri_bool(v, default))
    }

    /// Whether this names an in-memory database: `:memory:`, or
    /// `SQLITE_OPEN_MEMORY` (`mode=memory`), as `sqlite3BtreeOpen` decides.
    pub fn is_memory(&self) -> bool {
        self.path == ":memory:" || self.flags & OPEN_MEMORY != 0 || self.vfs_is("memdb")
    }

    /// Whether the open joins a shared cache (`cache=shared`, or
    /// `SQLITE_OPEN_SHAREDCACHE`): for an in-memory database only through a
    /// URI, as `sqlite3BtreeOpen` decides.
    pub fn shared_cache(&self) -> bool {
        self.flags & OPEN_SHAREDCACHE != 0
            && self.flags & OPEN_PRIVATECACHE == 0
            && (!self.is_memory() || self.flags & OPEN_URI != 0)
    }

    fn vfs_is(&self, name: &str) -> bool {
        self.vfs.as_deref() == Some(name)
    }
}

/// `sqlite3GetBoolean` (`sqlite3_uri_boolean`'s reading of a value).
pub fn uri_bool(v: &str, default: bool) -> bool {
    let b = v.as_bytes();
    if b.first().is_some_and(u8::is_ascii_digit) {
        // `sqlite3Atoi`: the leading digits.
        let n = b
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .fold(0u64, |n, &c| {
                n.saturating_mul(10).saturating_add((c - b'0') as u64)
            });
        return n != 0;
    }
    // `getSafetyLevel(z, 1, dflt)`.
    match v.to_ascii_lowercase().as_str() {
        "on" | "yes" | "true" => true,
        "no" | "off" | "false" => false,
        _ => default,
    }
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// `sqlite3ParseUri`: read `name` with the `SQLITE_OPEN_*` `flags` of the
/// open. A name is a URI when `flags` has [`OPEN_URI`] and it starts with
/// `file:`; otherwise it is the path as it is (and [`OPEN_URI`] is
/// cleared). `default_vfs` is the VFS asked for by the caller (`None`: the
/// default one); `vfs=` overrides it, and either must be one of
/// [`VFS_NAMES`].
pub fn parse(name: &str, flags: u32, default_vfs: Option<&str>) -> Result<ParsedUri, UriError> {
    let mut flags = flags;
    let mut vfs = default_vfs.map(String::from);
    let uri = name.as_bytes();
    let parsed = if flags & OPEN_URI != 0 && uri.starts_with(b"file:") {
        // The buffer `sqlite3ParseUri` builds: the path, then each
        // parameter's name and value, NUL-separated.
        let mut out: Vec<u8> = Vec::with_capacity(uri.len() + 4);
        let at = |i: usize| uri.get(i).copied().unwrap_or(0);
        let mut i = 5;
        // Discard the scheme and authority segments of the URI.
        if at(5) == b'/' && at(6) == b'/' {
            i = 7;
            while at(i) != 0 && at(i) != b'/' {
                i += 1;
            }
            if i != 7 && (i != 16 || &uri[7..16] != b"localhost") {
                return Err(UriError::new(
                    1,
                    alloc::format!("invalid uri authority: {}", lossy(&uri[7..i])),
                ));
            }
        }
        // 0: the path; 1: a parameter's name; 2: its value.
        let mut state = 0;
        loop {
            let mut c = at(i);
            if c == 0 || c == b'#' {
                break;
            }
            i += 1;
            if c == b'%'
                && let (Some(h), Some(l)) = (hex(at(i)), hex(at(i + 1)))
            {
                i += 2;
                let octet = (h << 4) | l;
                if octet == 0 {
                    // "%00": the rest of this path, name or value is ignored.
                    loop {
                        let c = at(i);
                        if c == 0
                            || c == b'#'
                            || (state == 0 && c == b'?')
                            || (state == 1 && (c == b'=' || c == b'&'))
                            || (state == 2 && c == b'&')
                        {
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                c = octet;
            } else if state == 1 && (c == b'&' || c == b'=') {
                if out.last() == Some(&0) {
                    // An empty parameter name: the parameter is ignored.
                    while at(i) != 0 && at(i) != b'#' && at(i - 1) != b'&' {
                        i += 1;
                    }
                    continue;
                }
                if c == b'&' {
                    out.push(0);
                } else {
                    state = 2;
                }
                c = 0;
            } else if (state == 0 && c == b'?') || (state == 2 && c == b'&') {
                c = 0;
                state = 1;
            }
            out.push(c);
        }
        if state == 1 {
            out.push(0);
        }
        // Split the buffer.
        let mut parts = out.split(|&b| b == 0);
        let path = lossy(parts.next().unwrap_or_default());
        let mut params = Vec::new();
        while let Some(k) = parts.next() {
            if k.is_empty() {
                break;
            }
            let v = parts.next().unwrap_or_default();
            params.push((lossy(k), lossy(v)));
        }
        flags |= OPEN_URI;
        for (k, v) in &params {
            if k == "vfs" {
                vfs = Some(v.clone());
                continue;
            }
            let (modes, mask, limit, kind): (&[(&str, u32)], u32, u32, &str) = match k.as_str() {
                "cache" => {
                    let mask = OPEN_SHAREDCACHE | OPEN_PRIVATECACHE;
                    (
                        &[("shared", OPEN_SHAREDCACHE), ("private", OPEN_PRIVATECACHE)],
                        mask,
                        mask,
                        "cache",
                    )
                }
                "mode" => {
                    let mask = OPEN_READONLY | OPEN_READWRITE | OPEN_CREATE | OPEN_MEMORY;
                    (
                        &[
                            ("ro", OPEN_READONLY),
                            ("rw", OPEN_READWRITE),
                            ("rwc", OPEN_READWRITE | OPEN_CREATE),
                            ("memory", OPEN_MEMORY),
                        ],
                        mask,
                        mask & flags,
                        "access",
                    )
                }
                _ => continue,
            };
            let Some(&(_, mode)) = modes.iter().find(|(z, _)| z == v) else {
                return Err(UriError::new(1, alloc::format!("no such {kind} mode: {v}")));
            };
            if mode & !OPEN_MEMORY > limit {
                return Err(UriError::new(
                    3,
                    alloc::format!("{kind} mode not allowed: {v}"),
                ));
            }
            flags = (flags & !mask) | mode;
        }
        ParsedUri {
            path,
            params,
            flags,
            vfs: None,
        }
    } else {
        flags &= !OPEN_URI;
        ParsedUri {
            path: String::from(name),
            params: Vec::new(),
            flags,
            vfs: None,
        }
    };
    if let Some(v) = &vfs
        && !VFS_NAMES.contains(&v.as_str())
    {
        return Err(UriError::new(1, alloc::format!("no such vfs: {v}")));
    }
    Ok(ParsedUri { vfs, ..parsed })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RWC: u32 = OPEN_READWRITE | OPEN_CREATE;

    fn ok(name: &str, flags: u32) -> ParsedUri {
        parse(name, flags, None).unwrap()
    }

    fn err(name: &str, flags: u32) -> (i32, String) {
        let e = parse(name, flags, None).unwrap_err();
        (e.code, e.message)
    }

    #[test]
    fn plain_names_and_disabled_uris() {
        let p = ok("file:a.db?mode=ro", RWC);
        assert_eq!(p.path, "file:a.db?mode=ro");
        assert_eq!(p.flags, RWC);
        let p = ok("a.db?mode=ro", RWC | OPEN_URI);
        assert_eq!(p.path, "a.db?mode=ro");
        assert_eq!(p.flags, RWC);
    }

    #[test]
    fn modes() {
        let p = ok("file:b.db?mode=ro", RWC | OPEN_URI);
        assert_eq!(
            (p.path.as_str(), p.flags),
            ("b.db", OPEN_READONLY | OPEN_URI)
        );
        assert_eq!(
            err("file:b.db?mode=x", RWC | OPEN_URI),
            (1, "no such access mode: x".into())
        );
        assert_eq!(
            err("file:b.db?mode=rwc", OPEN_READWRITE | OPEN_URI),
            (3, "access mode not allowed: rwc".into())
        );
        assert_eq!(
            err("file:b.db?mode=ro&mode=rw", RWC | OPEN_URI),
            (3, "access mode not allowed: rw".into())
        );
        assert_eq!(
            err("file:b.db?cache=foo", RWC | OPEN_URI),
            (1, "no such cache mode: foo".into())
        );
        // Parameter names are case-sensitive.
        assert_eq!(
            ok("file:b.db?MODE=ro", RWC | OPEN_URI).flags,
            RWC | OPEN_URI
        );
        let p = ok("file:m?mode=memory&cache=shared", RWC | OPEN_URI);
        assert!(p.is_memory() && p.shared_cache());
        assert!(ok("file::memory:", RWC | OPEN_URI).is_memory());
    }

    #[test]
    fn decoding_and_authority() {
        assert_eq!(
            ok("file:///tmp/c%20d.db", RWC | OPEN_URI).path,
            "/tmp/c d.db"
        );
        assert_eq!(
            ok("file://localhost/tmp/x.db", RWC | OPEN_URI).path,
            "/tmp/x.db"
        );
        assert_eq!(
            err("file://host/b.db", RWC | OPEN_URI),
            (1, "invalid uri authority: host".into())
        );
        assert_eq!(ok("file:f%00g.db?mode=rwc", RWC | OPEN_URI).path, "f");
        let p = ok("file:b.db#frag?mode=ro", RWC | OPEN_URI);
        assert_eq!((p.path.as_str(), p.params.len()), ("b.db", 0));
        let p = ok("file:b.db?=x&mode=ro&flag&a=b=c", RWC | OPEN_URI);
        assert_eq!(p.flags & 7, OPEN_READONLY);
        assert_eq!(p.parameter("flag"), Some(""));
        assert_eq!(p.parameter("a"), Some("b=c"));
        assert_eq!(
            err("file:b.db?vfs=nope", RWC | OPEN_URI),
            (1, "no such vfs: nope".into())
        );
    }

    #[test]
    fn booleans() {
        let p = ok(
            "file:b.db?immutable=1&nolock=yes&x=0&y=junk",
            RWC | OPEN_URI,
        );
        assert!(p.boolean("immutable", false));
        assert!(p.boolean("nolock", false));
        assert!(!p.boolean("x", true));
        assert!(p.boolean("y", true));
        assert!(!p.boolean("absent", false));
    }
}
