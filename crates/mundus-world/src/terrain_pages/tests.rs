use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::TerrainSample;

mod tiles;

fn terrain(dimensions: [u32; 2]) -> Terrain {
    let [width, depth] = dimensions;
    Terrain {
        origin: [-8.0, -4.0],
        spacing: 0.125,
        dimensions,
        samples: (0..depth)
            .flat_map(|z| {
                (0..width).map(move |x| TerrainSample {
                    height: ((x * x + x * z + z * z) % 73) as f32 / 64.0,
                    material: ((x + z * width) % 19) as u16,
                })
            })
            .collect(),
    }
}

type PerimeterEdge = ([[u32; 3]; 2], [[u32; 3]; 2], [u16; 2]);

#[test]
fn signed_zero_height_reaches_the_adjacent_normal_halo() {
    let source = terrain([33, 33]);
    let before = TerrainSample {
        height: -0.0,
        material: 7,
    };
    let change = TerrainSampleChange {
        coordinate: [17, 8],
        before,
        after: TerrainSample {
            height: 0.0,
            ..before
        },
    };
    assert_eq!(
        TerrainLayout::affected_pages(&source, &[change]),
        BTreeSet::from([[0, 0], [1, 0]])
    );
}

fn perimeter(page: &TerrainPage, bounds: [[f32; 2]; 2]) -> BTreeSet<PerimeterEdge> {
    checked_perimeter(page, bounds, 0)
}

fn checked_perimeter(
    page: &TerrainPage,
    bounds: [[f32; 2]; 2],
    unused: usize,
) -> BTreeSet<PerimeterEdge> {
    let [min, max] = bounds;
    let mut twice_area = 0.0;
    let mut incidence = BTreeMap::<_, Vec<_>>::new();
    let mut used = BTreeSet::new();
    assert!(!page.indices.is_empty() && page.indices.len().is_multiple_of(3));
    for triangle in page.indices.as_chunks::<3>().0 {
        let [a, b, c] = *triangle;
        let [[ax, _, az], [bx, _, bz], [cx, _, cz]] =
            [a, b, c].map(|i| page.vertices[i as usize].position.map(f64::from));
        let area = (bz - az) * (cx - ax) - (bx - ax) * (cz - az);
        assert!(area > 0.0, "triangle {triangle:?} does not wind upwards");
        twice_area += area;
        used.extend([a, b, c]);
        for (from, to) in [(a, b), (b, c), (c, a)] {
            incidence
                .entry((from.min(to), from.max(to)))
                .or_default()
                .push(from < to);
        }
    }
    assert_eq!(
        used.len() + unused,
        page.vertices.len(),
        "unexpected unused vertex count"
    );
    assert_eq!(
        twice_area,
        2.0 * f64::from(max[0] - min[0]) * f64::from(max[1] - min[1])
    );

    incidence
        .into_iter()
        .filter_map(|((a, b), directions)| match directions.as_slice() {
            [forward, backward] if forward != backward => None,
            [_] => {
                let mut vertices = [a, b].map(|i| page.vertices[i as usize]);
                let [p, q] = vertices.map(|v| v.position);
                assert!(
                    p[0] == q[0] && [min[0], max[0]].contains(&p[0])
                        || p[2] == q[2] && [min[1], max[1]].contains(&p[2]),
                    "unexpected open interior edge {p:?} -> {q:?}"
                );
                vertices.sort_by_key(|v| v.position.map(f32::to_bits));
                Some((
                    vertices.map(|v| v.position.map(f32::to_bits)),
                    vertices.map(|v| v.normal.map(f32::to_bits)),
                    vertices.map(|v| v.material),
                ))
            }
            _ => panic!("non-manifold edge {a} -> {b}: {directions:?}"),
        })
        .collect()
}

#[test]
fn every_page_shape_has_upward_winding_full_coverage_and_the_same_perimeter() {
    for width in 1..=16 {
        for depth in 1..=16 {
            let terrain = terrain([width + 1, depth + 1]);
            let layout = TerrainLayout::from(&terrain);
            let coord = [0, 0];
            let bounds = layout.page_bounds(coord).unwrap();
            let fine = layout
                .build_page(&terrain, coord, TerrainLod::Fine)
                .unwrap();
            let coarse = layout
                .build_page(&terrain, coord, TerrainLod::Coarse)
                .unwrap();
            let fine_edge = perimeter(&fine, bounds);
            assert_eq!(fine_edge.len(), (2 * (width + depth)) as usize);
            assert_eq!(perimeter(&coarse, bounds), fine_edge);
            assert!(coarse.indices.len() <= fine.indices.len());
            if width == 16 && depth == 16 {
                assert_eq!(coarse.vertices.len(), 73);
                assert_eq!(coarse.indices.len(), 240);
                assert_eq!(fine.vertices.len(), 289);
                assert_eq!(fine.indices.len(), 1536);
            }
            for (lod, page) in [(TerrainLod::Coarse, coarse), (TerrainLod::Fine, fine)] {
                let bytes = page.encode();
                assert_eq!(layout.byte_len(coord, lod), Some(bytes.len() as u64));
                assert_eq!(layout.decode_page(coord, lod, &bytes).unwrap(), page);
            }
        }
    }
}

#[test]
fn neighbouring_lods_share_exact_border_attributes_and_segments() {
    let terrain = terrain([24, 19]);
    let layout = TerrainLayout::from(&terrain);
    assert_eq!(layout.page_counts(), [2, 2]);
    assert_eq!(
        layout.pages().collect::<Vec<_>>(),
        [[0, 0], [1, 0], [0, 1], [1, 1]]
    );
    assert_eq!(layout.page_cells([1, 1]), Some(([16, 16], [7, 2])));
    assert_eq!(
        TerrainLayout::key("court", [1, 0], TerrainLod::Coarse),
        "terrain/court/1-0-coarse.terrain"
    );
    assert_eq!(layout.page_cells([2, 0]), None);

    for (a, b, axis) in [
        ([0, 0], [1, 0], 0),
        ([0, 0], [0, 1], 1),
        ([1, 0], [1, 1], 1),
    ] {
        let a_bounds = layout.page_bounds(a).unwrap();
        let b_bounds = layout.page_bounds(b).unwrap();
        let shared = a_bounds[1][axis].to_bits();
        assert_eq!(shared, b_bounds[0][axis].to_bits());
        let side = |coord, bounds, lod| {
            let page = layout.build_page(&terrain, coord, lod).unwrap();
            perimeter(&page, bounds)
                .into_iter()
                .filter(|(points, _, _)| points.iter().all(|point| point[axis * 2] == shared))
                .collect::<Vec<_>>()
        };
        for a_lod in [TerrainLod::Coarse, TerrainLod::Fine] {
            for b_lod in [TerrainLod::Coarse, TerrainLod::Fine] {
                let a_side = side(a, a_bounds, a_lod);
                assert!(!a_side.is_empty());
                assert_eq!(a_side, side(b, b_bounds, b_lod));
            }
        }
    }
}

#[test]
fn decoded_fine_pages_sample_the_authored_surface_at_rounded_grid_positions() {
    let terrain = Terrain {
        origin: [10_000_000.0, -14.3],
        spacing: 1.6,
        ..terrain([24, 19])
    };
    let layout = TerrainLayout::from(&terrain);
    for coord in layout.pages() {
        let fine = layout
            .build_page(&terrain, coord, TerrainLod::Fine)
            .unwrap();
        let fine = layout
            .decode_page(coord, TerrainLod::Fine, &fine.encode())
            .unwrap();
        let [min, max] = layout.page_bounds(coord).unwrap();
        for x in 0..=64 {
            for z in 0..=64 {
                let point = [
                    (max[0] - min[0]).mul_add(x as f32 / 64.0, min[0]),
                    (max[1] - min[1]).mul_add(z as f32 / 64.0, min[1]),
                ];
                let authored = terrain.surface_at(point).unwrap();
                let sampled = layout.fine_surface_at(coord, &fine, point).unwrap();
                assert_eq!(sampled.material, authored.material, "{point:?}");
                assert!(
                    (sampled.height - authored.height).abs() <= f32::EPSILON,
                    "{point:?}"
                );
            }
        }
        assert_eq!(
            layout.fine_surface_at(coord, &fine, [max[0] + 4.0, min[1]]),
            None
        );
    }
}

#[test]
fn wire_codec_rejects_invalid_length_layout_height_and_normals() {
    let terrain = terrain([3, 2]);
    let layout = TerrainLayout::from(&terrain);
    let lod = TerrainLod::Fine;
    let coord = [0, 0];
    let wire = layout.build_page(&terrain, coord, lod).unwrap().encode();
    assert_eq!(wire.len(), 108);
    assert_eq!(&wire[0..4], &0.0f32.to_le_bytes());
    assert_eq!(&wire[34..36], &1u16.to_le_bytes());
    assert!(
        layout
            .decode_page(coord, lod, &wire[..wire.len() - 1])
            .is_err()
    );
    assert!(
        layout
            .decode_page(coord, lod, &[wire.as_slice(), &[0]].concat())
            .is_err()
    );
    for (offset, value) in [(0, f32::NAN), (4, f32::INFINITY), (8, 2.0)] {
        let mut corrupt = wire.clone();
        corrupt[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        assert!(layout.decode_page(coord, lod, &corrupt).is_err());
    }
    assert!(layout.decode_page([1, 0], lod, &wire).is_err());
    for invalid_layout in [
        TerrainLayout {
            spacing: 0.0,
            ..layout
        },
        TerrainLayout {
            origin: [f32::MAX; 2],
            ..layout
        },
        TerrainLayout {
            origin: [f32::NAN, 0.0],
            ..layout
        },
        TerrainLayout {
            dimensions: [0, 2],
            ..layout
        },
        TerrainLayout {
            spacing: f32::MAX,
            ..layout
        },
    ] {
        assert!(invalid_layout.decode_page(coord, lod, &wire).is_err());
    }
}

#[test]
fn source_hash_tracks_normal_halo_heights_and_only_retained_materials() {
    let mut terrain = terrain([49, 33]);
    let layout = TerrainLayout::from(&terrain);
    let coord = [0, 0];
    let lod = TerrainLod::Coarse;
    let initial = layout.source_hash(&terrain, coord, lod).unwrap();
    let halo = (8 * 49 + 17) as usize;
    terrain.samples[halo].material += 1;
    assert_eq!(layout.source_hash(&terrain, coord, lod).unwrap(), initial);
    terrain.samples[halo].height += 1.0;
    assert_ne!(layout.source_hash(&terrain, coord, lod).unwrap(), initial);

    let far = [2, 1];
    let independent = layout.source_hash(&terrain, far, lod).unwrap();
    let edge = (8 * 49 + 16) as usize;
    let edited = layout.source_hash(&terrain, coord, lod).unwrap();
    terrain.samples[edge].material += 1;
    assert_ne!(layout.source_hash(&terrain, coord, lod).unwrap(), edited);
    assert_eq!(layout.source_hash(&terrain, far, lod).unwrap(), independent);
}

#[test]
fn border_normals_use_global_neighbours_and_rounded_xz_spans() {
    let mut terrain = Terrain {
        origin: [16_777_216.0, 0.0],
        spacing: 2.5,
        dimensions: [18, 2],
        samples: vec![
            TerrainSample {
                height: 0.0,
                material: 0
            };
            36
        ],
    };
    terrain.samples[15].height = 3.0;
    terrain.samples[17].height = 7.0;
    terrain.samples[18 + 16].height = 5.0;

    let layout = TerrainLayout::from(&terrain);
    let expected = [-1.0, 1.0, -2.0].map(|component| component / 6.0f32.sqrt());
    for coord in [[0, 0], [1, 0]] {
        let page = layout
            .build_page(&terrain, coord, TerrainLod::Fine)
            .unwrap();
        let vertex = page
            .vertices
            .iter()
            .find(|vertex| vertex.position == [16_777_256.0, 0.0, 0.0])
            .unwrap();
        for (actual, expected) in vertex.normal.into_iter().zip(expected) {
            assert!(
                (actual - expected).abs() <= f32::EPSILON,
                "{actual} != {expected}"
            );
        }
    }
}

#[test]
fn page_decode_rejects_intermediate_coordinate_collapse() {
    let terrain = terrain([5, 2]);
    let layout = TerrainLayout::from(&terrain);
    let bytes = layout
        .build_page(&terrain, [0, 0], TerrainLod::Fine)
        .unwrap()
        .encode();
    let collapsed = TerrainLayout {
        // Rounded X values relative to origin are [0, 2, 4, 4, 6].
        origin: [16_777_216.0, 0.0],
        spacing: 1.5,
        ..layout
    };
    assert!(collapsed.page_bounds([0, 0]).is_none());
    assert!(
        collapsed
            .decode_page([0, 0], TerrainLod::Fine, &bytes)
            .is_err()
    );
}

#[test]
fn bounded_snapshots_build_both_lods_after_the_source_grid_changes() {
    let mut terrain = terrain([74, 60]);
    let layout = TerrainLayout::from(&terrain);
    assert!(layout.snapshot_page(&terrain, [5, 0]).is_err());
    assert!(
        TerrainLayout {
            spacing: 0.25,
            ..layout
        }
        .snapshot_page(&terrain, [0, 0])
        .is_err()
    );

    let lods = [TerrainLod::Coarse, TerrainLod::Fine];
    let snapshots: Vec<_> = layout
        .pages()
        .map(|coord| {
            let snapshot = layout.snapshot_page(&terrain, coord).unwrap();
            let max_side = TerrainLayout::PAGE_CELLS as usize + 3;
            assert!(snapshot.samples.len() <= max_side * max_side);
            let expected = lods.map(|lod| layout.build_page(&terrain, coord, lod).unwrap());
            (snapshot, expected)
        })
        .collect();

    terrain.samples.clear();
    assert!(layout.snapshot_page(&terrain, [0, 0]).is_err());
    for (snapshot, expected) in snapshots {
        for (lod, page) in lods.into_iter().zip(expected) {
            let actual = snapshot.build(lod).unwrap();
            assert_eq!(actual.encode(), page.encode());
            assert_eq!(actual, page);
        }
    }
}
