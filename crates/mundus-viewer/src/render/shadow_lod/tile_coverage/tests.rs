use super::*;

#[test]
fn texel_aligned_demand_covers_negative_coordinates_and_filter_seams() {
    let grid = TileGrid::new([0., 0., -1.], 2., 4, 16).unwrap();
    let receivers = grid.receiver_footprint(&[[-8., 8., 0.]], 0.).unwrap();
    assert_eq!(
        receivers.tiles().iter().collect::<Vec<_>>(),
        [
            TileCoord { x: -2, y: 0 },
            TileCoord { x: -1, y: 0 },
            TileCoord { x: -2, y: 1 },
            TileCoord { x: -1, y: 1 },
        ]
    );
    let caster = WorldBounds::new([-7., 7., 10.], [-7., 7., 11.]).unwrap();
    let affected = grid.caster_tiles(caster, 1.).unwrap();
    assert_eq!(affected.count(), 4);
    assert_eq!(affected.overlap_count(receivers.tiles()), 4);
}

#[test]
fn keeps_the_archived_five_degree_up_sun_terrain_hit_and_trunk() {
    // c3-post-lod-turn/actual-footprint-witness.json, world positions on a sun ray.
    let grid = TileGrid::new(
        [0.817123439440078, -0.08715574274765817, 0.5698360827674228],
        6.076171875,
        32,
        256,
    )
    .unwrap();
    for (receiver, first_hit) in [
        (
            // The independent terrain ray starts 0.5 m above the sampled surface.
            [5380., 94.18132400512695, 5615.],
            [3271.1327537390302, 319.1166059131207, 4144.342578265376],
        ),
        (
            [3850.1298838652883, 149.67117323964825, 5964.873082403761],
            [3821.1858546809253, 152.75839144917808, 5944.688430472561],
        ),
    ] {
        let footprint = grid.receiver_footprint(&[receiver], 0.1).unwrap();
        let up_sun = WorldBounds::new(first_hit, first_hit).unwrap();
        assert!(footprint.caster_may_reach(up_sun).unwrap());
        assert!(
            grid.caster_tiles(up_sun, 0.)
                .unwrap()
                .overlap_count(footprint.tiles())
                > 0
        );
        let below = std::array::from_fn(|i| 2. * receiver[i] - first_hit[i]);
        assert!(
            !footprint
                .caster_may_reach(WorldBounds::new(below, below).unwrap())
                .unwrap()
        );
    }
}

#[test]
fn rejects_invalid_inputs_or_footprints_over_the_residency_limit() {
    assert_eq!(
        TileGrid::new([0.; 3], 1., 8, 16).unwrap_err(),
        CoverageError::InvalidInput
    );
    assert!(WorldBounds::new([0.; 3], [-1., 1., 1.]).is_none());
    let grid = TileGrid::new([0., -1., 0.], 1., 8, 16).unwrap();
    assert_eq!(
        grid.receiver_footprint(&[], 0.).unwrap_err(),
        CoverageError::InvalidInput
    );
    assert_eq!(
        grid.receiver_footprint(&[[0.; 3]], f64::NAN).unwrap_err(),
        CoverageError::InvalidInput
    );
    assert_eq!(
        grid.receiver_footprint(&[[0., 0., 0.], [100., 100., 100.]], 0.)
            .unwrap_err(),
        CoverageError::TileLimitExceeded {
            required: 196,
            limit: 16
        }
    );
    assert_eq!(
        grid.receiver_footprint(&[[1e100, 0., 0.]], 0.).unwrap_err(),
        CoverageError::OutsideGrid
    );
}

#[test]
fn authored_domain_clips_a_large_guarded_view_before_table_admission() {
    let grid = TileGrid::new([0., 0., -1.], 2., 4, 16).unwrap();
    let world = WorldBounds::new([-7., 3., -2.], [3., 9., 3.]).unwrap();
    let view = [[-70., -30., -60.], [90., 100., 70.]];
    assert!(matches!(
        grid.receiver_footprint(&view, 1.),
        Err(CoverageError::TileLimitExceeded { .. })
    ));
    let clipped = grid.bounded_receiver_footprint(&view, 1., world).unwrap();
    assert_eq!(clipped.tiles().count(), 4);
    assert!(clipped.depth()[0] <= -2. && clipped.depth()[1] >= 3.);
    assert!(
        grid.bounded_receiver_footprint(&[[100.; 3]], 1., world)
            .is_none()
    );
}
