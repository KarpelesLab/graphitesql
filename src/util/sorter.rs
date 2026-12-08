//! SQLite's in-memory sort (`vdbeSorterSort` / `vdbeSorterMerge` in
//! vdbesort.c), reproduced comparison for comparison.
//!
//! A user collation can observe every comparison a sort makes — how many,
//! in which order, and with which argument on the left — so `ORDER BY` uses
//! this rather than the standard library's sort. SQLite's sorter keeps its
//! records in a linked list built by *prepending* each new record, then
//! merge-sorts it bottom-up with 64 power-of-two slots: every record is merged
//! into slot 0, carrying into slot `i + 1` while slot `i` is occupied, and the
//! slots are finally merged from the smallest up. A merge compares the heads
//! of its two lists, taking the left (newer) one on ties.

use alloc::vec::Vec;
use core::cmp::Ordering;

/// Sort `items` exactly as SQLite's in-memory sorter orders records inserted
/// in this order, calling `cmp` with the same argument pairs in the same
/// sequence. Equal items keep their input order (ties take the older run).
pub fn sqlite_sort_by<T>(items: Vec<T>, mut cmp: impl FnMut(&T, &T) -> Ordering) -> Vec<T> {
    const NIL: usize = usize::MAX;
    let n = items.len();
    if n < 2 {
        return items;
    }
    // Singly linked lists threaded through `next`, holding indices into `items`.
    let mut next = alloc::vec![NIL; n];
    let mut merge = |next: &mut [usize], mut p1: usize, mut p2: usize| -> usize {
        let mut head = NIL;
        let mut tail = NIL;
        let mut link = |next: &mut [usize], node: usize| {
            if tail == NIL {
                head = node;
            } else {
                next[tail] = node;
            }
            tail = node;
        };
        loop {
            if cmp(&items[p1], &items[p2]) != Ordering::Greater {
                link(next, p1);
                p1 = next[p1];
                if p1 == NIL {
                    link(next, p2);
                    break;
                }
            } else {
                link(next, p2);
                p2 = next[p2];
                if p2 == NIL {
                    link(next, p1);
                    break;
                }
            }
        }
        head
    };
    let mut slots = [NIL; 64];
    // The list is walked newest-first (records were prepended).
    for idx in (0..n).rev() {
        let mut p = idx;
        let mut i = 0;
        while slots[i] != NIL {
            p = merge(&mut next, p, slots[i]);
            slots[i] = NIL;
            i += 1;
        }
        slots[i] = p;
    }
    let mut p = NIL;
    for &slot in slots.iter().filter(|&&s| s != NIL) {
        p = if p == NIL {
            slot
        } else {
            merge(&mut next, p, slot)
        };
    }
    let mut items: Vec<Option<T>> = items.into_iter().map(Some).collect();
    let mut out = Vec::with_capacity(n);
    while p != NIL {
        out.push(items[p].take().expect("each index appears once"));
        p = next[p];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::sqlite_sort_by;
    use alloc::format;
    use alloc::string::String;
    use alloc::vec::Vec;

    fn trace(data: &[&str]) -> (Vec<String>, String) {
        let mut log = Vec::new();
        let out = sqlite_sort_by(data.to_vec(), |a, b| {
            log.push(format!("{a}:{b}"));
            a.cmp(b)
        });
        (log, out.concat())
    }

    #[test]
    fn matches_sqlite_comparison_sequence() {
        // Recorded from SQLite with a logging collation.
        let (log, out) = trace(&["d", "b", "e", "a", "c"]);
        assert_eq!(log.join(" "), "a:c b:e b:a b:c e:c d:a d:b d:c d:e");
        assert_eq!(out, "abcde");
        let (log, out) = trace(&["c", "a", "b", "a", "c", "b", "d"]);
        assert_eq!(
            log.join(" "),
            "b:d a:c a:b c:b c:d a:b c:a c:b a:a b:a b:b c:b c:c"
        );
        assert_eq!(out, "aabbccd");
        assert_eq!(trace(&[]).1, "");
        assert_eq!(trace(&["x"]).0.len(), 0);
    }

    #[test]
    fn sorts_larger_inputs() {
        let v: Vec<u32> = (0..1000u32)
            .map(|i| i.wrapping_mul(2_654_435_761) % 997)
            .collect();
        let mut want = v.clone();
        want.sort();
        assert_eq!(sqlite_sort_by(v, |a, b| a.cmp(b)), want);
    }
}
