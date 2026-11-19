use mundus_world::{GrassPatch, GrassPatchIndex};

fn patch(ordinal: usize, [min, max]: [[f32; 2]; 2]) -> GrassPatch {
    GrassPatch {
        id: format!("patch-{ordinal}"),
        min,
        max,
        density: 1.0 / (ordinal + 1) as f32,
        seed: ordinal as u64,
        blade_height: [0.1, 0.2],
        blade_width: 0.03,
        color: [0.1, 0.4, 0.2],
        terrain_materials: vec![],
    }
}

fn assert_matches_linear(patches: Vec<GrassPatch>, queries: &[[[f32; 2]; 2]]) {
    let index = GrassPatchIndex::new(patches.clone());
    for &bounds in queries {
        // The original scan clips before testing area. Its order also determines
        // the floating-point sum and rounding of each patch's candidate count.
        let expected: Vec<_> = patches
            .iter()
            .filter_map(|patch| {
                let min: [f32; 2] =
                    std::array::from_fn(|axis| patch.min[axis].max(bounds[0][axis]));
                let max: [f32; 2] =
                    std::array::from_fn(|axis| patch.max[axis].min(bounds[1][axis]));
                if (0..2).any(|axis| min[axis] >= max[axis]) {
                    return None;
                }
                let extent = |axis: usize| f64::from(max[axis]) - f64::from(min[axis]);
                let population = extent(0) * extent(1) * f64::from(patch.density);
                Some((
                    patch.seed,
                    min.map(f32::to_bits),
                    max.map(f32::to_bits),
                    population.to_bits(),
                ))
            })
            .collect();
        let mut actual = Vec::new();
        let query = index.clipped(bounds);
        query.for_each(|overlap| {
            actual.push((
                overlap.patch.seed,
                overlap.min.map(f32::to_bits),
                overlap.max.map(f32::to_bits),
                overlap.population.to_bits(),
            ));
        });
        assert_eq!(actual, expected, "query {bounds:?}");
        let total: f64 = expected
            .iter()
            .map(|&(_, _, _, bits)| f64::from_bits(bits))
            .sum();
        assert_eq!(query.total_population().to_bits(), total.to_bits());
        for limit in [0.125, 32_767.5, 32_768.0, f64::MAX] {
            assert_eq!(query.population_up_to(limit), total.min(limit));
        }
    }
}

#[test]
fn indexes_sparse_negative_and_wide_patches_in_authored_order() {
    let mut patches: Vec<_> = (0..193)
        .map(|ordinal| {
            let cell = ordinal * 97 % 193;
            let min = [
                (cell % 17) as f32 * 4.0 - 32.0,
                (cell / 17) as f32 * 4.0 - 24.0,
            ];
            let max = [min[0] + 2.0, min[1] + 2.0];
            patch(ordinal, [min, max])
        })
        .collect();
    patches[7] = patch(7, [[-f32::MAX, -2.0], [f32::MAX, 2.0]]);
    patches[119] = patch(119, [[-2.0, -f32::MAX], [2.0, f32::MAX]]);
    patches[192] = patch(192, [[-2.0, -2.0], [-0.0, 3.0]]);
    let mut queries = vec![
        [[-f32::MAX; 2], [f32::MAX; 2]],
        [[-4.0, -6.0], [-2.0, -4.0]],
        [[-2.0, -2.0], [2.0, 2.0]],
        [[0.0, -5.0], [1.0, 4.0]],
        [[-1.0, -1.0], [0.0, 1.0]],
        [[0.0, -2.0], [0.0, 2.0]],
        [[3.0, -2.0], [2.0, 2.0]],
        [[50.0; 2], [51.0; 2]],
    ];
    queries.extend((-11..11).flat_map(|x| {
        (-8..8).map(move |z| {
            let min = [x as f32 * 3.0, z as f32 * 3.0];
            let max = [min[0] + 4.0, min[1] + 5.0];
            [min, max]
        })
    }));
    assert_matches_linear(patches, &queries);
}

#[test]
fn indexes_dense_overlap_and_empty_or_small_queries() {
    let queries = [
        [[-0.0, -1.0], [1.0, 1.0]],
        [[0.0, 15.0], [2.0, 30.0]],
        [[-3.0, -0.5], [-1.0, 1.0]],
        [[-3.0, -0.5], [-2.0, 1.0]],
        [[-100.0; 2], [100.0; 2]],
    ];
    let patches: Vec<_> = (0..257)
        .map(|ordinal| {
            let x = (ordinal * 7 % 17) as f32;
            let z = (ordinal * 11 % 41) as f32;
            patch(ordinal, [[-2.0, -1.0 - z], [2.0 + x, 1.0 + z]])
        })
        .collect();
    for count in [0, 1, 8, 9, patches.len()] {
        assert_matches_linear(patches[..count].to_vec(), &queries);
    }
}

#[test]
fn clips_adjacent_float_cells_and_rejects_collapsed_page_extents() {
    let anchor = 1.0e20_f32;
    let coordinate = |offset| f32::from_bits(anchor.to_bits() + offset);
    let patches: Vec<_> = (0..17)
        .map(|ordinal| {
            let x = ordinal * 2;
            let z = ordinal as u32;
            patch(
                ordinal,
                [
                    [coordinate(x as u32), -coordinate(z + 2)],
                    [coordinate(x as u32 + 1), -coordinate(z + 1)],
                ],
            )
        })
        .collect();
    assert_matches_linear(
        patches,
        &[
            [[anchor, -coordinate(3)], [anchor + 1.0, -anchor]],
            [[anchor, -coordinate(2)], [coordinate(1), -coordinate(1)]],
            [
                [coordinate(1), -coordinate(2)],
                [coordinate(2), -coordinate(1)],
            ],
            [[anchor, -coordinate(18)], [coordinate(34), -anchor]],
        ],
    );
}

#[test]
fn dense_partial_overlap_preserves_order_past_query_scratch_limit() {
    let patches = (0..8_193)
        .map(|ordinal| {
            let min_x = if ordinal % 4 == 0 { 0.0 } else { -2.0 };
            patch(ordinal, [[min_x, -1.0], [2.0, 1.0]])
        })
        .collect();
    assert_matches_linear(patches, &[[[-2.0, -1.0], [-1.0, 1.0]]]);
}
