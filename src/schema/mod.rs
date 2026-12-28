//! The schema catalog: graphitesql's view of what tables and indexes exist.
//!
//! SQLite stores its own schema as ordinary rows in a table b-tree rooted at
//! **page 1**, called `sqlite_schema` (historically `sqlite_master`). Each row
//! has five columns:
//!
//! | # | column     | meaning |
//! |---|------------|---------|
//! | 0 | `type`     | `"table"`, `"index"`, `"view"`, or `"trigger"` |
//! | 1 | `name`     | object name |
//! | 2 | `tbl_name` | table the object is attached to |
//! | 3 | `rootpage` | b-tree root page (0 for views/triggers) |
//! | 4 | `sql`      | the `CREATE` statement text (NULL for auto indexes) |
//!
//! Reading this is the first thing any connection does: it bootstraps from the
//! header (page 1) to a catalog the query layer can resolve names against.

use crate::btree::TableCursor;
use crate::error::{Error, Result};
use crate::format::TextEncoding;
use crate::format::record::decode_record;
use crate::pager::PageSource;
use crate::sql::ast::Statement;
use crate::value::Value;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::any::Any;
use core::cell::{OnceCell, RefCell};

/// The page number of the `sqlite_schema` table b-tree root.
pub const SCHEMA_ROOT_PAGE: u32 = 1;

/// The kind of a schema object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectType {
    /// A table.
    Table,
    /// An index.
    Index,
    /// A view.
    View,
    /// A trigger.
    Trigger,
}

impl ObjectType {
    fn parse(s: &str) -> Result<ObjectType> {
        Ok(match s {
            "table" => ObjectType::Table,
            "index" => ObjectType::Index,
            "view" => ObjectType::View,
            "trigger" => ObjectType::Trigger,
            other => {
                return Err(Error::Corrupt(format!(
                    "unknown schema object type {other:?}"
                )));
            }
        })
    }
}

/// One row of `sqlite_schema`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaObject {
    /// What kind of object this is.
    pub obj_type: ObjectType,
    /// The object's name.
    pub name: String,
    /// The table this object is attached to.
    pub tbl_name: String,
    /// The b-tree root page (0 for views and triggers).
    pub rootpage: u32,
    /// The `CREATE` statement text, if any.
    pub sql: Option<String>,
}

/// The whole schema catalog: every object in `sqlite_schema`.
#[derive(Debug, Clone, Default)]
pub struct Schema {
    objects: Vec<SchemaObject>,
    /// Parsed `CREATE …` statements of this catalog's objects, keyed by their
    /// SQL text — SQLite parses its schema once per schema load (`sqlite3Init`)
    /// rather than on every statement that touches a table. Parsing is a pure
    /// function of the text, and a catalog is immutable once read (a schema
    /// change re-reads a fresh `Schema`), so entries never go stale.
    parsed: RefCell<BTreeMap<String, Rc<Statement>>>,
    /// Derived per-object metadata memoized by the query layer (a table's
    /// resolved column/constraint description, its index list, …), keyed by a
    /// caller-chosen string. Like [`parsed`](Self::parsed), every entry is a
    /// pure function of this immutable catalog, so it lives exactly as long as
    /// the catalog: a schema change re-reads a fresh `Schema` with an empty
    /// memo (SQLite likewise keeps its `Table`/`Index` objects in the schema
    /// hash and rebuilds them only on a schema reload). Type-erased so this
    /// module need not know the executor's types.
    memo: RefCell<BTreeMap<String, Rc<dyn Any>>>,
    /// The header's schema cookie when this catalog was read. SQLite bumps the
    /// cookie on every schema change, so a matching cookie means the catalog
    /// is still current (SQLite's `schemaIsValid` check) and need not be
    /// re-read. See [`is_current`](Self::is_current).
    cookie: u32,
    /// A newer catalog that supersedes this one (see [`supersede`](Schema::supersede)).
    newer: OnceCell<Box<Schema>>,
    // Text encoding (field appended at the end):
    /// The header's text encoding when this catalog was read
    /// (`SQLITE_UTF8` = 1, `SQLITE_UTF16LE` = 2, `SQLITE_UTF16BE` = 3; 0 for
    /// a catalog not read from a file, i.e. UTF-8).
    text_enc: u8,
    /// One [`memo`](Self::memo) entry kept outside the keyed map, for the
    /// per-statement lookup of the VM's prepared programs
    /// ([`memo_slot`](Self::memo_slot)); cleared with the memo.
    slot: RefCell<Option<Rc<dyn Any>>>,
}

impl Schema {
    /// Read and parse the entire `sqlite_schema` table from the database.
    pub fn read(pager: &dyn PageSource) -> Result<Schema> {
        let encoding = pager.header().text_encoding;
        let mut objects = Vec::new();
        let mut cur = TableCursor::new(pager, SCHEMA_ROOT_PAGE);
        let mut ok = cur.first()?;
        while ok {
            let cols = decode_record(&cur.payload()?, encoding)?;
            // The empty placeholder row a running CREATE TABLE … AS SELECT
            // has inserted (`sqlite3EndTable` fills it in later): not an
            // object yet. SQLite's schema in memory has no entry for it.
            if cols.iter().all(|v| matches!(v, Value::Null)) {
                ok = cur.next()?;
                continue;
            }
            objects.push(parse_schema_row(&cols)?);
            ok = cur.next()?;
        }
        Ok(Schema {
            objects,
            parsed: RefCell::default(),
            memo: RefCell::default(),
            cookie: pager.header().schema_cookie,
            newer: OnceCell::new(),
            text_enc: match encoding {
                TextEncoding::Utf8 => 1,
                TextEncoding::Utf16Le => 2,
                TextEncoding::Utf16Be => 3,
            },
            slot: RefCell::default(),
        })
    }

    /// The text encoding of the database this catalog was read from
    /// (`ENC(db)`: 1 UTF-8, 2 UTF-16le, 3 UTF-16be).
    pub fn text_enc(&self) -> u8 {
        self.cur().text_enc.max(1)
    }

    /// Whether this catalog still matches `pager`'s schema: true when the
    /// header's schema cookie is unchanged since [`read`](Self::read). Every
    /// schema change (DDL, here or in another connection) bumps the cookie, so
    /// a caller can skip re-reading `sqlite_schema` after a statement that left
    /// it alone.
    pub fn is_current(&self, pager: &dyn PageSource) -> bool {
        self.cur().cookie == pager.header().schema_cookie
    }

    /// The schema cookie this catalog was loaded at (SQLite's
    /// `DbSchema.schema_cookie`, compared against the file by `schemaIsValid` /
    /// `OP_Transaction`).
    pub fn cookie(&self) -> u32 {
        self.cur().cookie
    }

    /// Stamp this freshly read catalog with the cookie read from page 1 of the
    /// file it was loaded from. A pager's parsed header can lag the file
    /// between transactions (it is refreshed when a write lock is taken), while
    /// page 1 itself is read fresh; recording the page-1 cookie keeps a reload
    /// done at a read-transaction start from looking stale forever.
    pub fn with_cookie(mut self, cookie: u32) -> Schema {
        self.cookie = cookie;
        self
    }

    /// Parse one of this catalog's `CREATE …` statements (`sql` is normally a
    /// [`SchemaObject::sql`]), memoized so repeated lookups of the same table,
    /// index, view, or trigger share one parse. Errors are not cached.
    pub fn parse_sql(&self, sql: &str) -> Result<Rc<Statement>> {
        if let Some(stmt) = self.cur().parsed.borrow().get(sql) {
            return Ok(Rc::clone(stmt));
        }
        let stmt = Rc::new(crate::sql::parser::parse_schema(sql)?);
        self.cur()
            .parsed
            .borrow_mut()
            .insert(String::from(sql), Rc::clone(&stmt));
        Ok(stmt)
    }

    /// Memoize a value derived from this catalog under `key`: return the
    /// cached `Rc<T>` when present, else run `build`, cache, and return it.
    /// `build` must be a pure function of this catalog (it may itself consult
    /// the memo). Errors are not cached. A key reused with a different `T` is
    /// treated as a miss and overwritten.
    pub fn memo<T: Any>(&self, key: &str, build: impl FnOnce() -> Result<T>) -> Result<Rc<T>> {
        if let Some(v) = self.cur().memo.borrow().get(key)
            && let Ok(t) = Rc::clone(v).downcast::<T>()
        {
            return Ok(t);
        }
        let v = Rc::new(build()?);
        self.cur()
            .memo
            .borrow_mut()
            .insert(String::from(key), Rc::clone(&v) as Rc<dyn Any>);
        Ok(v)
    }

    /// The [`memo`](Self::memo) entry `key`, if one of type `T` is present
    /// (nothing is built).
    pub fn memo_get<T: Any>(&self, key: &str) -> Option<Rc<T>> {
        let v = Rc::clone(self.cur().memo.borrow().get(key)?);
        v.downcast::<T>().ok()
    }

    /// Every [`memo`](Self::memo) entry of type `T` whose key starts with
    /// `prefix`, in key order.
    pub fn memo_values<T: Any>(&self, prefix: &str) -> Vec<Rc<T>> {
        self.cur()
            .memo
            .borrow()
            .range::<str, _>((
                core::ops::Bound::Included(prefix),
                core::ops::Bound::Unbounded,
            ))
            .take_while(|(k, _)| k.starts_with(prefix))
            .filter_map(|(_, v)| Rc::clone(v).downcast::<T>().ok())
            .collect()
    }

    /// Drop every [`memo`](Self::memo) entry (for a change outside the
    /// catalog that derived metadata depends on, e.g. a newly registered
    /// collating sequence).
    pub fn clear_memo(&self) {
        let cur = self.cur();
        cur.memo.borrow_mut().clear();
        *cur.slot.borrow_mut() = None;
    }

    /// Like [`memo`](Self::memo) for a single value looked up on every
    /// statement: kept in its own slot, so no keyed lookup is needed. Only one
    /// type may use it.
    pub fn memo_slot<T: Any>(&self, build: impl FnOnce() -> T) -> Rc<T> {
        let cur = self.cur();
        if let Some(v) = &*cur.slot.borrow()
            && let Ok(t) = Rc::clone(v).downcast::<T>()
        {
            return t;
        }
        let v = Rc::new(build());
        *cur.slot.borrow_mut() = Some(Rc::clone(&v) as Rc<dyn Any>);
        v
    }

    /// [`memo_slot`](Self::memo_slot) lending the slot's value: the
    /// per-statement lookup of the VM's prepared programs, which takes no
    /// reference count on the slot.
    #[inline]
    pub fn memo_slot_ref<T: Any>(&self, build: impl FnOnce() -> T) -> core::cell::Ref<'_, T> {
        let cur = self.cur();
        match core::cell::Ref::filter_map(cur.slot.borrow(), |v| {
            v.as_deref().and_then(|v| v.downcast_ref::<T>())
        }) {
            Ok(t) => t,
            Err(old) => {
                drop(old);
                *cur.slot.borrow_mut() = Some(Rc::new(build()) as Rc<dyn Any>);
                core::cell::Ref::map(cur.slot.borrow(), |v| {
                    v.as_deref()
                        .and_then(|v| v.downcast_ref::<T>())
                        .expect("just stored")
                })
            }
        }
    }

    /// All objects, in `sqlite_schema` (rowid) order.
    pub fn objects(&self) -> &[SchemaObject] {
        &self.cur().objects
    }

    /// Find a table by name. Like SQLite, names match ASCII case-insensitively.
    pub fn table(&self, name: &str) -> Option<&SchemaObject> {
        self.find(ObjectType::Table, name)
    }

    /// Find an index by name.
    pub fn index(&self, name: &str) -> Option<&SchemaObject> {
        self.find(ObjectType::Index, name)
    }

    /// All indexes attached to the named table.
    pub fn indexes_on<'a>(&'a self, table: &'a str) -> impl Iterator<Item = &'a SchemaObject> + 'a {
        self.cur().objects.iter().filter(move |o| {
            o.obj_type == ObjectType::Index && o.tbl_name.eq_ignore_ascii_case(table)
        })
    }

    fn find(&self, ty: ObjectType, name: &str) -> Option<&SchemaObject> {
        self.cur()
            .objects
            .iter()
            .find(|o| o.obj_type == ty && o.name.eq_ignore_ascii_case(name))
    }

    /// The newest catalog in the supersession chain (see
    /// [`supersede`](Self::supersede)); `self` when none was installed.
    fn cur(&self) -> &Schema {
        let mut s = self;
        while let Some(n) = s.newer.get() {
            s = n;
        }
        s
    }

    /// Replace this catalog through a shared reference: every accessor from
    /// now on answers from `newer`. Used when another connection sharing the
    /// cache changed the schema and the statement about to run only has
    /// `&Connection` (SQLite re-reads the schema before preparing it). The
    /// superseded catalogs stay allocated until the owner next assigns a fresh
    /// `Schema`, so references handed out earlier remain valid.
    pub fn supersede(&self, newer: Schema) {
        let mut s = self;
        loop {
            match s.newer.get() {
                Some(n) => s = n,
                None => {
                    let _ = s.newer.set(Box::new(newer));
                    return;
                }
            }
        }
    }
}

fn parse_schema_row(cols: &[Value]) -> Result<SchemaObject> {
    if cols.len() < 5 {
        return Err(Error::Corrupt(format!(
            "sqlite_schema row has {} columns, expected 5",
            cols.len()
        )));
    }
    let text = |v: &Value| -> Result<String> {
        match v {
            Value::Text(s) => Ok(String::from(s.as_str())),
            _ => Err(Error::Corrupt("expected text in sqlite_schema".into())),
        }
    };
    let obj_type = ObjectType::parse(&text(&cols[0])?)?;
    let name = text(&cols[1])?;
    let tbl_name = text(&cols[2])?;
    let rootpage = match &cols[3] {
        Value::Integer(i) => *i as u32,
        Value::Null => 0,
        _ => {
            return Err(Error::Corrupt(
                "sqlite_schema rootpage not an integer".into(),
            ));
        }
    };
    let sql = match &cols[4] {
        Value::Text(s) => Some(String::from(s.as_str())),
        Value::Null => None,
        _ => return Err(Error::Corrupt("sqlite_schema sql not text".into())),
    };
    Ok(SchemaObject {
        obj_type,
        name,
        tbl_name,
        rootpage,
        sql,
    })
}
