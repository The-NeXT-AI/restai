//! Explicit, balanced mode order; benchmark control only, never runtime policy.
pub fn indices(count: usize, round: usize, offset: usize, reverse: bool) -> Vec<usize> {
    assert!(count > 0);
    let start = (round % count + offset % count) % count;
    (0..count)
        .map(|i| {
            if reverse {
                (start + count - i) % count
            } else {
                (start + i) % count
            }
        })
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_mode_occupies_every_position_in_a_cycle() {
        for n in [1, 2, 5, 6, 10, 20] {
            for reverse in [false, true] {
                let rows: Vec<_> = (0..n).map(|r| indices(n, r, n + 2, reverse)).collect();
                for i in 0..n {
                    let mut column: Vec<_> = rows.iter().map(|r| r[i]).collect();
                    column.sort_unstable();
                    assert_eq!(column, (0..n).collect::<Vec<_>>());
                }
            }
        }
    }
    #[test]
    fn explicit_offset_and_mirror_are_exact() {
        assert_eq!(indices(6, 1, 2, false), vec![3, 4, 5, 0, 1, 2]);
        assert_eq!(indices(6, 1, 2, true), vec![3, 2, 1, 0, 5, 4]);
    }
}
