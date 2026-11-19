use super::*;

fn tile(level: u8, coord: [u32; 2]) -> TerrainTile {
    TerrainTile { level, coord }
}

#[test]
fn tile_addresses_clip_before_narrowing_at_u32_limits() {
    let mut layout = TerrainLayout {
        dimensions: [u32::MAX, 20],
        origin: [0.0; 2],
        spacing: 1.0,
    };
    assert_eq!(layout.overview_root(), Some(tile(28, [0, 0])));
    let columns = 1 << 28;
    assert_eq!(
        layout.tile_page_rect(tile(28, [0, 0])),
        Some([[0, 0], [columns, 2]])
    );
    assert_eq!(
        layout.tile_page_rect(tile(1, [columns / 2 - 1, 0])),
        Some([[columns - 2, 0], [columns, 2]])
    );
    assert_eq!(
        layout.tile_page_rect(tile(0, [columns - 1, 1])),
        Some([[columns - 1, 1], [columns, 2]])
    );
    for invalid in [
        tile(29, [0, 0]),
        tile(255, [0, 0]),
        tile(28, [u32::MAX; 2]),
        tile(1, [0, 1]),
    ] {
        assert_eq!(layout.tile_page_rect(invalid), None);
    }
    layout.dimensions = [2, 17];
    assert_eq!(layout.overview_root(), Some(tile(0, [0, 0])));
    layout.dimensions[0] = 1;
    assert_eq!(layout.overview_root(), None);
    assert_eq!(
        TerrainLayout::tile_key("court", tile(0, [2, 3])),
        "terrain/court/2-3-coarse.terrain"
    );
    assert_eq!(
        TerrainLayout::tile_key("court", tile(2, [2, 3])),
        "terrain/court/overview/2/2-3.terrain"
    );
}

#[test]
fn every_rectangular_shape_and_mask_has_exactly_the_requested_outer_edges() {
    for width in 1..=32 {
        for depth in 1..=32 {
            let topology = Topology::new([width, depth], TerrainLod::Coarse);
            // The last interval is shorter than the regular stride on both axes.
            let point = |[x, z]: [u32; 2]| {
                [
                    (2 * x).min(2 * width - 1) as f32,
                    0.0,
                    (2 * z).min(2 * depth - 1) as f32,
                ]
            };
            let vertices = topology
                .samples()
                .map(|sample| TerrainVertex {
                    position: point(sample),
                    normal: [0.0, 1.0, 0.0],
                    material: 0,
                })
                .collect();
            let mut page = TerrainPage {
                vertices,
                indices: Vec::new(),
            };
            let bounds = [[0.0; 2], [(2 * width - 1) as f32, (2 * depth - 1) as f32]];
            for mask in 0..16 {
                let mut expected = BTreeSet::new();
                let mut unused = 0;
                for (side, start, axis, count) in [
                    (TerrainTile::X_MIN, [0, 0], 1, depth),
                    (TerrainTile::X_MAX, [width, 0], 1, depth),
                    (TerrainTile::Z_MIN, [0, 0], 0, width),
                    (TerrainTile::Z_MAX, [0, depth], 0, width),
                ] {
                    let mut previous = start;
                    for index in 1..=count {
                        if mask & side != 0 && index % 2 == 1 && index != count {
                            unused += 1;
                            continue;
                        }
                        let mut next = start;
                        next[axis] = index;
                        expected.insert([previous, next].map(|p| point(p).map(f32::to_bits)));
                        previous = next;
                    }
                }
                page.indices = topology.indices(mask);
                let edges = checked_perimeter(&page, bounds, unused);
                let actual: BTreeSet<_> = edges.into_iter().map(|(points, _, _)| points).collect();
                assert_eq!(actual, expected, "{width} x {depth}, mask {mask}");
            }
        }
    }
}

fn grid_bounds(layout: TerrainLayout, node: TerrainTile) -> [[u32; 2]; 2] {
    let span = 16 << node.level;
    let start = node.coord.map(|value| value * span);
    [
        start,
        std::array::from_fn(|i| (start[i] + span).min(layout.dimensions[i] - 1)),
    ]
}

#[test]
fn opposite_sides_share_exact_indexed_segments_positions_normals_and_materials() {
    for coarse_level in 1..=4 {
        let span = 16 << coarse_level;
        for axis in 0..2 {
            let along = 1 - axis;
            let mut dimensions = [2 * span + 3; 2];
            dimensions[along] = 2 * span - 4;
            let terrain = terrain(dimensions);
            let layout = TerrainLayout::from(&terrain);
            let shared = layout.axis_position(axis, span).to_bits();
            let edge = |page, node, unused| {
                checked_perimeter(
                    &page,
                    grid_bounds(layout, node).map(|coord| layout.xz(coord)),
                    unused,
                )
                .into_iter()
                .filter(|(points, _, _)| points.iter().all(|point| point[2 * axis] == shared))
                .collect::<BTreeSet<_>>()
            };
            let node = |level, column, row| {
                let mut coord = [0, 0];
                coord[axis] = column;
                coord[along] = row;
                tile(level, coord)
            };
            let coarse = |column| {
                let node = node(coarse_level, column, 1);
                edge(layout.build_tile(&terrain, node, 0).unwrap(), node, 0)
            };
            assert_eq!(coarse(0), coarse(1));
            for (column, fine_column, mask) in [
                (0, 2, [TerrainTile::X_MIN, TerrainTile::Z_MIN][axis]),
                (1, 1, [TerrainTile::X_MAX, TerrainTile::Z_MAX][axis]),
            ] {
                let coarse_edges = coarse(column);
                assert!(!coarse_edges.is_empty());
                for lod in [TerrainLod::Fine, TerrainLod::Coarse] {
                    let fine_edges = (2..4)
                        .flat_map(|row| {
                            let node = node(coarse_level - 1, fine_column, row);
                            if node.level == 0 {
                                return edge(
                                    layout.build_page(&terrain, node.coord, lod).unwrap(),
                                    node,
                                    0,
                                );
                            }
                            let [start, end] = grid_bounds(layout, node);
                            let stride = 1 << (node.level - 1);
                            let unused = (end[along] - start[along]).div_ceil(stride) as usize / 2;
                            let bytes = layout.build_tile(&terrain, node, 0).unwrap().encode();
                            let stitched = layout.decode_tile(node, mask, &bytes).unwrap();
                            edge(stitched, node, unused)
                        })
                        .collect::<BTreeSet<_>>();
                    assert_eq!(
                        coarse_edges, fine_edges,
                        "level {coarse_level}, axis {axis}, column {column}"
                    );
                }
            }
        }
    }
}

#[test]
fn tile_payload_round_trips_and_uses_the_authored_fine_page_vertices() {
    let terrain = Terrain {
        origin: [10_000_000.0, -14.3],
        spacing: 1.6,
        ..terrain([100, 82])
    };
    let layout = TerrainLayout::from(&terrain);
    let canonical: BTreeMap<_, _> = layout
        .pages()
        .flat_map(|coord| {
            layout
                .build_page(&terrain, coord, TerrainLod::Fine)
                .unwrap()
                .vertices
        })
        .map(|v| ([v.position[0].to_bits(), v.position[2].to_bits()], v))
        .collect();
    for node in [
        tile(1, [2, 1]),
        tile(2, [1, 1]),
        layout.overview_root().unwrap(),
    ] {
        let page = layout.build_tile(&terrain, node, 0).unwrap();
        let bytes = page.encode();
        assert_eq!(layout.tile_byte_len(node), Some(bytes.len() as u64));
        assert!(page.vertices.len() <= 33 * 33);
        for vertex in &page.vertices {
            assert_eq!(
                *vertex,
                canonical[&[vertex.position[0].to_bits(), vertex.position[2].to_bits()]]
            );
        }
        for mask in 0..16 {
            let stitched = layout.build_tile(&terrain, node, mask).unwrap();
            assert_eq!(stitched.encode(), bytes);
            assert_eq!(layout.decode_tile(node, mask, &bytes).unwrap(), stitched);
        }
    }
}

#[test]
fn tile_codec_rejects_wrong_layout_mask_length_and_invalid_numeric_fields() {
    let terrain = terrain([36, 33]);
    let layout = TerrainLayout::from(&terrain);
    let node = tile(1, [0, 0]);
    let bytes = layout.build_tile(&terrain, node, 0).unwrap().encode();
    for bad in [tile(0, [0, 0]), tile(1, [1, 1]), tile(u8::MAX, [0, 0])] {
        assert!(layout.decode_tile(bad, 0, &bytes).is_err());
        assert!(layout.tile_byte_len(bad).is_none());
        assert!(layout.tile_source_hash(&terrain, bad).is_err());
    }
    assert!(layout.decode_tile(node, 16, &bytes).is_err());
    assert!(layout.build_tile(&terrain, node, 128).is_err());
    assert!(layout.decode_tile(node, 0, &bytes[1..]).is_err());
    assert!(
        layout
            .decode_tile(node, 0, &[&bytes[..], &[0]].concat())
            .is_err()
    );
    for (offset, value) in [(0, f32::NAN), (4, f32::INFINITY), (8, -1.0), (8, 0.0)] {
        let mut corrupt = bytes.clone();
        corrupt[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        assert!(layout.decode_tile(node, 0, &corrupt).is_err());
    }
    let collapsed = TerrainLayout {
        origin: [16_777_216.0, 0.0],
        spacing: 1.5,
        ..layout
    };
    assert!(collapsed.decode_tile(node, 0, &bytes).is_err());
    let mut incomplete = terrain;
    incomplete.samples.pop();
    assert!(layout.build_tile(&incomplete, node, 0).is_err());
}

#[test]
fn tile_source_hash_tracks_only_retained_samples_and_normal_heights() {
    let mut terrain = terrain([81, 72]);
    let layout = TerrainLayout::from(&terrain);
    let node = tile(2, [0, 0]);
    let identity = |terrain: &Terrain| {
        let direct = (
            layout.tile_source_hash(terrain, node).unwrap(),
            layout.build_tile(terrain, node, 0).unwrap().encode(),
        );
        let captured = layout
            .capture_tile(node, |coord| terrain.sample(coord))
            .unwrap();
        assert_eq!(captured.source_hash(), direct.0);
        assert_eq!(captured.build(0).unwrap().encode(), direct.1);
        direct
    };
    let initial = identity(&terrain);
    let index = |x: usize, z: usize| z * 81 + x;
    terrain.samples[index(5, 5)].height += 2.0;
    terrain.samples[index(65, 16)].material += 1;
    assert_eq!(identity(&terrain), initial);
    terrain.samples[index(65, 16)].height += 2.0;
    let halo = identity(&terrain);
    assert_ne!(halo.0, initial.0);
    assert_ne!(halo.1, initial.1);
    terrain.samples[index(16, 16)].material += 1;
    let material = identity(&terrain);
    assert_ne!(material.0, halo.0);
    assert_ne!(material.1, halo.1);
    terrain.samples[index(16, 16)].height += 2.0;
    let height = identity(&terrain);
    assert_ne!(height.0, material.0);
    assert_ne!(height.1, material.1);
    terrain.samples[index(65, 16)].height = f32::NAN;
    assert!(layout.tile_source_hash(&terrain, node).is_err());
    assert!(layout.build_tile(&terrain, node, 0).is_err());
    assert!(
        layout
            .capture_tile(node, |coord| terrain.sample(coord))
            .is_err()
    );
}

#[test]
fn bounded_snapshots_match_partial_pages_and_all_tile_stitch_masks() {
    let mut live = terrain([81, 72]);
    let layout = TerrainLayout::from(&live);
    let base_coord = [64, 64];
    let previous = live.sample(base_coord).unwrap();
    let mut memo = BTreeMap::new();
    let mut sample = |coord| {
        Some(
            *memo
                .entry(coord)
                .or_insert_with(|| live.sample(coord).unwrap()),
        )
    };
    let page = [4, 4];
    for lod in [TerrainLod::Coarse, TerrainLod::Fine] {
        let snapshot = layout.capture_page(page, lod, &mut sample).unwrap();
        let built = snapshot.build(0).unwrap();
        let direct = layout.build_page(&live, page, lod).unwrap();
        assert_eq!(built.encode(), direct.encode());
        assert_eq!(built.indices, direct.indices);
        assert_eq!(
            snapshot.source_hash(),
            layout.source_hash(&live, page, lod).unwrap()
        );
        assert!(snapshot.build(1).is_err());
    }
    let node = tile(2, [1, 1]);
    let original = layout.capture_tile(node, &mut sample).unwrap();
    assert_eq!(
        original.source_hash(),
        layout.tile_source_hash(&live, node).unwrap()
    );
    for mask in 0..16 {
        let captured = original.build(mask).unwrap();
        let direct = layout.build_tile(&live, node, mask).unwrap();
        assert_eq!(captured.encode(), direct.encode());
        assert_eq!(captured.indices, direct.indices);
    }
    assert!(original.build(16).is_err());
    let changed = live.sample_index(base_coord).unwrap();
    live.samples[changed].height += 2.;
    assert_ne!(
        layout.build_tile(&live, node, 0).unwrap().encode(),
        original.build(0).unwrap().encode()
    );
    // A pending-before lookup can reconstruct the visible revision after eviction.
    let restored = layout
        .capture_tile(node, |coord| {
            if coord == base_coord {
                Some(previous)
            } else {
                live.sample(coord)
            }
        })
        .unwrap();
    assert_eq!(restored.source_hash(), original.source_hash());
    assert_eq!(restored.build(15).unwrap(), original.build(15).unwrap());
}

#[test]
fn virtual_roots_sample_fixed_geometry_independently_of_their_covered_area() {
    let expected_vertices = Topology::new([32, 32], TerrainLod::Coarse).vertex_count();
    for cells in [32, 1024, 1 << 20] {
        let layout = TerrainLayout {
            origin: [0.; 2],
            spacing: 1.,
            dimensions: [cells + 1; 2],
        };
        let mut reads = 0;
        let snapshot = layout
            .capture_tile(layout.overview_root().unwrap(), |coord| {
                reads += 1;
                assert!(reads <= 5 * expected_vertices);
                assert!(coord.into_iter().all(|c| c <= cells));
                Some(TerrainSample {
                    height: 0.,
                    material: 0,
                })
            })
            .unwrap();
        let vertices = snapshot.build(0).unwrap().vertices.len();
        assert_eq!(vertices, expected_vertices);
        assert!((vertices..=5 * vertices).contains(&reads));
    }
}
