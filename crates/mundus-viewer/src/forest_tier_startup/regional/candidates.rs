//! Keep parent-first streaming priority without qualifying covered children.

use std::{cmp::Reverse, collections::BTreeSet};

use mundus_world::hlod::{HlodLevel, HlodNode};

use super::has_ancestor;

#[derive(Default)]
pub(super) struct Candidates {
    hits: [Vec<usize>; HlodLevel::ALL.len()],
    eligible: Vec<(usize, u64)>,
    next_level: usize,
    pub(super) skipped: usize,
}

impl Candidates {
    pub(super) fn begin(&mut self) {
        for level in &mut self.hits {
            level.clear();
        }
        self.eligible.clear();
        self.next_level = self.hits.len();
        self.skipped = 0;
    }

    pub(super) fn push(&mut self, index: usize, level: HlodLevel) {
        self.hits[level as usize].push(index);
    }

    /// Evaluate each level after the coarser offers have had a chance to own it.
    /// An ancestor waiting for backing leaves its descendants eligible.
    pub(super) fn next(
        &mut self,
        node_at: impl Fn(usize) -> HlodNode,
        covered: &BTreeSet<HlodNode>,
        mut qualify: impl FnMut(usize) -> Option<u64>,
    ) -> Option<(usize, u64)> {
        while self.eligible.is_empty() {
            self.next_level = self.next_level.checked_sub(1)?;
            for index in self.hits[self.next_level].drain(..) {
                if has_ancestor(covered, node_at(index)) {
                    self.skipped += 1;
                    continue;
                }
                if let Some(rows) = qualify(index) {
                    self.eligible.push((index, rows));
                }
            }
            self.eligible
                .sort_unstable_by_key(|&(index, rows)| (rows, Reverse(node_at(index))));
        }
        self.eligible.pop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_parents_skip_descendant_qualification_and_preserve_fallback_order() {
        let nodes = [
            HlodNode::new(HlodLevel::Cell256, [-4, 0]).unwrap(),
            HlodNode::new(HlodLevel::Cell512, [-2, 0]).unwrap(),
            HlodNode::new(HlodLevel::Cell1024, [-1, 0]).unwrap(),
            HlodNode::new(HlodLevel::Cell1024, [0, 0]).unwrap(),
            HlodNode::new(HlodLevel::Cell512, [0, 0]).unwrap(),
            HlodNode::new(HlodLevel::Cell512, [0, 1]).unwrap(),
            HlodNode::new(HlodLevel::Cell256, [0, 0]).unwrap(),
        ];
        let rows = [90, 100, 20, 30, 40, 40, 70];
        let mut candidates = Candidates::default();
        candidates.begin();
        for (index, node) in nodes.iter().enumerate().rev() {
            candidates.push(index, node.level());
        }
        let mut qualified = Vec::new();
        let mut covered = BTreeSet::new();
        let mut offered = Vec::new();
        while let Some((index, _)) = candidates.next(
            |index| nodes[index],
            &covered,
            |index| {
                qualified.push(index);
                Some(rows[index])
            },
        ) {
            offered.push(index);
            // The other parent and its children are still waiting for backing.
            if index == 2 {
                covered.insert(nodes[index]);
            }
        }
        assert_eq!(offered, [3, 2, 4, 5, 6]);
        qualified.sort_unstable();
        assert_eq!(qualified, [2, 3, 4, 5, 6]);
        assert_eq!(candidates.skipped, 2);

        // A withdrawn cut keeps no prior-frame ownership or results.
        candidates.begin();
        candidates.push(0, nodes[0].level());
        assert_eq!(
            candidates.next(
                |index| nodes[index],
                &BTreeSet::new(),
                |index| Some(rows[index])
            ),
            Some((0, 90))
        );
        assert_eq!(candidates.skipped, 0);
    }
}
