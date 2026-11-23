use super::super::{tile_coverage::WorldBounds, tile_pages::PageRevision};
use super::*;

const FIT: TileCoord = TileCoord { x: 0, y: 0 };

fn setup(layers: u32) -> (Arc<TileGrid>, TilePages<u32>, TileAtlas) {
    let grid = Arc::new(TileGrid::new([0., 0., -1.], 1., 16, 64).unwrap());
    let mut catalog = TilePages::with_grid(2, 16, grid.clone(), 2);
    catalog
        .set_bounded_page(
            1,
            WorldBounds::new([8., 8., 701.], [9., 9., 731.]).unwrap(),
            true,
        )
        .unwrap();
    catalog
        .set_bounded_page(
            2,
            WorldBounds::new([24., 8., 10.], [25., 9., 12.]).unwrap(),
            false,
        )
        .unwrap();
    catalog.finish_catalog().unwrap();
    catalog
        .confirm_page(
            catalog.request_page(2).unwrap(),
            PageRevision {
                draw_generation: 1,
                alpha_generation: None,
            },
        )
        .unwrap();
    let layout = AtlasLayout::new(16, 2, layers, 1 << 20).unwrap();
    let atlas = TileAtlas::new(grid.clone(), layout, 512).unwrap();
    (grid, catalog, atlas)
}

fn ready(catalog: &mut TilePages<u32>, generation: u64) {
    catalog
        .confirm_page(
            catalog.request_page(1).unwrap(),
            PageRevision {
                draw_generation: generation,
                alpha_generation: Some(generation),
            },
        )
        .unwrap();
}

fn reserve(
    atlas: &mut TileAtlas,
    catalog: &TilePages<u32>,
    tile: TileCoord,
) -> Result<TileStage, StageUnavailable> {
    atlas.reserve(
        tile,
        LightDepthRange::new(-20., 20.).unwrap(),
        catalog,
        Some(CalibratedTileCost {
            gpu_upper_bound: Duration::from_micros(50),
            staging_bytes: 512,
        }),
        &mut Duration::from_micros(100),
    )
}

#[test]
fn requires_current_caster_and_opaque_or_alpha_acknowledgement() {
    let (grid, mut catalog, mut atlas) = setup(1);
    let footprint = grid.receiver_footprint(&[[8., 8., 0.]], 1.).unwrap();
    assert!(matches!(
        reserve(&mut atlas, &catalog, FIT),
        Err(StageUnavailable::Pending(Pending::CasterCoverage))
    ));
    ready(&mut catalog, 1);
    let stale = reserve(&mut atlas, &catalog, FIT).unwrap();
    let (_, projection) = atlas.target(&stale, &catalog).unwrap();
    assert!(projection.depth.max >= 731.);
    let matrix = projection.clip_from_world();
    assert!((matrix[0] * 8. + matrix[12]).abs() < f32::EPSILON);
    assert!(matrix[10] * 731. + matrix[14] <= 1. + f32::EPSILON);
    assert!(atlas.receiver_table(&footprint, 2, &catalog, 1).is_none());

    ready(&mut catalog, 2);
    assert!(atlas.target(&stale, &catalog).is_none());
    assert!(!atlas.acknowledge(stale.clone(), &catalog, true));
    let current = reserve(&mut atlas, &catalog, FIT).unwrap();
    assert!(!atlas.acknowledge(stale, &catalog, true));
    assert!(atlas.acknowledge(current, &catalog, true));
    assert!(atlas.receiver_table(&footprint, 2, &catalog, 1).is_some());

    catalog.withdraw_page(1).unwrap();
    assert!(atlas.receiver_table(&footprint, 2, &catalog, 2).is_none());
}

#[test]
fn rejected_timing_holds_its_gpu_lease_until_release_and_retries_with_a_fresh_stage() {
    let (grid, mut catalog, mut atlas) = setup(1);
    ready(&mut catalog, 1);
    let footprint = grid.receiver_footprint(&[[8., 8., 0.]], 1.).unwrap();
    let missed = reserve(&mut atlas, &catalog, FIT).unwrap();
    assert_eq!(atlas.staging_tile(&missed), Some(FIT));
    assert!(atlas.receiver_table(&footprint, 2, &catalog, 1).is_none());
    assert!(matches!(
        reserve(&mut atlas, &catalog, FIT),
        Err(StageUnavailable::AtlasFull)
    ));

    // The real producer only does this after the rejected submission is done.
    assert!(!atlas.acknowledge(missed.clone(), &catalog, false));
    assert!(!atlas.owns_stage(&missed));
    assert!(atlas.receiver_table(&footprint, 2, &catalog, 1).is_none());
    ready(&mut catalog, 2);
    let retry = reserve(&mut atlas, &catalog, FIT).unwrap();
    assert_eq!(missed.layer(), retry.layer());
    assert!(!atlas.acknowledge(missed, &catalog, true));
    assert!(atlas.target(&retry, &catalog).is_some());
    assert!(atlas.receiver_table(&footprint, 2, &catalog, 1).is_none());
    assert!(atlas.acknowledge(retry, &catalog, true));
    assert!(atlas.receiver_table(&footprint, 2, &catalog, 1).is_some());
}

#[test]
fn entire_receiver_footprint_checks_depth_grid_and_apron() {
    let (grid, mut catalog, mut atlas) = setup(2);
    let second = TileCoord { x: 1, y: 0 };
    ready(&mut catalog, 1);
    let stage = reserve(&mut atlas, &catalog, FIT).unwrap();
    assert!(atlas.acknowledge(stage, &catalog, true));
    let shared = grid
        .receiver_footprint(&[[8., 8., 0.], [24., 8., 0.]], 1.)
        .unwrap();
    assert!(atlas.receiver_table(&shared, 2, &catalog, 1).is_none());
    let stage = reserve(&mut atlas, &catalog, second).unwrap();
    assert!(atlas.acknowledge(stage, &catalog, true));
    let table = atlas.receiver_table(&shared, 2, &catalog, 1).unwrap();
    assert!(matches!(&table[..],
        [ReceiverTile::Resident(first_entry), ReceiverTile::Resident(last_entry)]
        if first_entry.tile == FIT && last_entry.tile == second
    ));
    assert!(atlas.receiver_table(&shared, 3, &catalog, 1).is_none());
    let deep = grid.receiver_footprint(&[[8., 8., -150.]], 1.).unwrap();
    assert!(atlas.receiver_table(&deep, 2, &catalog, 1).is_none());
    let other = TileGrid::new([0., 0., -1.], 1., 16, 64).unwrap();
    let mismatch = other.receiver_footprint(&[[8., 8., 0.]], 1.).unwrap();
    assert!(atlas.receiver_table(&mismatch, 2, &catalog, 1).is_none());

    ready(&mut catalog, 2);
    assert!(atlas.receiver_table(&shared, 2, &catalog, 2).is_none());
    let disconnected = grid.receiver_footprint(&[[24., 8., 0.]], 1.).unwrap();
    assert!(
        atlas
            .receiver_table(&disconnected, 2, &catalog, 2)
            .is_some()
    );
    catalog.invalidate_source();
    assert!(
        atlas
            .receiver_table(&disconnected, 2, &catalog, 2)
            .is_none()
    );
}

#[test]
fn replacement_waits_for_previous_sampler_and_staging_stays_bounded() {
    let (grid, mut catalog, mut atlas) = setup(2);
    ready(&mut catalog, 1);
    let second = TileCoord { x: 1, y: 0 };
    let stage = reserve(&mut atlas, &catalog, FIT).unwrap();
    let old_layer = atlas.target(&stage, &catalog).unwrap().0;
    assert!(matches!(
        reserve(&mut atlas, &catalog, second),
        Err(StageUnavailable::Pending(Pending::StagingMemory))
    ));
    assert!(atlas.acknowledge(stage, &catalog, true));
    let footprint = grid.receiver_footprint(&[[8., 8., 0.]], 1.).unwrap();
    assert!(atlas.receiver_table(&footprint, 2, &catalog, 9).is_some());

    let replacement = reserve(&mut atlas, &catalog, FIT).unwrap();
    assert_ne!(atlas.target(&replacement, &catalog).unwrap().0, old_layer);
    assert!(atlas.acknowledge(replacement, &catalog, true));
    atlas.retire_completed(8);
    assert!(matches!(
        reserve(&mut atlas, &catalog, second),
        Err(StageUnavailable::AtlasFull)
    ));
    atlas.retire_completed(9);
    let stage = reserve(&mut atlas, &catalog, second).unwrap();
    assert_eq!(atlas.target(&stage, &catalog).unwrap().0, old_layer);
    assert!(!atlas.acknowledge(stage, &catalog, false));
    atlas.retire(FIT);
    assert!(atlas.receiver_table(&footprint, 2, &catalog, 10).is_none());
}

#[test]
fn validates_full_physical_depth_allocation() {
    assert!(AtlasLayout::new(128, 4, 3, 3 * 136 * 136 * 4 - 1).is_none());
    let layout = AtlasLayout::new(128, 4, 3, u64::MAX).unwrap();
    assert_eq!(
        (layout.layers(), layout.side(), layout.bytes()),
        (3, 136, 3 * 136 * 136 * 4)
    );
    assert!(AtlasLayout::new(u32::MAX, 1, 3, u64::MAX).is_none());
    assert!(AtlasLayout::new(u32::MAX, 0, u32::MAX, u64::MAX).is_none());
}

#[test]
fn complete_empty_columns_need_no_layer_and_fail_on_revocation() {
    let (grid, mut catalog, mut atlas) = setup(1);
    let second = TileCoord { x: 1, y: 0 };
    let empty = TileCoord { x: 2, y: 0 };
    assert!(matches!(
        reserve(&mut atlas, &catalog, empty),
        Err(StageUnavailable::EmptyCoverage)
    ));
    let stage = reserve(&mut atlas, &catalog, second).unwrap();
    assert!(atlas.acknowledge(stage, &catalog, true));
    let footprint = grid
        .receiver_footprint(&[[24., 8., 0.], [40., 8., 0.]], 1.)
        .unwrap();
    let table = atlas.receiver_table(&footprint, 2, &catalog, 1).unwrap();
    assert!(matches!(
        &table[..], [ReceiverTile::Resident(entry), ReceiverTile::Empty(tile)]
        if entry.tile == second && *tile == empty
    ));
    catalog.invalidate_source();
    assert!(atlas.receiver_table(&footprint, 2, &catalog, 2).is_none());
}
