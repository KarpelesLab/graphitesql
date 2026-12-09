//! B-tree layer: the table and index trees that hold all user data.
//!
//! Built on the [`pager`](crate::pager), this module parses b-tree pages
//! ([`page`]) and provides cursors ([`cursor`]) that iterate and seek within a
//! tree. It deals in raw record *payloads* (byte slices); turning a payload into
//! typed column [`Value`](crate::Value)s is the `format::record` layer's job
//! (Phase 3).
//!
//! This phase is read-only. Insertion, deletion, and page balancing arrive in
//! Phase 6.

pub(crate) mod bulk;
mod cellops;
pub mod cursor;
pub(crate) mod engine;
pub mod index_seek;
pub mod index_writer;
pub mod page;
pub mod ptrmap;
pub mod writer;

pub use cursor::{IndexCursor, TableCursor};
pub use index_seek::{
    index_range_records, index_range_rowids, index_seek_records, index_seek_rowids,
};
pub use index_writer::{
    build_index, clear_index, create_index_root, delete_index, free_tree, insert_index,
    replace_index_contents,
};
pub use page::{BtreePage, IndexCell, PageType, Payload, TableLeafCell};
pub use writer::{
    clear_table, create_table_root, delete_table, insert_table, table_has_empty_leaf,
};
