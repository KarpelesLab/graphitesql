//! The VDBE sorter (vdbesort.c): `OP_SorterSort`'s in-memory sort.

use super::cursor::Sorter;
use super::mem::Mem;
use super::record::*;
use crate::vm::schema::KeyInfo;
use alloc::vec::Vec;

impl Sorter {
    /// `sqlite3VdbeSorterRewind` → `vdbeSorterSort`: SQLite's in-memory
    /// merge sort over the prepend-built record list (64 power-of-two
    /// slots), reproduced comparison for comparison by
    /// `util::sorter::sqlite_sort_by` — a user collation observes exactly
    /// SQLite's calls. Each comparison is `vdbeSorterCompare(p1, p2)`: the
    /// right-hand record is unpacked and compared against the left one's
    /// packed key. Equal keys keep their insertion order.
    pub fn sort(&mut self, ki: &KeyInfo) {
        self.pos = 0;
        let mut scratch: Vec<Mem> = Vec::new();
        let records = core::mem::take(&mut self.records);
        self.records = crate::util::sorter::sqlite_sort_by(records, |a, b| {
            record_unpack(ki, b, &mut scratch);
            let n = (ki.n_key_field as usize).min(scratch.len()) as u16;
            let mut r = UnpackedRecord::new(ki, &scratch, n, 0);
            sqlite3_vdbe_record_compare(a, &mut r).cmp(&0)
        });
    }
}
