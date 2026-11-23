use super::super::tile_coverage::TileGrid;
use super::*;

fn at(x: f64) -> TileRect {
    TileGrid::new([0., 0., -1.], 1., 8, 64)
        .unwrap()
        .receiver_footprint(&[[x, 1., 2.]], 0.)
        .unwrap()
        .tiles()
}

fn cost(ns: u64, bytes: u64) -> Option<CalibratedTileCost> {
    Some(CalibratedTileCost {
        gpu_upper_bound: Duration::from_nanos(ns),
        staging_bytes: bytes,
    })
}

#[test]
fn packed_depth_charges_staging_without_fabricating_draws_and_revokes_with_its_catalog() {
    let grid = Arc::new(TileGrid::new([0., 0., -1.], 1., 8, 64).unwrap());
    let mut pages = TilePages::for_packed_depth(1, 64, grid, 1, 96);
    let bounds = WorldBounds::new([1., 1., 1.], [2., 2., 2.]).unwrap();
    pages.set_bounded_page(1, bounds, true).unwrap();
    pages.finish_catalog().unwrap();
    let tile = pages.nonempty_columns().unwrap().next().unwrap();
    assert!(pages.request_page(1).is_none());
    let mut budget = Duration::ZERO;
    let mut too_small = TileAdmission::new(95);
    assert!(matches!(
        too_small.reserve(tile, &pages, None, &mut budget),
        Err(Pending::StagingMemory)
    ));
    let mut fits = TileAdmission::new(96);
    assert!(matches!(
        fits.reserve(tile, &pages, cost(1, 96), &mut budget),
        Err(Pending::Calibration)
    ));
    let work = fits.reserve(tile, &pages, None, &mut budget).unwrap();
    assert_eq!(budget, Duration::ZERO);
    assert!(work.current(&pages));
    pages.invalidate_source();
    assert!(fits.finish(work, &pages, true).is_none());
}

#[test]
fn complete_catalog_scale_and_alpha_gate_fail_closed() {
    let mut pages = TilePages::new(2, 2);
    let rect = at(1.);
    let tile = rect.iter().next().unwrap();
    pages.set_page(1, rect, false).unwrap();
    assert_eq!(pages.finish_catalog(), Err(CatalogError::IncompleteCatalog));
    assert!(pages.required_pages(tile).is_err());
    pages.set_page(2, rect, true).unwrap();
    pages.finish_catalog().unwrap();
    assert_eq!(pages.page_links(), 2);
    assert_eq!(
        pages.required_pages(tile).unwrap().collect::<Vec<_>>(),
        [1, 2]
    );
    pages
        .confirm_page(
            pages.request_page(1).unwrap(),
            PageRevision {
                draw_generation: 7,
                alpha_generation: None,
            },
        )
        .unwrap();
    assert!(pages.stamp(tile).is_none());
    assert_eq!(
        pages.confirm_page(
            pages.request_page(2).unwrap(),
            PageRevision {
                draw_generation: 3,
                alpha_generation: None
            }
        ),
        Err(CatalogError::MissingAlpha)
    );
    assert!(pages.stamp(tile).is_none());
    pages
        .confirm_page(
            pages.request_page(2).unwrap(),
            PageRevision {
                draw_generation: 3,
                alpha_generation: Some(9),
            },
        )
        .unwrap();
    assert!(pages.stamp(tile).is_some());
    assert_eq!(
        pages.set_page(3, at(9.), false),
        Err(CatalogError::CoverageLimit)
    );
    assert_eq!(pages.page_links(), 2);
    pages.remove_page(2);
    assert_eq!(pages.finish_catalog(), Err(CatalogError::CoverageLimit));
    assert!(pages.stamp(tile).is_none());
}

#[test]
fn page_move_and_alpha_replacement_revoke_old_work() {
    let mut pages = TilePages::new(1, 4);
    let old = at(1.);
    let tile = old.iter().next().unwrap();
    pages.set_page(1, old, true).unwrap();
    pages.finish_catalog().unwrap();
    pages
        .confirm_page(
            pages.request_page(1).unwrap(),
            PageRevision {
                draw_generation: 8,
                alpha_generation: Some(1),
            },
        )
        .unwrap();
    let mut frame_time = Duration::from_nanos(100);
    let mut queue = TileAdmission::new(10);
    let work = queue
        .reserve(tile, &pages, cost(25, 10), &mut frame_time)
        .unwrap();
    let stale_page = pages.request_page(1).unwrap();
    pages.withdraw_page(1).unwrap();
    assert_eq!(
        pages.confirm_page(
            stale_page,
            PageRevision {
                draw_generation: 8,
                alpha_generation: Some(1)
            }
        ),
        Err(CatalogError::StalePage)
    );
    pages
        .confirm_page(
            pages.request_page(1).unwrap(),
            PageRevision {
                draw_generation: 8,
                alpha_generation: Some(2),
            },
        )
        .unwrap();
    let new = at(9.);
    let new_tile = new.iter().next().unwrap();
    assert!(matches!(
        queue.reserve(new_tile, &pages, cost(1, 1), &mut frame_time),
        Err(Pending::StagingMemory)
    ));
    assert!(queue.finish(work, &pages, true).is_none());
    let work = queue
        .reserve(tile, &pages, cost(1, 10), &mut frame_time)
        .unwrap();
    pages.set_page(1, new, true).unwrap();
    assert_eq!(pages.required_pages(tile).unwrap().count(), 0);
    assert_eq!(
        pages.required_pages(new_tile).unwrap().collect::<Vec<_>>(),
        [1]
    );
    assert!(queue.finish(work, &pages, true).is_none());
    assert!(pages.stamp(new_tile).is_none());
}

#[test]
fn time_budget_uses_calibrated_durations_and_completion_cannot_cross_catalogs() {
    let mut pages = TilePages::<usize>::new(0, 4);
    pages.finish_catalog().unwrap();
    let tile = at(1.).iter().next().unwrap();
    let mut time = Duration::from_micros(250);
    let mut queue = TileAdmission::new(2);
    assert!(matches!(
        queue.reserve(tile, &pages, None, &mut time),
        Err(Pending::Calibration)
    ));
    assert!(matches!(
        queue.reserve(tile, &pages, cost(250_001, 1), &mut time),
        Err(Pending::FrameTime)
    ));
    let first = queue
        .reserve(tile, &pages, cost(249_999, 1), &mut time)
        .unwrap();
    assert_eq!(time, Duration::from_nanos(1));
    let mut next = TilePages::<usize>::new(0, 4);
    next.finish_catalog().unwrap();
    assert!(queue.finish(first, &next, true).is_none());
    let last = queue.reserve(tile, &next, cost(1, 1), &mut time).unwrap();
    let complete = queue.finish(last, &next, true).unwrap();
    assert!(complete.current(&next));
    next.set_page(1, at(1.), true).unwrap();
    assert!(!complete.current(&next));
    assert_eq!(time, Duration::ZERO);
}
