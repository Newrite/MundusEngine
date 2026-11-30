//! Aligned spatial addresses for the main-view HLOD tree.

use crate::{WorldError, invalid};

/// A spatial level, from the 128 m leaves to the 1024 m roots.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum HlodLevel {
    Cell128,
    Cell256,
    Cell512,
    Cell1024,
}

impl HlodLevel {
    pub const ALL: [Self; 4] = [Self::Cell128, Self::Cell256, Self::Cell512, Self::Cell1024];

    pub const fn width_meters(self) -> u32 {
        128 << self.index()
    }

    pub(crate) const fn index(self) -> usize {
        self as usize
    }
}

/// Signed grid coordinates at one level. World, space and profile identify the
/// owner's tree separately from this spatial address.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct HlodNode {
    level: HlodLevel,
    xz: [i128; 2],
}

impl HlodNode {
    pub fn new(level: HlodLevel, xz: [i128; 2]) -> Result<Self, WorldError> {
        let leaf_span = 1_i128 << level.index();
        if xz
            .into_iter()
            .any(|axis| axis.checked_mul(leaf_span).is_none())
        {
            return Err(invalid("HLOD node coordinates do not fit the leaf grid"));
        }
        Ok(Self { level, xz })
    }

    pub fn from_world_xz(level: HlodLevel, position: [f32; 2]) -> Result<Self, WorldError> {
        if position.into_iter().any(|axis| !axis.is_finite()) {
            return Err(invalid("HLOD node position must be finite"));
        }
        let width = f64::from(level.width_meters());
        Self::new(
            level,
            position.map(|axis| (f64::from(axis) / width).floor() as i128),
        )
    }

    pub const fn level(self) -> HlodLevel {
        self.level
    }

    pub const fn xz(self) -> [i128; 2] {
        self.xz
    }

    pub fn parent(self) -> Option<Self> {
        let level = *HlodLevel::ALL.get(self.level.index() + 1)?;
        Some(Self {
            level,
            xz: self.xz.map(|axis| axis.div_euclid(2)),
        })
    }

    /// Whether the other address is this node or one of its descendants.
    #[inline]
    pub fn contains(self, mut other: Self) -> bool {
        while other.level < self.level {
            let Some(parent) = other.parent() else {
                return false;
            };
            other = parent;
        }
        other == self
    }

    /// Four child addresses in X-major, Z-minor order. Leaves have no children.
    pub fn children(self) -> Option<[Self; 4]> {
        let level = HlodLevel::ALL[self.level.index().checked_sub(1)?];
        let [x, z] = self.xz.map(|axis| axis * 2);
        Some([[x, z], [x, z + 1], [x + 1, z], [x + 1, z + 1]].map(|xz| Self { level, xz }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containment_is_inclusive_and_respects_negative_grid_boundaries() {
        let root = HlodNode::new(HlodLevel::Cell1024, [-1, -1]).unwrap();
        let inside = HlodNode::new(HlodLevel::Cell128, [-8, -1]).unwrap();
        let outside_west = HlodNode::new(HlodLevel::Cell128, [-9, -1]).unwrap();
        let outside_north = HlodNode::new(HlodLevel::Cell128, [-8, 0]).unwrap();
        let neighbor = HlodNode::new(HlodLevel::Cell1024, [-2, -1]).unwrap();

        assert!(root.contains(root));
        assert!(root.contains(inside));
        assert!(!inside.contains(root));
        assert!(!root.contains(outside_west));
        assert!(!root.contains(outside_north));
        assert!(!root.contains(neighbor));
    }

    #[test]
    fn all_four_levels_partition_positive_and_negative_coordinates() {
        assert_eq!(
            HlodLevel::ALL.map(HlodLevel::width_meters),
            [128, 256, 512, 1024]
        );
        for pair in HlodLevel::ALL.windows(2) {
            let [child_level, parent_level] = [pair[0], pair[1]];
            for (parent, expected) in [
                ([1, 2], [[2, 4], [2, 5], [3, 4], [3, 5]]),
                ([-2, -3], [[-4, -6], [-4, -5], [-3, -6], [-3, -5]]),
            ] {
                let parent = HlodNode::new(parent_level, parent).unwrap();
                let children = parent.children().unwrap();
                assert_eq!(children.map(HlodNode::xz), expected);
                assert!(children.into_iter().all(|child| child.level() == child_level && child.parent() == Some(parent)));
            }
        }
        let mut node = HlodNode::from_world_xz(HlodLevel::Cell128, [-0.5, -128.0]).unwrap();
        assert_eq!(node.xz(), [-1, -1]);
        assert_eq!(node.children(), None);
        for level in HlodLevel::ALL.into_iter().skip(1) {
            node = node.parent().unwrap();
            assert_eq!(
                node,
                HlodNode::from_world_xz(level, [-0.5, -128.0]).unwrap()
            );
        }
        assert_eq!(node.parent(), None);
    }

    #[test]
    fn construction_guards_the_outermost_representable_footprints() {
        assert!(HlodNode::new(HlodLevel::Cell1024, [i128::MIN, i128::MAX]).is_err());
        assert!(HlodNode::from_world_xz(HlodLevel::Cell128, [f32::NAN, 0.0]).is_err());
        let root = HlodNode::new(HlodLevel::Cell1024, [i128::MIN / 8, i128::MAX / 8]).unwrap();
        let corner_leaf = root.children().unwrap()[1].children().unwrap()[1]
            .children()
            .unwrap()[1];
        assert_eq!(corner_leaf.xz(), [i128::MIN, i128::MAX]);
        assert_eq!(
            corner_leaf.parent().unwrap().parent().unwrap().parent(),
            Some(root)
        );
    }
}
