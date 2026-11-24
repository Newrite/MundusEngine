use mundus_world::{TerrainLayout, TerrainTile};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct CoverTile {
    pub tile: TerrainTile,
    pub stitch_mask: u8,
}

/// Select a complete, 2:1-balanced leaf cover in quadtree order (X varies first).
///
/// Eye coordinates are fractional base-page units relative to the grid origin.
/// Each coordinate clamps to the grid bounds, with NaN treated as zero.
/// The minimum level clamps to the root level. An empty grid has no cover.
pub(super) fn select_cover(
    layout: &TerrainLayout,
    eye_page: [f64; 2],
    minimum_level: u8,
) -> Vec<CoverTile> {
    let Some(root) = layout.overview_root() else {
        return Vec::new();
    };
    let page_counts = layout.page_counts();
    let selection = CoverSelection {
        layout,
        page_counts,
        splits: Splits::Distance {
            eye: std::array::from_fn(|axis| {
                eye_page[axis].max(0.0).min(f64::from(page_counts[axis]))
            }),
            minimum_level: minimum_level.min(root.level),
        },
    };
    let mut cover = Vec::new();
    selection.visit(root, &mut cover);
    cover
}

/// Smallest balanced cut containing all pages of the guaranteed near core.
pub(super) fn initial_cover(layout: &TerrainLayout, center: [u32; 2]) -> Vec<CoverTile> {
    let Some(root) = layout.overview_root() else {
        return Vec::new();
    };
    let counts = layout.page_counts();
    let mut split = BTreeSet::new();
    let span =
        |i: usize| center[i].saturating_sub(1)..=center[i].saturating_add(1).min(counts[i] - 1);
    for z in span(1) {
        for x in span(0) {
            for level in 1..=root.level {
                split.insert(TerrainTile {
                    level,
                    coord: [x >> level, z >> level],
                });
            }
        }
    }
    // Splitting a tile requires each edge neighbor to exist at its level
    // or finer. Mark only the neighbor's parent. Working bottom-up propagates
    // all necessary splits with work proportional to this cut, not the grid.
    for level in 1..root.level {
        let lo = TerrainTile {
            level,
            coord: [0; 2],
        };
        let hi = TerrainTile {
            level,
            coord: [u32::MAX; 2],
        };
        let parents: BTreeSet<_> = split
            .range(lo..=hi)
            .flat_map(|tile| {
                let rect = layout
                    .tile_page_rect(*tile)
                    .expect("split tile intersects the terrain");
                neighbors(rect, counts)
                    .into_iter()
                    .filter_map(move |(p, _)| {
                        p.map(|p| TerrainTile {
                            level: level + 1,
                            coord: p.map(|x| x >> (level + 1)),
                        })
                    })
            })
            .collect();
        split.extend(parents);
    }
    let selection = CoverSelection {
        layout,
        page_counts: counts,
        splits: Splits::Marked(split),
    };
    let mut cover = Vec::new();
    selection.visit(root, &mut cover);
    cover
}

enum Splits {
    Distance { eye: [f64; 2], minimum_level: u8 },
    Marked(BTreeSet<TerrainTile>),
}

struct CoverSelection<'a> {
    layout: &'a TerrainLayout,
    page_counts: [u32; 2],
    splits: Splits,
}

impl CoverSelection<'_> {
    fn visit(&self, tile: TerrainTile, cover: &mut Vec<CoverTile>) {
        let Some(rect) = self.layout.tile_page_rect(tile) else {
            return;
        };
        if !self.should_split(tile, rect) {
            cover.push(CoverTile {
                tile,
                stitch_mask: self.stitch_mask(tile.level, rect),
            });
            return;
        }
        let [x, z] = tile.coord.map(|coord| coord * 2);
        for dz in 0..2 {
            for dx in 0..2 {
                self.visit(
                    TerrainTile {
                        level: tile.level - 1,
                        coord: [x + dx, z + dz],
                    },
                    cover,
                );
            }
        }
    }

    fn should_split(&self, tile: TerrainTile, [min, max]: [[u32; 2]; 2]) -> bool {
        let level = tile.level;
        let eye = match &self.splits {
            Splits::Marked(split) => return split.contains(&tile),
            Splits::Distance { eye, minimum_level } if level > *minimum_level => *eye,
            Splits::Distance { .. } => return false,
        };
        let gap = |axis: usize| {
            (f64::from(min[axis]) - eye[axis])
                .max(eye[axis] - f64::from(max[axis]))
                .max(0.0)
        };
        gap(0).max(gap(1)) <= f64::from(1_u32 << level)
    }

    fn stitch_mask(&self, level: u8, [[min_x, min_z], [max_x, max_z]]: [[u32; 2]; 2]) -> u8 {
        // Levels zero and one both use a one-sample stride along shared edges.
        if level == 0 {
            return 0;
        }
        // In a balanced cut the adjacent leaf can be at most one level coarser.
        let neighbor_level = level + 1;
        let mut mask = 0;
        for (page, edge) in neighbors([[min_x, min_z], [max_x, max_z]], self.page_counts) {
            let Some(page) = page else { continue };
            let tile = TerrainTile {
                level: neighbor_level,
                coord: page.map(|coord| coord >> neighbor_level),
            };
            if let Some(rect) = self.layout.tile_page_rect(tile)
                && !self.should_split(tile, rect)
            {
                mask |= edge;
            }
        }
        mask
    }
}

fn neighbors(
    [[min_x, min_z], [max_x, max_z]]: [[u32; 2]; 2],
    [columns, rows]: [u32; 2],
) -> [(Option<[u32; 2]>, u8); 4] {
    [
        (min_x.checked_sub(1).map(|x| [x, min_z]), TerrainTile::X_MIN),
        (
            (max_x < columns).then_some([max_x, min_z]),
            TerrainTile::X_MAX,
        ),
        (min_z.checked_sub(1).map(|z| [min_x, z]), TerrainTile::Z_MIN),
        ((max_z < rows).then_some([min_x, max_z]), TerrainTile::Z_MAX),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout([columns, rows]: [u32; 2]) -> TerrainLayout {
        TerrainLayout {
            origin: [0.0; 2],
            spacing: 1.0,
            dimensions: [columns, rows].map(|count| count * TerrainLayout::PAGE_CELLS + 1),
        }
    }

    fn assert_bitmap_cover(layout: &TerrainLayout, cover: &[CoverTile]) -> u8 {
        let [columns, rows] = layout.page_counts();
        let mut owners = vec![None; (columns * rows) as usize];
        let index = |x, z| (z * columns + x) as usize;
        for (owner, entry) in cover.iter().enumerate() {
            let [[min_x, min_z], [max_x, max_z]] =
                layout.tile_page_rect(entry.tile).expect("tile in layout");
            for z in min_z..max_z {
                for x in min_x..max_x {
                    assert_eq!(owners[index(x, z)].replace(owner), None, "page [{x}, {z}]");
                }
            }
        }
        let owners: Vec<_> = owners
            .into_iter()
            .map(|owner| owner.expect("every page has an owner"))
            .collect();

        // Inspect every face shared by two base pages, independently of the tile traversal.
        let mut expected_masks = vec![0; cover.len()];
        for z in 0..rows {
            for x in 0..columns {
                let owner = owners[index(x, z)];
                let neighbors = [
                    (x.checked_sub(1).map(|x| [x, z]), 1),
                    ((x + 1 < columns).then_some([x + 1, z]), 2),
                    (z.checked_sub(1).map(|z| [x, z]), 4),
                    ((z + 1 < rows).then_some([x, z + 1]), 8),
                ];
                for ([x, z], mask) in neighbors
                    .into_iter()
                    .filter_map(|(page, mask)| Some((page?, mask)))
                {
                    let level = cover[owner].tile.level;
                    let neighbor_level = cover[owners[index(x, z)]].tile.level;
                    assert!(level.abs_diff(neighbor_level) <= 1, "edge at [{x}, {z}]");
                    if level >= 1 && neighbor_level > level {
                        expected_masks[owner] |= mask;
                    }
                }
            }
        }
        let mut observed_masks = 0;
        for (entry, expected_mask) in cover.iter().zip(expected_masks) {
            assert_eq!(entry.stitch_mask, expected_mask, "tile {:?}", entry.tile);
            observed_masks |= expected_mask;
        }
        observed_masks
    }

    #[test]
    fn clipped_rectangles_are_disjoint_and_stitch_every_coarser_edge() {
        let mut observed_masks = 0;
        for dimensions in [[1, 1], [2, 19], [19, 2], [17, 23], [32, 32], [33, 16]] {
            let layout = layout(dimensions);
            let [columns, rows] = layout.page_counts();
            for z in (0..rows).step_by(2) {
                for x in (0..columns).step_by(2) {
                    let eye = [f64::from(x) + 0.25, f64::from(z) + 0.75];
                    for minimum in [0, 1, 2, 4] {
                        let cover = select_cover(&layout, eye, minimum);
                        observed_masks |= assert_bitmap_cover(&layout, &cover);
                    }
                }
            }
        }
        assert_eq!(observed_masks, 15, "all four stitch directions exercised");
    }

    #[test]
    fn chebyshev_split_includes_the_nominal_span_on_a_thin_rectangle() {
        let layout = layout([8, 1]);
        let tile = TerrainTile {
            level: 1,
            coord: [3, 0],
        };
        let contained = |eye| {
            select_cover(&layout, eye, 0)
                .iter()
                .any(|entry| entry.tile == tile)
        };
        assert!(contained([3.999, 0.0]));
        assert!(!contained([4.0, 0.0]));
    }

    #[test]
    fn equal_sample_steps_do_not_stitch_level_zero_to_level_one() {
        let cover = select_cover(&layout([8, 4]), [0.0; 2], 0);
        assert_eq!(
            cover.iter().filter(|entry| entry.tile.level == 0).count(),
            16
        );
        assert_eq!(
            cover.iter().filter(|entry| entry.tile.level == 1).count(),
            4
        );
        assert!(cover.iter().all(|entry| entry.stitch_mask == 0));
    }

    #[test]
    fn empty_layout_and_minimum_level_have_explicit_fallbacks() {
        assert!(select_cover(&layout([6, 0]), [0.0; 2], 0).is_empty());
        let layout = layout([76, 29]);
        assert_eq!(
            select_cover(&layout, [1.0; 2], u8::MAX),
            [CoverTile {
                tile: TerrainTile {
                    level: 7,
                    coord: [0, 0],
                },
                stitch_mask: 0,
            }]
        );
        let minimum = 3;
        let cover = select_cover(&layout, [1.0; 2], minimum);
        assert!(cover.iter().any(|entry| entry.tile.level == minimum));
        assert!(cover.iter().all(|entry| entry.tile.level >= minimum));
        assert_bitmap_cover(&layout, &cover);
    }

    #[test]
    fn out_of_bounds_eye_clamps_to_the_nearest_boundary() {
        let layout = layout([76, 29]);
        let boundary = select_cover(&layout, [76.0, 0.0], 0);
        assert!(!boundary.is_empty());
        for eye in [
            [80.0, -120.0],
            [f64::INFINITY, f64::NEG_INFINITY],
            [80.0, f64::NAN],
        ] {
            assert_eq!(select_cover(&layout, eye, 0), boundary);
        }
    }

    #[test]
    fn repeated_page_centers_keep_order_and_identity_across_a_teleport() {
        let layout = layout([67, 29]);
        let page_center = |eye: [f64; 2]| eye.map(|axis| axis.floor() + 0.5);
        let original = select_cover(&layout, page_center([2.125, 5.875]), 0);
        let teleported = select_cover(&layout, page_center([66.0, 28.0]), 0);
        assert_ne!(original, teleported);
        assert_bitmap_cover(&layout, &original);
        assert_bitmap_cover(&layout, &teleported);
        assert_eq!(
            select_cover(&layout, page_center([2.875, 5.125]), 0),
            original
        );
    }

    #[test]
    fn huge_virtual_rectangles_keep_a_fixed_tile_budget_per_level() {
        for dimensions in [[u32::MAX, u32::MAX - 248], [u32::MAX, 24]] {
            let layout = TerrainLayout {
                dimensions,
                ..layout([1, 1])
            };
            let root = layout.overview_root().unwrap();
            let [columns, rows] = layout.page_counts();
            for eye in [
                [0.0; 2],
                [f64::from(columns) * 0.5, f64::from(rows) * 0.5],
                [f64::from(columns), f64::from(rows)],
            ] {
                let cover = select_cover(&layout, eye, 0);
                // No more than 4x4 aligned nodes can split at each level.
                // Each split replaces one leaf with at most four children.
                assert!(cover.len() <= 1 + 48 * usize::from(root.level));
                let area: u64 = cover
                    .iter()
                    .map(|entry| {
                        let [min, max] = layout.tile_page_rect(entry.tile).unwrap();
                        u64::from(max[0] - min[0]) * u64::from(max[1] - min[1])
                    })
                    .sum();
                assert_eq!(area, u64::from(columns) * u64::from(rows));
            }
        }
    }

    #[test]
    fn initial_core_is_balanced_at_edges_and_covers_all_near_pages_at_full_detail() {
        for (counts, center) in [
            ([1, 1], [0, 0]),
            ([20, 3], [19, 2]),
            ([7, 22], [3, 9]),
            ([160, 160], [67, 78]),
        ] {
            let layout = layout(counts);
            let cover = initial_cover(&layout, center);
            assert_bitmap_cover(&layout, &cover);
            for z in center[1].saturating_sub(1)..=center[1].saturating_add(1).min(counts[1] - 1) {
                for x in
                    center[0].saturating_sub(1)..=center[0].saturating_add(1).min(counts[0] - 1)
                {
                    assert!(cover.contains(&CoverTile {
                        tile: TerrainTile {
                            level: 0,
                            coord: [x, z]
                        },
                        stitch_mask: 0
                    }));
                }
            }
            if counts == [160, 160] {
                assert_eq!(cover.len(), 117);
                assert_eq!(
                    select_cover(&layout, center.map(|v| f64::from(v) + 0.5), 0).len(),
                    160
                );
            }
        }
    }
}
