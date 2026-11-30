use super::*;
use crate::terrain::{PageData, PageSource, tests::Fixture};
use bevy::camera::primitives::Aabb;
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
            Instant::now(),
            &t.vfs,
            t.delay,
            t.device_limit,
            &mut t.rooms,
            &mut f.rooms,
            &mut PageAssets {
                meshes: &mut f.meshes,
                cache: &mut f.cache,
                images: &mut f.images,
                materials: &mut f.materials,
            },
            &mut f.world.commands(),
            None,
        )
        .unwrap();
    f.world.flush();
    let ledger = &t.overview.ledger;
    assert!(ledger.reserved <= ledger.budget.gpu_bytes);
    assert!(ledger.confirmed <= ledger.reserved);
    assert!(ledger.reading <= ledger.budget.read_bytes);
    let reading = t.overview.reading_jobs();
    assert!(reading <= MAX_READ_JOBS);
    assert!(t.overview.jobs.len() - reading <= MAX_UPLOAD_JOBS);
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
fn ray_sources_follow_confirmed_overview_ownership_and_memory_limits() {
    use crate::{
        frame_budget::FrameBudget,
        terrain::ray::{TerrainRaySources, TerrainRayTile},
    };
    let mut f = fixture_grid(16, 9);
    let sources = TerrainRaySources::new(1 << 20);
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    let root = room.root;
    room.ray_sources = Some(sources.clone());
    let coord = [15, 8];
    assert_eq!(
        f.terrain.ray_layout("yard", root).unwrap().page_counts(),
        [16, 9]
    );
    assert!(f.terrain.ray_page_at("yard", root, coord).is_none());
    until(&mut f, false, |o| {
        o.jobs
            .iter()
            .any(|j| matches!(j.stage, Stage::Uploading { .. }))
    });
    assert!(
        f.terrain.ray_page_at("yard", root, coord).is_none(),
        "unconfirmed upload"
    );
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
    let page = f.terrain.ray_page_at("yard", root, coord).unwrap();
    assert_eq!(page.bounds().max().y, 0.0);
    let geometry_bytes = page.geometry_bytes();
    let coarse_key = page.key.clone();
    assert!(matches!(coarse_key.tile, TerrainRayTile::Overview { .. }));
    let mut budget = FrameBudget::new(Duration::ZERO, Instant::now);
    let geometry = sources.capture(&page, &f.meshes, &mut budget).unwrap();
    assert!(
        sources.capture(&page, &f.meshes, &mut budget).is_none(),
        "time is exhausted"
    );
    assert_eq!(sources.resident_bytes().1, geometry_bytes);
    let pin = geometry.clone();
    drop(geometry);
    assert_eq!(sources.resident_bytes().1, geometry_bytes);
    drop(pin);
    assert_eq!(sources.resident_bytes().1, 0);
    assert!(sources.resident_bytes().0 > 0);
    let tight = TerrainRaySources::new(geometry_bytes - 1);
    assert!(
        tight
            .capture(
                &page,
                &f.meshes,
                &mut FrameBudget::new(Duration::MAX, Instant::now)
            )
            .is_none()
    );
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() > 1);
    assert_ne!(
        f.terrain.ray_page_at("yard", root, coord).unwrap().key,
        coarse_key
    );
    f.terrain.rooms.get_mut("yard").unwrap().allowed = false;
    assert!(f.terrain.ray_page_at("yard", root, coord).is_none());
    drop(f);
    assert_eq!(sources.resident_bytes(), (0, 0));
}

#[test]
fn next_reads_overlap_unacknowledged_uploads_and_wait_when_both_stages_are_full() {
    let mut f = fixture_grid(16, 9);
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
    let original = f.terrain.overview.rooms["yard"].1.active.clone();
    let pending_uploads = |o: &Overview| {
        o.jobs
            .iter()
            .filter(|job| matches!(job.stage, Stage::Uploading { result: None, .. }))
            .count()
    };
    until(&mut f, false, |o| pending_uploads(o) == 8);

    for _ in 0..4 {
        tick(&mut f);
        let overview = &f.terrain.overview;
        assert_eq!(pending_uploads(overview), 8);
        assert_eq!(
            overview
                .jobs
                .iter()
                .filter(|job| matches!(job.stage, Stage::Reading(_)))
                .count(),
            8,
            "free read slots should advance while uploads wait for acknowledgment"
        );
        assert_eq!(overview.rooms["yard"].1.active, original);
    }

    let overview = &mut f.terrain.overview;
    // Put the acknowledged upload ahead of every reader, preserving reader age.
    overview
        .jobs
        .sort_by_key(|j| matches!(j.stage, Stage::Reading(_)));
    let (uploads, readers) = overview.jobs.split_at_mut(MAX_UPLOAD_JOBS);
    let oldest = readers[0].ticket.key;
    let start = std::time::Instant::now();
    while readers
        .iter()
        .any(|job| matches!(&job.stage, Stage::Reading(task) if !task.is_finished()))
    {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::yield_now();
    }
    let upload = &mut uploads[0];
    let Stage::Uploading { result, .. } = &mut upload.stage else {
        panic!("expected a held upload");
    };
    *result = Some(Ok(()));
    overview.ledger.confirmed += upload.ticket.cost.gpu;
    tick(&mut f);
    let overview = &f.terrain.overview;
    assert_eq!(pending_uploads(overview), 8);
    assert!(
        overview
            .jobs
            .iter()
            .any(|j| { j.ticket.key == oldest && matches!(j.stage, Stage::Uploading { .. }) })
    );

    acknowledge(&mut f);
    until(&mut f, true, |o| o.rooms["yard"].1.active != original);
    let expected = refined_keys(&f.terrain.rooms["yard"].source.layout, [0, 0]);
    assert_eq!(
        f.terrain.overview.rooms["yard"].1.active,
        expected.into_iter().collect()
    );
}

#[test]
fn initial_main_cover_publishes_before_full_view_readiness() {
    let mut f = fixture_grid(8, 1);
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.ready = false;
    let root = room.root;
    assert!(!f.terrain.initial_cover_available("yard", root));

    until(&mut f, true, |o| {
        o.rooms["yard"].1.published_generation == Some(1)
    });
    assert!(!f.terrain.initial_cover_available("yard", root));

    f.upload(1, 0, true);
    f.poll();
    assert!(f.terrain.initial_cover_available("yard", root));
    assert!(
        !f.terrain
            .initial_cover_available("yard", Entity::PLACEHOLDER)
    );
    assert!(!f.terrain.rooms["yard"].ready);
}

#[test]
fn overview_readmits_at_the_same_eye_after_device_limits_arrive() {
    let mut f = fixture();
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
    let device_limit = f.terrain.device_limit;
    let old_queue_done = Arc::new(std::sync::atomic::AtomicBool::new(true));
    f.terrain
        .replace_device(&mut f.rooms, &mut f.world.commands(), |surface| {
            surface.revoke(Some(&mut f.images), Some(&mut f.materials), &old_queue_done);
        })
        .unwrap();
    f.world.flush();

    // Update can run before extraction reports the replacement device's limit.
    assert_eq!(f.terrain.device_limit, 0);
    tick(&mut f);
    assert!(f.terrain.overview.jobs.is_empty());

    f.terrain.device_limit = device_limit;
    tick(&mut f);
    assert!(!f.terrain.overview.jobs.is_empty());
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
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
fn shared_budget_keeps_the_root_funded_while_refinement_waits_and_reuses_it_under_pressure() {
    use crate::memory::{self, BackingKind, Consumer, Memory};
    let mut f = fixture();
    let mut app = App::new();
    let (texture, _) = memory::install(&mut app, Default::default());
    let account = app
        .world()
        .resource::<Memory>()
        .account(Consumer::Terrain, BackingKind::Dedicated);
    f.terrain = f.terrain.with_memory(account);
    let initial_free = texture.free();
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
    let root = f.terrain.overview.rooms["yard"]
        .1
        .assets
        .values()
        .next()
        .unwrap();
    let root_image = root.buffer.samples.id();
    let root_key = root.ticket.key;
    let root_bytes = u64::from(root.buffer.geometry.vertices) * 48;
    assert_eq!(initial_free - texture.free(), root_bytes);

    let competing = texture.reserve(texture.free()).unwrap();
    tick(&mut f);
    assert!(f.terrain.overview.jobs.is_empty());
    let cut = &f.terrain.overview.rooms["yard"].1;
    let proposal = cut.proposal.as_ref().unwrap();
    assert!(!proposal.admitted);
    assert_eq!(proposal.held_at, Some((0, proposal.sample_bytes)));
    assert_eq!(cut.assets[&root_key].buffer.samples.id(), root_image);
    drop(competing);
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() > 1);
    let cut = &f.terrain.overview.rooms["yard"].1;
    assert_eq!(
        cut.dormant_root.as_ref().unwrap().buffer.samples.id(),
        root_image
    );
    let used = initial_free - texture.free();
    assert_eq!(
        used,
        root_bytes
            + cut
                .assets
                .values()
                .map(|a| u64::from(a.buffer.geometry.vertices) * 48)
                .sum::<u64>()
    );

    // An auxiliary view may fall back to its already prepared root. The
    // main placement view keeps its nearby ground under the same pressure.
    f.terrain.rooms.get_mut("yard").unwrap().main = false;
    texture.set_coverage_need(Some(initial_free));
    tick(&mut f);
    let overview = &f.terrain.overview;
    let cut = &overview.rooms["yard"].1;
    assert_eq!(cut.active, [root_key].into_iter().collect());
    assert_eq!(cut.assets[&root_key].buffer.samples.id(), root_image);
    assert!(cut.assets[&root_key].entity.is_some());
    assert!(overview.jobs.is_empty());
    assert!(!overview.ledger.retired.is_empty());
    texture.set_coverage_need(None);
    assert_eq!(initial_free - texture.free(), used);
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
        .material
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
        cut.assets[cut.active.first().unwrap()].buffer.material.id(),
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
    let fallback = cut.assets[&key].buffer.material.id();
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
    assert_eq!(
        f.world
            .get::<MeshMaterial3d<SurfaceMaterial>>(entity)
            .unwrap()
            .id(),
        fallback
    );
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
    assert!(
        f.terrain
            .retired
            .iter()
            .any(|r| r.surface.material == near_mesh)
    );
}

#[test]
fn failed_or_over_budget_target_leaves_the_root_gpu_binding_in_place() {
    for fail in [false, true] {
        let mut f = fixture();
        until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
        let overview = &mut f.terrain.overview;
        let root = overview.rooms["yard"].1.assets.values().next().unwrap();
        let entity = root.entity.unwrap();
        let id = root.buffer.material.id();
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
        assert_eq!(
            f.world
                .get::<MeshMaterial3d<SurfaceMaterial>>(entity)
                .unwrap()
                .id(),
            id
        );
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
            Stage::Uploading { buffer, .. } if j.ticket.key == origin => Some(buffer.material.id()),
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
    assert_ne!(cut.assets[&origin].buffer.material.id(), old);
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
        .map(|(k, a)| (*k, a.buffer.material.id()))
        .collect();
    let old_cut = cut.active.clone();
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(Vec2::new(55., 0.));
    until(&mut f, true, |o| o.rooms["yard"].1.active != old_cut);
    let cut = &f.terrain.overview.rooms["yard"].1;
    assert!(cut.active.intersection(&old_cut).count() > 0);
    for k in cut.active.intersection(&old_cut) {
        assert_eq!(old_assets[k], cut.assets[k].buffer.material.id());
    }
}

fn move_direct(f: &mut Fixture, x: f32) {
    let old = f.terrain.rooms["yard"].eye.unwrap();
    let eye = Vec2::new(x, old.y);
    f.terrain
        .request_steps(("yard", Vec3::new(eye.x, 0., eye.y)), None, Some(eye - old));
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(eye);
    tick(f);
}

fn moving_proposal(ready: bool) -> Fixture {
    let mut f = fixture_grid(24, 6);
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
    f.terrain.rooms.get_mut("yard").unwrap().ready = ready;
    until(&mut f, false, |o| {
        o.jobs
            .iter()
            .any(|job| matches!(job.stage, Stage::Uploading { result: None, .. }))
    });
    f
}

#[test]
fn admitted_overview_cut_can_publish_after_several_direct_center_changes() {
    assert_cut_finishes_during_motion(true, Detail::Refined);
}

#[test]
fn startup_cover_can_publish_after_several_direct_center_changes() {
    assert_cut_finishes_during_motion(false, Detail::Near);
}

fn assert_cut_finishes_during_motion(ready: bool, detail: Detail) {
    let mut f = moving_proposal(ready);
    let first = &f.terrain.overview.rooms["yard"].1;
    let (generation, keys) = (
        first.generation,
        first.proposal.as_ref().unwrap().keys.clone(),
    );
    let active = first.active.clone();
    for x in [8., 16., 24., 32., 40., 48.] {
        move_direct(&mut f, x);
        let cut = &f.terrain.overview.rooms["yard"].1;
        assert_eq!(cut.driver, Some(([0, 0], detail)));
        assert_eq!(cut.generation, generation);
        assert_eq!(cut.active, active);
        assert_eq!(cut.proposal.as_ref().unwrap().keys, keys);
    }
    // Complete each actual worker/acknowledgment batch before advancing the
    // synthetic frame clock. Busy-polling otherwise ages a real I/O task by
    // hundreds of synthetic frames before its worker runs.
    let start = std::time::Instant::now();
    loop {
        while !f.terrain.overview.jobs.is_empty() {
            acknowledge(&mut f);
            f.terrain
                .overview
                .poll(&mut PageAssets {
                    meshes: &mut f.meshes,
                    cache: &mut f.cache,
                    images: &mut f.images,
                    materials: &mut f.materials,
                })
                .unwrap();
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "overview worker did not finish"
            );
            std::thread::yield_now();
        }
        tick(&mut f);
        let cut = &f.terrain.overview.rooms["yard"].1;
        if cut.active == keys {
            break;
        }
        assert_eq!(cut.generation, generation);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "retained cut did not publish"
        );
    }
    let cut = &f.terrain.overview.rooms["yard"].1;
    assert_eq!(cut.published_generation, Some(generation));
    assert_eq!(cut.driver, Some(([3, 0], detail)));
    assert!(cut.generation > generation);
    assert_eq!(
        cut.active
            .iter()
            .filter(|key| cut.assets.contains_key(key))
            .count(),
        cut.active.len()
    );
}

#[test]
fn admitted_overview_retention_has_a_spatial_and_progress_bound() {
    let mut f = moving_proposal(true);
    let cut = &mut f.terrain.overview.rooms.get_mut("yard").unwrap().1;
    let now = Instant::now();
    let timeout = Duration::from_millis(200);
    cut.proposal.as_mut().unwrap().last_progress = Some(now);
    for detail in [Detail::Near, Detail::Refined] {
        cut.driver = Some(([0, 0], detail));
        assert!(cut.can_finish_near([MOTION_CENTER_RADIUS, 0], detail, now, timeout));
        assert!(!cut.can_finish_near([MOTION_CENTER_RADIUS + 1, 0], detail, now, timeout));
        assert!(cut.can_finish_near([1, 0], detail, now + timeout, timeout));
        assert!(!cut.can_finish_near(
            [1, 0],
            detail,
            now + timeout + Duration::from_nanos(1),
            timeout
        ));
    }
}

#[test]
fn reversal_and_uncommanded_center_change_replace_the_retained_cut() {
    for reverse in [false, true] {
        let mut f = moving_proposal(true);
        let generation = f.terrain.overview.rooms["yard"].1.generation;
        for x in [8., 16., 24., 32.] {
            move_direct(&mut f, x);
        }
        assert_eq!(f.terrain.overview.rooms["yard"].1.generation, generation);
        let expected = if reverse {
            move_direct(&mut f, 24.);
            [1, 0]
        } else {
            // Even an adjacent cell change without a direct proposal is a reassignment.
            f.terrain.rooms.get_mut("yard").unwrap().eye = Some(Vec2::new(48., 0.));
            tick(&mut f);
            [3, 0]
        };
        let cut = &f.terrain.overview.rooms["yard"].1;
        assert_eq!(cut.driver, Some((expected, Detail::Refined)));
        assert!(cut.generation > generation);
        assert_eq!(cut.active.len(), 1);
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
    assert!(target.admitted);
    let wanted = target.keys.clone();
    // An unprepared main view may build its new minimal terrain cut, but
    // may never publish the completed proposal for the abandoned camera.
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

#[test]
fn undrawn_overview_tiles_keep_their_image_until_a_matching_source_edit_or_pressure() {
    use crate::memory::{self, BackingKind, Consumer, Memory};
    let mut f = fixture_grid(20, 3);
    let mut app = App::new();
    let (other, _) = memory::install(&mut app, Default::default());
    f.terrain = f.terrain.with_memory(
        app.world()
            .resource::<Memory>()
            .account(Consumer::Terrain, BackingKind::Dedicated),
    );
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() > 1);
    let root = f.terrain.rooms["yard"]
        .source
        .layout
        .overview_root()
        .unwrap();
    let key = *f.terrain.overview.rooms["yard"]
        .1
        .active
        .iter()
        .find(|k| k.tile.level == 0)
        .unwrap();
    let image = f.terrain.overview.rooms["yard"].1.assets[&key]
        .buffer
        .samples
        .id();
    let free = other.free();
    f.terrain.rooms.get_mut("yard").unwrap().eye = None;
    tick(&mut f);
    assert!(
        f.terrain.overview.rooms["yard"]
            .1
            .dormant
            .contains_key(&key)
    );
    assert!(f.terrain.overview.rooms["yard"].1.active.is_empty());
    assert_eq!(other.free(), free);
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(Vec2::ZERO);
    until(&mut f, true, |o| o.rooms["yard"].1.active.contains(&key));
    assert_eq!(
        f.terrain.overview.rooms["yard"].1.assets[&key]
            .buffer
            .samples
            .id(),
        image
    );
    f.terrain.rooms.get_mut("yard").unwrap().eye = None;
    tick(&mut f);
    f.terrain
        .overview
        .invalidate_dormant("yard", &[key.tile.coord].into(), root.level)
        .unwrap();
    assert!(
        !f.terrain.overview.rooms["yard"]
            .1
            .dormant
            .contains_key(&key)
    );
    assert!(
        f.terrain
            .overview
            .ledger
            .retired
            .iter()
            .any(|r| r.surface.samples == image)
    );
}

#[test]
fn main_placement_reveal_observes_the_near_cut_without_waiting_for_far_refinement_or_meshes() {
    use crate::memory::{self, BackingKind, Consumer, Memory};
    let mut f = fixture_grid(20, 6);
    let mut app = App::new();
    let (other, _) = memory::install(&mut app, Default::default());
    let capacity = other.free();
    f.terrain = f.terrain.with_memory(
        app.world()
            .resource::<Memory>()
            .account(Consumer::Terrain, BackingKind::Dedicated),
    );
    let root = f.terrain.rooms["yard"].root;
    f.terrain.rooms.get_mut("yard").unwrap().ready = false;
    // The aperture in this fixture is at the corner: this is its complete near core.
    for coord in [[0, 1], [1, 0], [1, 1]] {
        f.upload_at(coord, 0, true);
        f.poll();
    }
    until(&mut f, true, |o| o.rooms["yard"].1.active.len() == 1);
    assert!(f.terrain.initial_cover_available("yard", root));
    assert!(!f.terrain.initial_near_visible("yard", root));
    tick(&mut f);
    assert!(
        f.terrain.overview.rooms["yard"]
            .1
            .proposal
            .as_ref()
            .unwrap()
            .admitted
    );
    assert!(!f.terrain.initial_near_visible("yard", root));
    until(&mut f, true, |o| {
        let cut = &o.rooms["yard"].1;
        cut.driver == Some(([0, 0], Detail::Near)) && cut.proposal.is_none()
    });
    assert!(f.terrain.initial_near_visible("yard", root));
    assert!(f.terrain.revealed_coverage("yard", Vec3::ZERO).ready);
    assert!(!f.terrain.startup_coverage("yard", Vec3::ZERO).ready);
    let minimum = f.terrain.overview.rooms["yard"].1.active.clone();
    assert_eq!(
        minimum,
        super::super::cover::initial_cover(&f.terrain.rooms["yard"].source.layout, [0, 0])
            .into_iter()
            .collect()
    );
    assert!(minimum.len() < refined_keys(&f.terrain.rooms["yard"].source.layout, [0, 0]).len());
    f.terrain.rooms.get_mut("yard").unwrap().ready = true;
    tick(&mut f);
    assert!(f.terrain.initial_near_visible("yard", root));
    assert_eq!(f.terrain.overview.rooms["yard"].1.active, minimum);
    let p = f.terrain.overview.rooms["yard"]
        .1
        .proposal
        .as_ref()
        .unwrap();
    assert!(p.keys.len() > minimum.len());
    assert!(f.terrain.revealed_coverage("yard", Vec3::ZERO).ready);
    assert!(!f.terrain.startup_coverage("yard", Vec3::ZERO).ready);
    until(&mut f, true, |o| {
        let cut = &o.rooms["yard"].1;
        cut.driver == Some(([0, 0], Detail::Refined)) && cut.proposal.is_none()
    });
    assert!(f.terrain.startup_coverage("yard", Vec3::ZERO).ready);
    other.set_coverage_need(Some(capacity));
    assert!(f.terrain.overview.samples.pressured());
    tick(&mut f);
    assert!(f.terrain.initial_near_visible("yard", root));
    until(&mut f, true, |o| o.rooms["yard"].1.active == minimum);
    assert!(f.terrain.revealed_coverage("yard", Vec3::ZERO).ready);
    assert!(!f.terrain.startup_coverage("yard", Vec3::ZERO).ready);
}
