use super::*;
use crate::terrain::{PageData, PageSource, tests::Fixture};
use mundus_world::{Terrain, TerrainSample};
mod editor;

fn fixture() -> Fixture {
    fixture_grid(8, 3)
}

fn fixture_grid(columns: u32, rows: u32) -> Fixture {
    IoTaskPool::get_or_init(|| bevy::tasks::TaskPoolBuilder::new().num_threads(2).build());
    let mut f = Fixture::grid(columns, rows, false);
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    let layout = room.source.layout;
    let terrain = Terrain {
        origin: layout.origin,
        spacing: layout.spacing,
        dimensions: layout.dimensions,
        samples: vec![
            TerrainSample {
                height: 0.,
                material: 0
            };
            layout.dimensions.into_iter().map(|n| n as usize).product()
        ],
    };
    room.source = Arc::new(PageSource::new(
        layout,
        PageData::Authoring(terrain),
        vec![],
        room.source.bounds,
    ));
    f.upload(0, 0, true);
    f.poll();
    f.world.flush();
    f
}

fn tick(f: &mut Fixture) {
    let t = &mut f.terrain;
    t.frame += 1;
    t.overview
        .update(
            t.frame,
            &t.vfs,
            t.delay,
            t.device_limit,
            &mut t.rooms,
            &mut f.rooms,
            &mut f.meshes,
            &mut f.world.commands(),
            None,
        )
        .unwrap();
    f.world.flush();
    let ledger = &t.overview.ledger;
    assert!(ledger.reserved <= ledger.budget.gpu_bytes);
    assert!(ledger.confirmed <= ledger.reserved);
    assert!(ledger.reading <= ledger.budget.read_bytes);
    assert!(t.overview.jobs.len() <= MAX_JOBS);
}

fn acknowledge(f: &mut Fixture) {
    let overview = &mut f.terrain.overview;
    for j in &mut overview.jobs {
        if let Stage::Uploading { result: ready, .. } = &mut j.stage
            && ready.is_none()
        {
            *ready = Some(Ok(()));
            overview.ledger.confirmed += j.ticket.cost.gpu;
        }
    }
}

fn until(f: &mut Fixture, confirm: bool, done: impl Fn(&Overview) -> bool) {
    let start = std::time::Instant::now();
    loop {
        tick(f);
        if done(&f.terrain.overview) {
            return;
        }
        if confirm {
            acknowledge(f);
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "overview did not reach requested stage"
        );
        std::thread::yield_now();
    }
}

#[test]
fn startup_requires_the_held_eye_cut_and_its_confirmed_exclusive_draw_owners() {
    let mut f = fixture_grid(8, 1);
    f.upload(1, 0, true);
    f.poll();
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
    let startup = |f: &Fixture| f.terrain.startup_coverage("yard", Vec3::ZERO);
    let bootstrap = startup(&f);
    assert_eq!((bootstrap.near_required, bootstrap.near_confirmed), (2, 2));
    assert_ne!(bootstrap.overview.active, bootstrap.overview.target);
    assert_eq!(bootstrap.overview.generation, Some(1));
    assert!(!bootstrap.ready);

    let budget = f.terrain.overview.ledger.budget.gpu_bytes;
    f.terrain.overview.ledger.budget.gpu_bytes = f.terrain.overview.ledger.reserved;
    tick(&mut f);
    let held = startup(&f);
    assert_eq!(
        held.overview.overview_state,
        StartupOverviewState::BudgetHold
    );
    assert_eq!(held.overview.held_available_bytes, Some(0));
    assert_eq!(held.overview.generation, Some(1));
    assert!(!held.ready);

    f.terrain.overview.ledger.budget.gpu_bytes = budget;
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() > 1);
    let complete = startup(&f);
    assert!(complete.ready);
    assert_eq!(complete.overview.generation, Some(2));
    assert_eq!(complete.overview.active, complete.overview.target);
    f.terrain
        .rooms
        .get_mut("yard")
        .unwrap()
        .pages
        .get_mut(&0)
        .unwrap()
        .visible = false;
    let missing_owner = startup(&f);
    assert_eq!(missing_owner.overview.misplaced_near, 1);
    assert_eq!(
        missing_owner.overview.confirmed_owners + 1,
        complete.overview.target.len()
    );
    assert!(!missing_owner.ready);

    f.terrain.overview.ledger.budget.gpu_bytes = 0;
    assert_eq!(
        startup(&f).overview.overview_state,
        StartupOverviewState::Disabled
    );
    assert!(!startup(&f).ready);
}

#[test]
fn pending_refinement_exchanges_owners_atomically_and_eviction_restores_its_own_fallback() {
    let mut f = fixture();
    let evidence = tempfile::tempdir().unwrap();
    f.terrain.overview = Overview::new(Budgets::default(), Some(evidence.path())).unwrap();
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
    let root_mesh = f.terrain.overview.rooms["yard"]
        .1
        .assets
        .values()
        .next()
        .unwrap()
        .buffer
        .mesh
        .id();
    let (near, near_mesh) = f.terrain.binding("yard", [0, 0]).unwrap();
    assert_eq!(f.world.get::<Visibility>(near), Some(&Visibility::Hidden));
    assert_eq!(f.rooms.terrain_draw_count("yard"), 1);
    until(&mut f, false, |o| {
        o.jobs
            .iter()
            .any(|j| matches!(j.stage, Stage::Uploading { result: None, .. }))
    });
    assert!(!f.terrain.settled());
    let cut = &f.terrain.overview.rooms["yard"].1;
    assert_eq!(cut.active.len(), 1);
    assert_eq!(
        cut.assets[cut.active.first().unwrap()].buffer.mesh.id(),
        root_mesh
    );
    assert_eq!(f.rooms.terrain_draw_count("yard"), 1);

    until(&mut f, true, |o| o.rooms["yard"].1.active.len() > 1);
    assert!(f.terrain.overview.jobs.is_empty());
    assert!(!f.terrain.overview.ledger.retired.is_empty());
    assert!(!f.terrain.settled());
    let cut = &f.terrain.overview.rooms["yard"].1;
    let key = CoverTile {
        tile: TerrainTile {
            level: 0,
            coord: [0, 0],
        },
        stitch_mask: 0,
    };
    assert_eq!(f.rooms.terrain_draw_count("yard"), cut.active.len());
    assert_eq!(
        f.world.get::<Visibility>(near),
        Some(&Visibility::Inherited)
    );
    assert!(cut.assets[&key].entity.is_none());
    let fallback = cut.assets[&key].buffer.mesh.id();
    assert_ne!(fallback, near_mesh);
    assert!(
        f.terrain
            .overview
            .ledger
            .retired
            .iter()
            .any(|r| r.id == root_mesh)
    );

    let page = f
        .terrain
        .rooms
        .get_mut("yard")
        .unwrap()
        .pages
        .remove(&0)
        .unwrap();
    f.terrain
        .evict("yard", page, &mut f.rooms, &mut f.world.commands())
        .unwrap();
    tick(&mut f);
    let cut = &f.terrain.overview.rooms["yard"].1;
    let entity = cut.assets[&key].entity.unwrap();
    assert_eq!(f.world.get::<Mesh3d>(entity).unwrap().id(), fallback);
    assert!(f.world.get_entity(near).is_err());
    assert_eq!(f.rooms.terrain_draw_count("yard"), cut.active.len());
    f.terrain.overview.flush().unwrap();
    let trace = std::fs::read_to_string(evidence.path().join("terrain_overview.csv")).unwrap();
    let mut rows = trace.lines();
    let columns: Vec<_> = rows.next().unwrap().split(',').collect();
    assert_eq!(
        &columns[23..],
        &["active_keys", "near_keys", "overview_keys"]
    );
    let mut ownerships = Vec::new();
    for line in rows {
        let fields: Vec<_> = line.split(',').collect();
        assert_eq!(fields.len(), columns.len(), "{line}");
        if matches!(fields[1], "publish" | "ownership") {
            ownerships.push((fields[23], fields[24], fields[25]));
        }
    }
    let [root_cut, refined, evicted] = ownerships.as_slice() else {
        panic!("unexpected ownership transitions: {ownerships:?}");
    };
    assert_eq!(root_cut.0, root_cut.2);
    assert_eq!(root_cut.1, "");
    assert_eq!(refined.1, "0:0");
    assert!(refined.0.split('|').any(|k| k == "0:0:0:0"));
    assert!(refined.2.split('|').all(|k| k != "0:0:0:0"));
    assert_eq!(evicted.1, "");
    assert_eq!(evicted.0, evicted.2);
    assert!(f.terrain.retired.iter().any(|r| r.ids.contains(&near_mesh)));
}

#[test]
fn failed_or_over_budget_target_leaves_the_root_gpu_binding_in_place() {
    for fail in [false, true] {
        let mut f = fixture();
        until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
        let overview = &mut f.terrain.overview;
        let root = overview.rooms["yard"].1.assets.values().next().unwrap();
        let entity = root.entity.unwrap();
        let id = root.buffer.mesh.id();
        let reserved = overview.ledger.reserved;
        if fail {
            // The read must fail on the missing cooked product.
            let room = f.terrain.rooms.get_mut("yard").unwrap();
            room.source = Arc::new(PageSource::new(
                room.source.layout,
                PageData::Cooked,
                vec![],
                room.source.bounds,
            ));
            until(&mut f, false, |o| {
                o.rooms["yard"].1.generation > 1
                    && o.rooms["yard"].1.proposal.is_none()
                    && o.jobs.is_empty()
            });
        } else {
            overview.ledger.budget.gpu_bytes = reserved;
            tick(&mut f);
            let o = &f.terrain.overview;
            assert!(
                o.rooms["yard"]
                    .1
                    .proposal
                    .as_ref()
                    .unwrap()
                    .held_at
                    .is_some()
            );
            assert!(o.jobs.is_empty());
            assert!(f.terrain.settled());
        }
        assert_eq!(f.terrain.overview.rooms["yard"].1.active.len(), 1);
        assert_eq!(f.terrain.overview.ledger.reserved, reserved);
        assert_eq!(f.world.get::<Mesh3d>(entity).unwrap().id(), id);
        assert_eq!(f.rooms.terrain_draw_count("yard"), 1);
    }
}

#[test]
fn teleport_cannot_revive_an_obsolete_upload_and_shared_tiles_keep_their_meshes() {
    let mut f = fixture();
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
    let origin = CoverTile {
        tile: TerrainTile {
            level: 0,
            coord: [0, 0],
        },
        stitch_mask: 0,
    };
    until(&mut f, false, |o| {
        o.jobs.iter().any(|j| {
            j.ticket.key == origin && matches!(j.stage, Stage::Uploading { result: None, .. })
        })
    });
    let old = f
        .terrain
        .overview
        .jobs
        .iter()
        .find_map(|j| match &j.stage {
            Stage::Uploading { buffer, .. } if j.ticket.key == origin => Some(buffer.mesh.id()),
            _ => None,
        })
        .unwrap();
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(Vec2::new(120., 0.));
    tick(&mut f);
    assert!(
        f.terrain
            .overview
            .jobs
            .iter()
            .any(|j| j.stale && j.ticket.key == origin)
    );
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(Vec2::ZERO);
    tick(&mut f);
    assert!(
        f.terrain
            .overview
            .jobs
            .iter()
            .any(|j| j.stale && j.ticket.key == origin)
    );
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() > 1);
    let cut = &f.terrain.overview.rooms["yard"].1;
    assert_ne!(cut.assets[&origin].buffer.mesh.id(), old);
    assert!(
        f.terrain
            .overview
            .ledger
            .retired
            .iter()
            .any(|r| r.id == old)
    );
    let old_assets: BTreeMap<_, _> = cut
        .assets
        .iter()
        .map(|(k, a)| (*k, a.buffer.mesh.id()))
        .collect();
    let old_cut = cut.active.clone();
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(Vec2::new(55., 0.));
    until(&mut f, true, |o| o.rooms["yard"].1.active != old_cut);
    let cut = &f.terrain.overview.rooms["yard"].1;
    assert!(cut.active.intersection(&old_cut).count() > 0);
    for k in cut.active.intersection(&old_cut) {
        assert_eq!(old_assets[k], cut.assets[k].buffer.mesh.id());
    }
}

#[test]
fn camera_reassignment_invalidates_a_complete_unpublished_target_before_new_admission() {
    let mut f = fixture();
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
    until(&mut f, true, |o| o.rooms["yard"].1.complete());
    let old = f.terrain.overview.rooms["yard"]
        .1
        .proposal
        .as_ref()
        .unwrap()
        .keys
        .clone();
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.ready = false;
    room.eye = Some(Vec2::new(120., 0.));
    tick(&mut f);
    let cut = &f.terrain.overview.rooms["yard"].1;
    assert_eq!(cut.active.len(), 1);
    let target = cut.proposal.as_ref().unwrap();
    assert_ne!(target.keys, old);
    assert!(!target.admitted);
    let wanted = target.keys.clone();
    f.terrain.rooms.get_mut("yard").unwrap().ready = true;
    until(&mut f, true, |o| o.rooms["yard"].1.active == wanted);
}

#[test]
fn root_failure_retries_once_at_a_new_camera_cell() {
    let mut f = fixture();
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    let valid = room.source.clone();
    room.source = Arc::new(PageSource::new(
        valid.layout,
        PageData::Cooked,
        vec![],
        valid.bounds,
    ));
    until(&mut f, false, |o| {
        o.rooms["yard"].1.proposal.is_none() && o.jobs.is_empty()
    });
    let generation = f.terrain.overview.rooms["yard"].1.generation;
    f.terrain.rooms.get_mut("yard").unwrap().source = valid;
    for _ in 0..3 {
        tick(&mut f);
    }
    assert_eq!(f.terrain.overview.rooms["yard"].1.generation, generation);
    assert!(f.terrain.overview.rooms["yard"].1.active.is_empty());
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(Vec2::new(20., 0.));
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
    assert_eq!(
        f.terrain.overview.rooms["yard"].1.generation,
        generation + 1
    );
}

#[test]
fn root_mesh_supplies_valid_draw_bounds_even_if_the_last_base_page_collapses() {
    let mut f = fixture();
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    let mut layout = room.source.layout;
    layout.origin = [16_777_088., 0.];
    layout.spacing = 1.5;
    layout.dimensions = [161, 33];
    assert!(layout.page_bounds([9, 0]).is_none());
    let terrain = Terrain {
        origin: layout.origin,
        spacing: layout.spacing,
        dimensions: layout.dimensions,
        samples: vec![
            TerrainSample {
                height: 0.,
                material: 0
            };
            161 * 33
        ],
    };
    room.source = Arc::new(PageSource::new(
        layout,
        PageData::Authoring(terrain),
        vec![],
        mundus_world::Bounds {
            min: [layout.origin[0], -1., 0.],
            max: [layout.origin[0] + 256., 1., 64.],
        },
    ));
    room.eye = Some(Vec2::from_array(layout.origin));
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
    let cut = &f.terrain.overview.rooms["yard"].1;
    let a = cut.assets.values().next().unwrap();
    let bounds = f.world.get::<Aabb>(a.entity.unwrap()).unwrap();
    assert!(bounds.half_extents.x > 0.);
    assert_eq!(bounds.half_extents.y, 0.);
}
