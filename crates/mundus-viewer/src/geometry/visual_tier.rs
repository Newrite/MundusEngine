//! Color-view choice among resident, cook-authorized tiers of one mesh.
use std::cmp::Reverse;

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Rank {
    Fallback(Reverse<usize>),
    Accepted(usize),
}

/// Prefer the coarsest tier satisfying this view's policy. If all qualifying
/// tiers are pending, keep the finest available geometry. The shared entity's
/// assigned mesh has no role in the ranking.
pub(super) fn select<T>(
    candidates: impl Iterator<Item = (usize, T)>,
    acceptable: impl Fn(usize) -> bool,
) -> Option<(usize, T)> {
    candidates.max_by_key(|&(level, _)| {
        if acceptable(level) {
            Rank::Accepted(level)
        } else {
            Rank::Fallback(Reverse(level))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_and_partial_bands_are_independent_of_candidate_order() {
        for (levels, near, middle, far) in [
            (vec![2, 0, 1], 0, 1, 2),
            (vec![1, 0, 2], 0, 1, 2),
            (vec![2, 0], 0, 0, 2),
            (vec![2, 1], 1, 1, 2),
            (vec![2], 2, 2, 2),
        ] {
            for (band, expected) in [(0, near), (1, middle), (2, far)] {
                assert_eq!(
                    select(levels.iter().map(|&l| (l, l)), |l| l <= band),
                    Some((expected, expected))
                );
            }
        }
        assert_eq!(select(std::iter::empty::<(usize, u8)>(), |_| true), None);
    }
}
