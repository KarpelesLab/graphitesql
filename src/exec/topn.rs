//! Top-N selection for `ORDER BY … LIMIT n` with no index to walk.
//!
//! SQLite keeps an `ORDER BY` with a `LIMIT` in a bounded sorter: once it
//! holds `LIMIT + OFFSET` rows, each new row either displaces the current
//! largest or is dropped, so only the leading rows are ever fully ordered.
//! [`sort_prefix`] gives the same result as a stable sort followed by a
//! truncation, without ordering the rows past the cut.

use alloc::vec::Vec;
use core::cmp::Ordering;

/// Reorder `rows` so that its first `min(k, len)` elements are the ones a
/// stable sort under `cmp` would put first, in that order, and drop the
/// rest. Ties keep their input order, exactly as with `sort_by` + `truncate`.
pub(super) fn sort_prefix<T>(rows: &mut Vec<T>, k: usize, cmp: impl Fn(&T, &T) -> Ordering) {
    let n = rows.len();
    // Selection only pays off when the cut is well inside the input.
    if k == 0 {
        rows.clear();
        return;
    }
    if k.saturating_mul(4) >= n {
        rows.sort_by(&cmp);
        rows.truncate(k);
        return;
    }
    // Rank by (key, input position): a total order, so the unstable selection
    // and sort below reproduce the stable order.
    let by = |&a: &usize, &b: &usize| cmp(&rows[a], &rows[b]).then(a.cmp(&b));
    let mut order: Vec<usize> = (0..n).collect();
    order.select_nth_unstable_by(k - 1, by);
    order.truncate(k);
    order.sort_unstable_by(by);
    let mut slots: Vec<Option<T>> = core::mem::take(rows).into_iter().map(Some).collect();
    rows.extend(order.into_iter().filter_map(|i| slots[i].take()));
}

#[cfg(test)]
mod tests {
    use super::sort_prefix;
    use alloc::vec::Vec;

    #[test]
    fn matches_stable_sort_then_truncate() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for len in [0usize, 1, 5, 40, 300] {
            for k in [0usize, 1, 3, 10, 299, 400] {
                let rows: Vec<(u8, usize)> = (0..len)
                    .map(|i| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        ((seed % 7) as u8, i)
                    })
                    .collect();
                let mut want = rows.clone();
                want.sort_by_key(|a| a.0);
                want.truncate(k);
                let mut got = rows;
                sort_prefix(&mut got, k, |a, b| a.0.cmp(&b.0));
                assert_eq!(got, want, "len {len} k {k}");
            }
        }
    }
}
