use super::*;
use mundus_world::{Bounds, TerrainLayout};

fn test_buffer(
    meshes: &mut Assets<Mesh>,
    cache: &mut PatchMeshes,
    images: &mut Assets<Image>,
    materials: &mut Assets<SurfaceMaterial>,
) -> Buffer {
    let vertices = [[0., 0., 0.], [0., 0., 1.], [1., 0., 0.]].map(|position| streamed::Sample {
        position,
        normal: [0., 1., 0.],
        albedo: [0.5; 3],
        far_cover: [0.; 4],
    });
    PageAssets {
        meshes,
        cache,
        images,
        materials,
    }
    .surface(streamed::Page::new(vertices, vec![0, 1, 2]).unwrap())
}

pub(super) struct Fixture {
    pub(super) terrain: TerrainStream,
    pub(super) rooms: Stream,
    pub(super) meshes: Assets<Mesh>,
    pub(super) materials: Assets<SurfaceMaterial>,
    pub(super) cache: PatchMeshes,
    pub(super) images: Assets<Image>,
    pub(super) world: World,
}
impl Fixture {
    fn covered() -> Self {
        let mut f = Self::new(1, false);
        f.upload(0, 0, true);
        f.poll();
        f
    }

    fn new(columns: u32, editor: bool) -> Self {
        Self::grid(columns, 1, editor)
    }

    pub(super) fn grid(columns: u32, rows: u32, editor: bool) -> Self {
        let vfs = Arc::new(Vfs::new(vec![]));
        let mut terrain = TerrainStream::new(
            vfs.clone(),
            Budgets::default(),
            Budgets::default(),
            crate::config::DEFAULT_TERRAIN_DETAIL_RADIUS_METERS,
            Duration::ZERO,
            None,
        )
        .unwrap();
        terrain.device_limit = 1 << 24;
        let mut world = World::new();
        let root = world.spawn_empty().id();
        let source = Arc::new(PageSource::new(
            TerrainLayout {
                origin: [0.; 2],
                spacing: 1.,
                dimensions: [columns, rows].map(|n| n * TerrainLayout::PAGE_CELLS + 1),
            },
            if editor {
                PageData::Editor
            } else {
                PageData::Cooked
            },
            vec![],
            Bounds {
                min: [-1024.; 3],
                max: [1024.; 3],
            },
        ));
        let mut rooms = Stream::new(vfs, Duration::ZERO);
        rooms.register_test_terrain("yard", root, source.clone());
        terrain.rooms.insert(
            "yard".into(),
            Room {
                live: default(),
                near_changed: true,
                root,
                revision: 0,
                source,
                appearance: None,
                eye: Some(Vec2::ZERO),
                direct_overview_step: None,
                main: true,
                allowed: true,
                failed: false,
                ready: true,
                edits: default(),
                bootstrap: editor.then(Bootstrap::default),
                pages: default(),
                failed_coarse: default(),
                target: None,
                cores: Cores {
                    first: Some([0, 0]),
                    second: None,
                },
                detail_visible: true,
            },
        );
        Self {
            terrain,
            rooms,
            meshes: default(),
            materials: default(),
            cache: default(),
            images: default(),
            world,
        }
    }

    // Drive the same completion stages as observe_gpu using deterministic render
    // outcomes. The CLI evidence route exercises the real allocator and device.
    pub(super) fn upload(&mut self, x: u32, edit_epoch: u64, ready: bool) {
        self.upload_at([x, 0], edit_epoch, ready);
    }

    fn upload_at(&mut self, coord: [u32; 2], edit_epoch: u64, ready: bool) {
        let room = &self.terrain.rooms["yard"];
        let cost = room.source.coarse_cost(coord);
        self.terrain.reserved += cost.gpu;
        assert!(self.terrain.reserved <= self.terrain.budgets.gpu_bytes);
        assert!(self.terrain.job.is_none());
        let request = Request {
            digest: None,
            space: "yard".into(),
            root: room.root,
            revision: room.revision,
            generation: 1,
            edit_epoch,
            coord,
            lod: TerrainLod::Coarse,
            view: "main",
            cost,
        };
        self.terrain.job = Some(Job {
            request,
            stale: false,
            directional: false,
            stage: Stage::Uploading {
                buffers: Uploaded {
                    surface: test_buffer(
                        &mut self.meshes,
                        &mut self.cache,
                        &mut self.images,
                        &mut self.materials,
                    ),
                    grass: None,
                    counts: default(),
                },
                ready,
            },
        });
    }

    // Keep real admission/eviction and substitute a deterministic successful worker and upload.
    fn service_coarse(&mut self) -> bool {
        IoTaskPool::get_or_init(|| bevy::tasks::TaskPoolBuilder::new().num_threads(1).build());
        self.terrain
            .schedule(
                &mut test_residency_budget(),
                &mut self.rooms,
                &mut self.world.commands(),
                None,
            )
            .unwrap();
        if let Some(job) = &mut self.terrain.job {
            assert_eq!(job.request.lod, TerrainLod::Coarse);
            job.stage = Stage::Uploading {
                buffers: Uploaded {
                    surface: test_buffer(
                        &mut self.meshes,
                        &mut self.cache,
                        &mut self.images,
                        &mut self.materials,
                    ),
                    grass: None,
                    counts: default(),
                },
                ready: true,
            };
            self.poll();
            return true;
        }
        if self.terrain.retired.is_empty() {
            return false;
        }
        self.release();
        true
    }

    fn schedule(&mut self) {
        IoTaskPool::get_or_init(|| bevy::tasks::TaskPoolBuilder::new().num_threads(1).build());
        self.terrain
            .schedule(
                &mut test_residency_budget(),
                &mut self.rooms,
                &mut self.world.commands(),
                None,
            )
            .unwrap();
    }

    fn reconcile(&mut self, budget: &mut FrameBudget<impl FnMut() -> Instant>) {
        self.terrain
            .withdraw_editor_terrain(budget, &mut self.rooms, &mut self.world.commands())
            .unwrap();
        self.terrain.residency_scan.requested = true;
        self.terrain
            .reconcile(budget, &mut self.rooms, &mut self.world.commands())
            .unwrap();
    }

    fn ready_coarse_uploads(&mut self) {
        for job in &mut self.terrain.coarse_jobs {
            job.stage = Stage::Uploading {
                buffers: Uploaded {
                    surface: test_buffer(
                        &mut self.meshes,
                        &mut self.cache,
                        &mut self.images,
                        &mut self.materials,
                    ),
                    grass: None,
                    counts: default(),
                },
                ready: true,
            };
        }
    }

    fn confirm(&mut self) {
        let Stage::Uploading { ready, .. } = &mut self.terrain.job.as_mut().unwrap().stage else {
            unreachable!()
        };
        *ready = true;
        self.poll();
    }

    fn release(&mut self) {
        for retired in self.terrain.retired.drain(..) {
            self.terrain.reserved -= retired.request.cost.gpu;
        }
    }
    pub(super) fn poll(&mut self) {
        self.terrain
            .poll(
                &mut self.rooms,
                &mut PageAssets {
                    meshes: &mut self.meshes,
                    cache: &mut self.cache,
                    images: &mut self.images,
                    materials: &mut self.materials,
                },
                &mut self.world.commands(),
            )
            .unwrap();
    }
}

fn test_residency_budget() -> FrameBudget<fn() -> Instant> {
    FrameBudget::new(Duration::MAX, Instant::now)
}

fn timed_residency_budget(unit: Duration) -> FrameBudget<impl FnMut() -> Instant> {
    let mut stamp = Instant::now();
    FrameBudget::new(Duration::from_micros(1_000), move || {
        let now = stamp;
        stamp += unit;
        now
    })
}

fn cache_fixture() -> Fixture {
    let mut f = Fixture::grid(64, 64, false);
    f.terrain = f.terrain.with_retained_coarse_bytes(1 << 20);
    f
}

fn evict_confirmed(f: &mut Fixture, coord: Cell, generation: u64) {
    f.upload_at(coord, 0, true);
    f.terrain.job.as_mut().unwrap().request.generation = generation;
    f.poll();
    let i = f.terrain.rooms["yard"].source.index(coord).unwrap();
    f.terrain
        .evict_page("yard", i, &mut f.rooms, &mut f.world.commands(), true)
        .unwrap();
}

#[test]
fn retained_coarse_rebinds_the_original_confirmed_allocation_in_both_schedules() {
    for (early, parallel) in [(false, false), (false, true), (true, true)] {
        let mut f = cache_fixture();
        if parallel {
            f.terrain = f.terrain.with_coarse_jobs(4);
        }
        let c = [0, 0];
        f.upload_at(c, 0, true);
        f.terrain.job.as_mut().unwrap().request.generation = 28;
        f.poll();
        let old = &f.terrain.rooms["yard"].page(c).unwrap().coarse;
        let weak = Arc::downgrade(&old.buffers.surface.geometry);
        let material = old.buffers.surface.material.id();
        let charge = f.terrain.reserved;
        f.terrain
            .evict_page("yard", 0, &mut f.rooms, &mut f.world.commands(), true)
            .unwrap();
        assert_eq!(f.terrain.retained_coarse.bytes, charge);
        assert_eq!(f.rooms.terrain_draw_count("yard"), 0);
        assert!(f.terrain.rooms["yard"].page(c).is_none());
        assert!(f.terrain.retired.is_empty());
        let mut budget = timed_residency_budget(Duration::from_micros(1100));
        if early {
            f.terrain
                .publish_motion_core(
                    "yard",
                    c,
                    &mut f.rooms,
                    &mut f.world.commands(),
                    &mut budget,
                )
                .unwrap();
        } else {
            IoTaskPool::get_or_init(|| bevy::tasks::TaskPoolBuilder::new().num_threads(1).build());
            f.terrain
                .schedule(&mut budget, &mut f.rooms, &mut f.world.commands(), None)
                .unwrap();
        }
        let restored = &f.terrain.rooms["yard"].page(c).unwrap().coarse;
        assert_eq!(restored.request.generation, 28);
        assert_eq!(restored.buffers.surface.material.id(), material);
        assert!(Arc::ptr_eq(
            &weak.upgrade().unwrap(),
            &restored.buffers.surface.geometry
        ));
        assert_eq!(budget.completed, 1);
        assert_eq!(f.terrain.retained_coarse.bytes, 0);
        assert_eq!(f.rooms.terrain_draw_count("yard"), 1);
        assert!(f.terrain.reserved >= charge);
        assert!(
            f.terrain
                .job
                .iter()
                .chain(&f.terrain.coarse_jobs)
                .all(|j| j.request.coord != c)
        );
    }
}

#[test]
fn retained_coarse_pressure_protects_core_and_waits_for_gpu_release() {
    let mut f = cache_fixture();
    evict_confirmed(&mut f, [1, 0], 1);
    evict_confirmed(&mut f, [2, 0], 2);
    let charge = f.terrain.reserved;
    let page_cost = f.terrain.rooms["yard"].source.coarse_cost([2, 0]).gpu;
    f.terrain.budgets.gpu_bytes = charge;
    f.terrain
        .reclaim_idle_for(page_cost, &mut test_residency_budget())
        .unwrap();
    assert_eq!(f.terrain.retired.len(), 1);
    assert_eq!(f.terrain.retired[0].request.generation, 2);
    assert!(f.terrain.cache_hit(&f.terrain.rooms["yard"], [1, 0]));
    assert_eq!(f.terrain.reserved, charge);
    assert_eq!(f.terrain.retained_coarse.bytes, charge - page_cost);
    f.release();
    assert_eq!(f.terrain.reserved, charge - page_cost);
}

#[test]
fn retained_coarse_large_page_cannot_retire_several_thin_pages_in_one_work_unit() {
    let mut f = cache_fixture();
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    let mut layout = room.source.layout;
    layout.dimensions[1] -= TerrainLayout::PAGE_CELLS - 1;
    room.source = Arc::new(PageSource::new(
        layout,
        PageData::Cooked,
        vec![],
        room.source.bounds,
    ));
    f.rooms
        .register_test_terrain("yard", room.root, room.source.clone());
    room.eye = Some(Vec2::new(32. * 16., 62. * 16.));
    room.cores = Cores::default();
    let full = room.source.coarse_cost([32, 62]).gpu;
    let thin = room.source.coarse_cost([32, 63]).gpu;
    assert!(2 * thin <= full);
    f.terrain.retained_coarse.limit = full;
    evict_confirmed(&mut f, [31, 63], 21);
    evict_confirmed(&mut f, [32, 63], 22);
    evict_confirmed(&mut f, [32, 62], 23);
    assert_eq!(f.terrain.retained_coarse.bytes, 2 * thin);
    assert_eq!(f.terrain.retired.len(), 1);
    assert_eq!(f.terrain.retired[0].request.generation, 23);
}

#[test]
fn retained_coarse_cap_and_invalid_owner_never_publish_stale_coverage() {
    for invalid in ["revision", "source", "root", "renewed", "dirty", "edit"] {
        let mut f = cache_fixture();
        let coord = [0, 0];
        evict_confirmed(&mut f, coord, 41);
        let charge = f.terrain.reserved;
        f.terrain.retained_coarse.limit = charge;
        evict_confirmed(&mut f, [1, 0], 42);
        assert_eq!(f.terrain.retained_coarse.bytes, charge);
        assert_eq!(f.terrain.retired[0].request.generation, 42); // cap cannot evict the protected first page
        let room = f.terrain.rooms.get_mut("yard").unwrap();
        match invalid {
            "revision" => room.revision += 1,
            "source" => {
                room.source = Fixture::grid(64, 64, false).terrain.rooms["yard"]
                    .source
                    .clone()
            }
            "root" => room.root = f.world.spawn_empty().id(),
            "renewed" => f.rooms.register_test_terrain(
                "yard",
                f.world.spawn_empty().id(),
                room.source.clone(),
            ),
            "dirty" => {
                f.rooms
                    .terrain_changes
                    .insert("yard".into(), Default::default());
            }
            _ => {
                f.terrain.changed("yard", 1, [coord].into()).unwrap();
            }
        }
        assert!(
            !f.terrain
                .retained_coarse
                .current(&f.terrain.rooms, &f.rooms)
        );
        f.terrain
            .publish_motion_core(
                "yard",
                coord,
                &mut f.rooms,
                &mut f.world.commands(),
                &mut test_residency_budget(),
            )
            .unwrap();
        assert!(f.terrain.rooms["yard"].page(coord).is_none());
        f.terrain.retained_coarse.flushing = true;
        f.terrain
            .drain_idle_coarse(charge, &mut test_residency_budget())
            .unwrap();
        assert_eq!(f.terrain.retained_coarse.bytes, 0);
        assert_eq!(f.terrain.reserved, charge * 2);
        assert_eq!(f.terrain.retired.len(), 2);
    }
}

#[test]
fn retained_coarse_excludes_editor_and_is_off_by_default() {
    for editor in [false, true] {
        let mut f = Fixture::grid(64, 64, editor);
        if editor {
            // A local editor room has no whole-room bootstrap (see sync_rooms).
            f.terrain.rooms.get_mut("yard").unwrap().bootstrap = None;
            f.terrain = f.terrain.with_retained_coarse_bytes(u64::MAX);
        }
        assert!(f.terrain.retained_coarse.limit <= f.terrain.budgets.gpu_bytes);
        evict_confirmed(&mut f, [0, 0], 1);
        assert_eq!(f.terrain.retained_coarse.bytes, 0);
        assert_eq!(f.terrain.retired.len(), 1);
    }
}

#[test]
fn residency_scan_resumes_after_a_protected_prefix_and_keeps_retirements_charged() {
    let mut f = Fixture::grid(16, 16, false);
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.eye = Some(Vec2::new(33., 1.));
    room.cores.first = Some([2, 0]);
    for x in 0..=4 {
        f.upload(x, 0, true);
        f.poll();
    }
    assert_eq!(f.terrain.counts("yard").0, 5);
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.eye = Some(Vec2::splat(1.));
    room.cores.first = Some([0, 0]);
    let initial_charge = f.terrain.reserved;

    // One work unit can overrun, even when the candidate scan visits a protected page.
    for expected_index in 0..=2 {
        let mut budget = timed_residency_budget(Duration::from_micros(1_100));
        f.reconcile(&mut budget);
        assert_eq!(
            f.terrain.residency_scan.after.as_ref().unwrap().1,
            expected_index
        );
        assert_eq!(budget.completed, 1);
        assert!(f.terrain.retired.is_empty());
    }
    let mut budget = timed_residency_budget(Duration::from_micros(350));
    f.reconcile(&mut budget);
    assert_eq!(budget.completed, 3);
    assert_eq!(budget.spent, Duration::from_micros(1_050));
    assert_eq!(f.terrain.counts("yard").0, 3);
    assert_eq!(f.terrain.retired.len(), 2);
    assert_eq!(f.terrain.reserved, initial_charge);
    assert!(f.terrain.level("yard", [0, 0]).is_some());
    f.release();
    assert!(f.terrain.reserved < initial_charge);
}

#[test]
fn coarse_recovery_gets_the_shared_time_before_optional_retirement() {
    let mut f = Fixture::grid(16, 16, false);
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.eye = Some(Vec2::new(33., 1.));
    room.cores.first = Some([2, 0]);
    for x in 0..=4 {
        f.upload(x, 0, true);
        f.poll();
    }
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.eye = Some(Vec2::splat(1.));
    room.cores.first = Some([0, 0]);
    f.terrain.budgets.gpu_bytes = f.terrain.reserved;
    f.terrain.residency_scan.requested = true;
    f.terrain.coarse_recovery = Some(CoarseRecovery {
        after: Some(("yard".into(), 2)),
        spare_coarse: true,
        revisit: false,
    });

    let mut budget = timed_residency_budget(Duration::from_micros(1_100));
    f.terrain
        .schedule(&mut budget, &mut f.rooms, &mut f.world.commands(), None)
        .unwrap();
    f.terrain
        .reconcile(&mut budget, &mut f.rooms, &mut f.world.commands())
        .unwrap();
    assert_eq!(budget.completed, 1);
    assert_eq!(f.terrain.retired.len(), 1);
    assert!(f.terrain.residency_scan.after.is_none());
    assert!(f.terrain.job.is_none());
    assert_eq!(f.terrain.reserved, f.terrain.budgets.gpu_bytes);
    assert!(f.terrain.level("yard", [0, 0]).is_some());
    assert!(f.terrain.level("yard", [3, 0]).is_none());
    assert!(f.terrain.level("yard", [4, 0]).is_some());
}

#[test]
fn edit_pressure_batches_only_reclaimable_fine_and_keeps_old_coarse_until_ack() {
    fn fixture() -> Fixture {
        let mut f = Fixture::new(2, true);
        for x in 0..2 {
            f.upload(x, 0, true);
            f.poll();
        }
        for x in 0..2 {
            let coarse = &f.terrain.rooms["yard"].page([x, 0]).unwrap().coarse.request;
            let allocation = Allocation {
                request: Request {
                    lod: TerrainLod::Fine,
                    ..coarse.clone()
                },
                buffers: Uploaded {
                    surface: test_buffer(
                        &mut f.meshes,
                        &mut f.cache,
                        &mut f.images,
                        &mut f.materials,
                    ),
                    grass: None,
                    counts: default(),
                },
            };
            f.terrain.reserved += allocation.request.cost.gpu;
            f.terrain
                .attach(allocation, &mut f.rooms, &mut f.world.commands())
                .unwrap();
        }
        f.terrain.budgets.gpu_bytes = f.terrain.reserved;
        f.terrain
            .changed("yard", 1, [[0, 0], [1, 0]].into())
            .unwrap();
        f
    }

    for (unit, retired) in [(350, 2), (1_100, 1)] {
        let mut f = fixture();
        let old = [0, 1].map(|x| f.terrain.coarse_binding("yard", [x, 0]));
        let charged = f.terrain.reserved;
        let mut budget = timed_residency_budget(Duration::from_micros(unit));
        f.terrain
            .schedule(&mut budget, &mut f.rooms, &mut f.world.commands(), None)
            .unwrap();
        assert_eq!(budget.completed, retired);
        assert_eq!(f.terrain.retired.len(), retired);
        assert_eq!(f.terrain.reserved, charged);
        assert!(f.terrain.job.is_none());

        if retired == 1 {
            f.terrain
                .schedule(
                    &mut timed_residency_budget(Duration::from_micros(unit)),
                    &mut f.rooms,
                    &mut f.world.commands(),
                    None,
                )
                .unwrap();
            assert_eq!(f.terrain.retired.len(), 2);
        }
        assert_eq!(
            [0, 1].map(|x| f.terrain.coarse_binding("yard", [x, 0])),
            old
        );
        assert!(f.terrain.job.is_none());
        f.release();
        assert!(f.terrain.reserved < charged);
    }
}

#[test]
fn directional_batches_warm_only_the_adjacent_core_and_discard_on_reverse() {
    let mut f = Fixture::grid(64, 64, false);
    f.terrain.coarse_job_limit = 4;
    let eye = Vec3::splat(49.);
    let source = f.terrain.rooms["yard"].source.clone();
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(eye.xz());
    f.terrain.admit_views("yard").unwrap();
    for coord in source.window([3, 3], 1) {
        f.upload_at(coord, 0, true);
        f.poll();
    }
    f.terrain
        .request_steps(("yard", eye + Vec3::X), None, Some(Vec2::X));
    f.terrain.begin_update();
    f.schedule();
    let coords = |terrain: &TerrainStream| {
        terrain
            .coarse_jobs
            .iter()
            .map(|j| j.request.coord)
            .collect::<Vec<_>>()
    };
    assert_eq!(coords(&f.terrain), vec![[5, 2], [5, 3], [5, 4]]);
    assert!(f.terrain.coarse_jobs.iter().all(|job| job.directional));
    assert_eq!(
        f.terrain.flight_coverage("yard", Vec3::new(65., 49., 49.)),
        Some((9, 6))
    );

    f.terrain
        .request_steps(("yard", eye - Vec3::X), None, Some(Vec2::NEG_X));
    f.terrain.begin_update();
    f.ready_coarse_uploads();
    f.poll();
    assert_eq!(f.terrain.counts("yard"), (9, 0));
    assert_eq!(f.terrain.retired.len(), 3);
    let reserved = f.terrain.reserved;
    f.release();
    assert!(f.terrain.reserved < reserved);
    f.schedule();
    assert_eq!(coords(&f.terrain), vec![[1, 2], [1, 3], [1, 4]]);
}

#[test]
fn in_flight_prefetch_is_promoted_only_by_real_step_coverage() {
    let mut f = Fixture::grid(64, 64, false);
    f.terrain.coarse_job_limit = 4;
    let eye = Vec3::splat(49.);
    let desired = Vec3::new(65., 49., 49.);
    let source = f.terrain.rooms["yard"].source.clone();
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(eye.xz());
    f.terrain.admit_views("yard").unwrap();
    for coord in source.window([3, 3], 1) {
        f.upload_at(coord, 0, true);
        f.poll();
    }
    f.terrain
        .request_steps(("yard", eye + Vec3::X), None, Some(Vec2::X));
    f.terrain.begin_update();
    f.schedule();
    f.ready_coarse_uploads();
    for job in f.terrain.coarse_jobs.iter_mut().skip(1) {
        let Stage::Uploading { ready, .. } = &mut job.stage else {
            unreachable!()
        };
        *ready = false;
    }
    f.poll();
    assert_eq!(f.terrain.flight_coverage("yard", desired), Some((9, 7)));
    // A real step needs the outstanding jobs even without a directional hint.
    f.terrain.request_steps(("yard", desired), None, None);
    f.terrain.begin_update();
    f.terrain.admit_views("yard").unwrap();
    f.schedule();
    assert_eq!(f.terrain.coarse_jobs.len(), 2);
    f.ready_coarse_uploads();
    f.poll();
    assert_eq!(f.terrain.flight_coverage("yard", desired), Some((9, 9)));
    assert!(f.terrain.retired.is_empty());
}

#[test]
fn mandatory_coarse_precedes_prefetch_and_mapped_portals_supply_no_heading() {
    let mut f = Fixture::grid(64, 64, false);
    f.terrain.coarse_job_limit = 4;
    let eye = Vec3::splat(49.);
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.eye = Some(eye.xz());
    f.terrain.admit_views("yard").unwrap();
    f.terrain
        .request_steps(("yard", eye + Vec3::X), None, Some(Vec2::X));
    f.terrain.begin_update();
    f.schedule();
    assert_eq!(f.terrain.coarse_jobs.len(), 4);
    assert!(f.terrain.coarse_jobs.iter().all(|job| !job.directional));
    f.terrain.request_steps(
        ("yard", eye + Vec3::X),
        Some(("portal-exit", Vec3::splat(99.))),
        Some(Vec2::X),
    );
    assert!(f.terrain.prefetch_heading.is_none());
}

#[test]
fn stationary_update_expires_the_direction_without_changing_mandatory_coverage() {
    let mut f = Fixture::grid(64, 64, false);
    f.terrain.coarse_job_limit = 4;
    let eye = Vec3::splat(49.);
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(eye.xz());
    f.terrain
        .request_steps(("yard", eye + Vec3::X), None, Some(Vec2::X));
    assert!(f.terrain.prefetch_heading.is_some());
    f.terrain.begin_update();
    assert!(f.terrain.prefetch_heading.is_some());
    f.terrain.begin_update();
    assert!(f.terrain.prefetch_heading.is_none());
    f.terrain
        .request_steps(("yard", eye), None, Some(Vec2::ZERO));
    assert!(f.terrain.prefetch_heading.is_none());
}

#[test]
fn parallel_coarse_keeps_mandatory_coverage_ahead_of_optional_fine() {
    let mut f = Fixture::grid(64, 64, false);
    f.terrain.coarse_job_limit = 4;
    let eye = Vec3::splat(49.);
    let target = Vec3::new(65., 49., 49.);
    let source = f.terrain.rooms["yard"].source.clone();
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(eye.xz());
    for coord in source.window([3, 3], 1) {
        f.upload_at(coord, 0, true);
        f.poll();
    }
    // A previously allowed fine upload cannot hold the mandatory coarse slots.
    f.upload_at([3, 3], 0, false);
    f.terrain.job.as_mut().unwrap().request.lod = TerrainLod::Fine;
    f.terrain.request_steps(("yard", target), None, None);
    f.terrain.admit_views("yard").unwrap();
    f.schedule();
    f.schedule();
    assert_eq!(
        f.terrain
            .coarse_jobs
            .iter()
            .map(|job| job.request.coord)
            .collect::<Vec<_>>(),
        vec![[5, 2], [5, 3], [5, 4]]
    );
    assert_eq!(f.terrain.flight_coverage("yard", eye), Some((9, 9)));
    assert_eq!(f.terrain.flight_coverage("yard", target), Some((9, 6)));
    f.ready_coarse_uploads();
    f.poll();
    assert!(f.terrain.job.is_some());
    assert!(f.terrain.coarse_jobs.is_empty());
    assert_eq!(f.terrain.flight_coverage("yard", target), Some((9, 9)));
}

#[test]
fn parallel_coarse_bounds_the_whole_batch_and_retires_stale_uploads() {
    for (read_pages, gpu_pages, expected) in [(16, 16, 4), (2, 16, 2), (16, 3, 3)] {
        let mut f = Fixture::grid(64, 64, false);
        f.terrain.coarse_job_limit = 4;
        let room = f.terrain.rooms.get_mut("yard").unwrap();
        room.eye = Some(Vec2::splat(49.));
        room.cores.first = Some([3, 3]);
        let cost = room.source.coarse_cost([2, 2]);
        f.terrain.budgets = Budgets {
            read_bytes: read_pages * cost.read,
            gpu_bytes: gpu_pages * cost.gpu,
        };
        f.schedule();
        f.schedule();
        assert_eq!(f.terrain.coarse_jobs.len(), expected);
        assert_eq!(
            f.terrain
                .coarse_jobs
                .iter()
                .map(|j| j.request.coord)
                .collect::<BTreeSet<_>>()
                .len(),
            expected
        );
        assert!(f.terrain.job.is_none());
        assert_eq!(f.terrain.reserved, expected as u64 * cost.gpu);
        assert_eq!(f.terrain.counts("yard"), (0, 0));
        f.terrain.rooms.get_mut("yard").unwrap().revision += 1;
        f.ready_coarse_uploads();
        f.poll();
        assert_eq!(f.terrain.counts("yard"), (0, 0));
        assert!(f.terrain.coarse_jobs.is_empty());
        assert_eq!(f.terrain.retired.len(), expected);
        assert_eq!(f.terrain.reserved, expected as u64 * cost.gpu);
        f.release();
        assert_eq!(f.terrain.reserved, 0);
    }
}

#[test]
fn one_page_read_budget_makes_progress_with_four_coarse_slots() {
    let mut f = Fixture::grid(64, 64, false);
    f.terrain.coarse_job_limit = 4;
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.eye = Some(Vec2::splat(49.));
    room.cores.first = Some([3, 3]);
    f.terrain.budgets.read_bytes = room.source.coarse_cost([3, 3]).read;
    for attached in 1..=9 {
        f.schedule();
        assert_eq!(f.terrain.coarse_jobs.len(), 1);
        f.ready_coarse_uploads();
        f.poll();
        assert_eq!(f.terrain.counts("yard").0, attached);
    }
    assert_eq!(
        f.terrain.flight_coverage("yard", Vec3::splat(49.)),
        Some((9, 9))
    );
}

#[test]
fn serial_prefetch_counts_against_the_parallel_coarse_limit() {
    let mut f = Fixture::grid(64, 64, false);
    f.terrain.coarse_job_limit = 4;
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.eye = Some(Vec2::splat(49.));
    room.cores.first = Some([3, 3]);
    f.upload_at([1, 1], 0, false);
    f.schedule();
    assert_eq!(f.terrain.coarse_jobs.len(), 3);
    let job = f.terrain.job.as_ref().unwrap();
    assert_eq!(job.request.coord, [1, 1]);
    assert_eq!(job.request.lod, TerrainLod::Coarse);
}

#[test]
fn parallel_setting_keeps_nonlocal_and_editor_jobs_serial() {
    for mut f in [Fixture::new(3, false), Fixture::grid(64, 64, true)] {
        f.terrain.coarse_job_limit = 4;
        f.schedule();
        f.schedule();
        assert!(f.terrain.job.is_some());
        assert!(f.terrain.coarse_jobs.is_empty());
    }
}

#[test]
fn read_or_gpu_pressure_holds_the_confirmed_coarse_handle_without_a_job() {
    for constrain_read in [true, false] {
        let mut f = Fixture::covered();
        let draw = &f.terrain.rooms["yard"].pages[&0];
        let coarse = f.terrain.binding("yard", [0, 0]);
        let pinned = draw.coarse.request.cost.gpu;
        let fine_cost = f.terrain.rooms["yard"].source.fine_cost([0, 0]);
        if constrain_read {
            f.terrain.budgets.read_bytes = fine_cost.read - 1;
        } else {
            f.terrain.budgets.gpu_bytes = pinned + fine_cost.gpu - 1;
        }
        f.terrain
            .schedule(
                &mut test_residency_budget(),
                &mut f.rooms,
                &mut f.world.commands(),
                None,
            )
            .unwrap();
        assert!(f.terrain.held_page("yard", [0, 0]));
        assert!(f.terrain.settled());
        assert_eq!(f.terrain.binding("yard", [0, 0]), coarse);
        assert_eq!(f.terrain.reserved, pinned);
        assert_eq!(f.terrain.counts("yard"), (1, 0));
    }
}

#[test]
fn terrain_spawn_capture_waits_for_the_visible_gpu_confirmed_fine_page() {
    let mut f = Fixture::covered();
    let eye = Vec3::ZERO;
    assert!(f.terrain.startup_coverage("yard", eye).ready);
    assert!(f.terrain.settled());
    assert!(!f.terrain.spawn_capture_ready("missing", eye));
    assert!(!f.terrain.spawn_capture_ready("yard", eye));

    let room = &f.terrain.rooms["yard"];
    let request = Request {
        generation: 2,
        lod: TerrainLod::Fine,
        cost: room.source.fine_cost([0, 0]),
        ..room.pages[&0].coarse.request.clone()
    };
    f.terrain.reserved += request.cost.gpu;
    f.terrain.job = Some(Job {
        request,
        stale: false,
        directional: false,
        stage: Stage::Uploading {
            buffers: Uploaded {
                surface: test_buffer(&mut f.meshes, &mut f.cache, &mut f.images, &mut f.materials),
                grass: None,
                counts: default(),
            },
            ready: false,
        },
    });
    f.poll();
    assert!(!f.terrain.spawn_capture_ready("yard", eye));
    f.confirm();
    assert!(f.terrain.spawn_capture_ready("yard", eye));

    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.pages.get_mut(&0).unwrap().visible = false;
    assert!(!f.terrain.spawn_capture_ready("yard", eye));
}

#[test]
fn canceled_upload_stays_stale_if_the_eye_returns_before_gpu_confirmation() {
    let mut f = Fixture::covered();
    let draw = &f.terrain.rooms["yard"].pages[&0];
    let coarse = f.terrain.binding("yard", [0, 0]);
    let request = Request {
        generation: 2,
        lod: TerrainLod::Fine,
        cost: f.terrain.rooms["yard"].source.fine_cost([0, 0]),
        ..draw.coarse.request.clone()
    };
    let pinned = f.terrain.reserved;
    f.terrain.reserved += request.cost.gpu;
    f.terrain.job = Some(Job {
        request,
        stale: false,
        directional: false,
        stage: Stage::Uploading {
            buffers: Uploaded {
                surface: test_buffer(&mut f.meshes, &mut f.cache, &mut f.images, &mut f.materials),
                grass: None,
                counts: default(),
            },
            ready: false,
        },
    });
    f.terrain.rooms.get_mut("yard").unwrap().eye = None;
    f.poll();
    assert!(f.terrain.job.as_ref().unwrap().stale);
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(Vec2::ZERO);
    let Stage::Uploading { ready, .. } = &mut f.terrain.job.as_mut().unwrap().stage else {
        unreachable!()
    };
    *ready = true;
    f.poll();
    assert_eq!(f.terrain.binding("yard", [0, 0]), coarse);
    assert!(f.terrain.job.is_none());
    assert_eq!(f.terrain.retired.len(), 1);
    assert_eq!(f.terrain.retired[0].request.generation, 2);
    assert_eq!(
        f.terrain.reserved,
        pinned + f.terrain.retired[0].request.cost.gpu
    );
}

#[test]
fn bootstrap_edit_releases_staged_and_inflight_pages_before_readmission_at_coarse_budget() {
    let mut f = Fixture::new(3, true);
    let budget = f.terrain.rooms["yard"].source.full_coarse_gpu as u64;
    f.terrain.budgets.gpu_bytes = budget;
    f.upload(0, 0, true);
    f.poll();
    f.upload(1, 0, false);
    f.terrain
        .changed("yard", 1, [[0, 0], [1, 0], [2, 0]].into())
        .unwrap();
    assert!(f.terrain.job.as_ref().unwrap().stale);
    f.confirm();
    assert_eq!(f.terrain.counts("yard"), (0, 0));
    assert_eq!(f.terrain.retired.len(), 2);
    assert_eq!(f.terrain.edit_status("yard").unwrap().discarded, 2);
    f.release();
    for i in 0..3 {
        assert_eq!(
            f.terrain.rooms["yard"].bootstrap.as_ref().unwrap().next(),
            i
        );
        assert_eq!(f.terrain.counts("yard"), (0, 0));
        f.upload(i as u32, 0, true);
        f.poll();
    }
    assert_eq!(f.terrain.edit_status("yard").unwrap().published, 1);
    assert_eq!(f.terrain.reservation(), (budget, budget));
    assert_eq!(f.terrain.counts("yard"), (3, 0));
}

fn editing_two_pages() -> Fixture {
    let mut f = Fixture::new(2, true);
    for i in 0..2 {
        f.upload(i, 0, true);
        f.poll();
    }
    f.terrain
        .changed("yard", 1, [[0, 0], [1, 0]].into())
        .unwrap();
    f.upload(0, 1, true);
    f.poll();
    f.upload(1, 1, false);
    f
}

#[test]
fn failing_last_group_upload_keeps_both_draws_and_releases_both_replacements() {
    let mut f = editing_two_pages();
    let old = [0, 1].map(|x| f.terrain.binding("yard", [x, 0]).unwrap());
    let job = f.terrain.job.take().unwrap();
    f.terrain
        .reject_upload(job, "invalid vertex allocation")
        .unwrap();
    assert_eq!(f.terrain.edit_status("yard").unwrap().phase, "failed");
    assert_eq!(f.terrain.edit_status("yard").unwrap().published, 0);
    assert_eq!(f.terrain.retired.len(), 2);
    assert_eq!(
        [0, 1].map(|x| f.terrain.binding("yard", [x, 0]).unwrap()),
        old
    );
    f.release();
    assert_eq!(
        f.terrain.reserved,
        f.terrain.rooms["yard"].source.full_coarse_gpu as u64
    );
    // A subsequent edit must retry the complete unpublished group.
    f.terrain.changed("yard", 2, [[0, 0]].into()).unwrap();
    assert!(f.terrain.rooms["yard"].edits.contains([1, 0]));
}

#[test]
fn suspended_editor_room_retries_as_one_unit_and_empty_bootstrap_costs_nothing() {
    let mut f = Fixture::new(2, true);
    for x in 0..2 {
        f.upload(x, 0, true);
        f.poll();
    }
    let charged = f.terrain.reserved;
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.allowed = false;
    room.main = false;
    f.terrain.needs_work = false;
    let mut spent = timed_residency_budget(Duration::from_micros(1_100));
    assert_eq!(spent.run(|| Some(())), Some(()));
    f.terrain
        .withdraw_editor_terrain(&mut spent, &mut f.rooms, &mut f.world.commands())
        .unwrap();
    assert_eq!(f.terrain.counts("yard").0, 2);
    assert!(f.terrain.retired.is_empty());
    assert!(f.terrain.needs_work);
    assert!(f.terrain.next_resident_page(None).is_none());

    let mut next = timed_residency_budget(Duration::from_micros(1_100));
    f.terrain
        .withdraw_editor_terrain(&mut next, &mut f.rooms, &mut f.world.commands())
        .unwrap();
    assert_eq!(next.completed, 1);
    assert_eq!(f.terrain.counts("yard").0, 0);
    assert_eq!(f.terrain.retired.len(), 2);
    assert_eq!(f.terrain.reserved, charged);

    let mut empty = timed_residency_budget(Duration::from_micros(1_100));
    f.terrain
        .withdraw_editor_terrain(&mut empty, &mut f.rooms, &mut f.world.commands())
        .unwrap();
    assert_eq!(empty.completed, 0);
    f.release();
    assert_eq!(f.terrain.reserved, 0);
}

#[test]
fn losing_admission_during_last_group_upload_cannot_revive_a_partial_seam() {
    let mut f = editing_two_pages();
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.allowed = false;
    room.main = false;
    f.reconcile(&mut test_residency_budget());
    f.poll();
    assert!(f.terrain.job.as_ref().unwrap().stale);
    f.terrain.rooms.get_mut("yard").unwrap().allowed = true;
    f.confirm();
    assert_eq!(f.terrain.counts("yard"), (0, 0));
    assert_eq!(f.terrain.edit_status("yard").unwrap().phase, "idle");
    f.release();
    assert_eq!(f.terrain.reserved, 0);
    for i in 0..2 {
        f.upload(i, 0, true);
        f.poll();
    }
    assert_eq!(f.terrain.counts("yard"), (2, 0));
    assert_eq!(f.terrain.edit_status("yard").unwrap().published, 1);
}

#[test]
fn replacement_requires_room_for_the_whole_group_even_if_one_page_fits() {
    let mut f = Fixture::new(2, true);
    for i in 0..2 {
        f.upload(i, 0, true);
        f.poll();
    }
    let old = [0, 1].map(|x| f.terrain.coarse_binding("yard", [x, 0]));
    let budget = f.terrain.reserved + f.terrain.reserved / 2;
    f.terrain.budgets.gpu_bytes = budget;
    f.rooms
        .terrain_changed("yard".into(), [[0, 0]].into(), vec![]);
    f.rooms
        .terrain_changed("yard".into(), [[1, 0]].into(), vec![]);
    let (epoch, dirty, _) = f.rooms.terrain_changes.remove("yard").unwrap();
    assert_eq!(epoch, 2);
    f.terrain.changed("yard", epoch, dirty).unwrap();
    f.terrain
        .schedule(
            &mut test_residency_budget(),
            &mut f.rooms,
            &mut f.world.commands(),
            None,
        )
        .unwrap();
    let status = f.terrain.edit_status("yard").unwrap();
    assert_eq!(
        (status.phase, status.epoch, status.in_flight),
        ("held", 2, false)
    );
    assert_eq!(
        [0, 1].map(|x| f.terrain.coarse_binding("yard", [x, 0])),
        old
    );
}

#[test]
fn late_coarse_cannot_fill_the_core_after_its_window_was_withdrawn() {
    let mut f = Fixture::grid(64, 64, false);
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.eye = Some(Vec2::splat(33.));
    f.upload_at([2, 2], 0, false);
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(Vec2::splat(128.));
    f.poll();
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(Vec2::splat(33.));
    f.confirm();
    assert_eq!(
        f.terrain.flight_coverage("yard", Vec3::splat(33.)),
        Some((9, 0))
    );
    assert_eq!(f.terrain.counts("yard"), (0, 0));
    assert_eq!(f.terrain.retired.len(), 1);
    assert!(f.terrain.reserved > 0);
    f.release();
    assert_eq!(f.terrain.reserved, 0);
}

#[test]
fn repeated_window_traversal_keeps_page_and_draw_records_bounded_at_the_window_budget() {
    let mut f = Fixture::grid(64, 64, false);
    let source = f.terrain.rooms["yard"].source.clone();
    let page_bytes = source.coarse_cost([0, 0]).gpu;
    assert_eq!(source.page_count(), 4096);
    assert_eq!(source.full_coarse_gpu, u128::from(4096 * page_bytes));
    f.terrain.budgets.gpu_bytes = 25 * page_bytes;
    // Hold the current 3x3 while the shifted window drops its trailing edge.
    for x in (2..12).chain((2..12).rev()).cycle().take(60) {
        let eye = Vec2::new(x as f32 * 16. + 1., 33.);
        f.terrain.rooms.get_mut("yard").unwrap().eye = Some(eye);
        f.terrain.admit_views("yard").unwrap();
        for _ in 0..26 {
            let before = f.terrain.counts("yard").0;
            f.reconcile(&mut test_residency_budget());
            let after = f.terrain.counts("yard").0;
            assert!(after <= before);
            if !f.terrain.retired.is_empty() {
                assert_eq!(f.terrain.reserved, 25 * page_bytes);
                assert!(f.terrain.rooms["yard"].covered());
                f.release();
            }
            let room = &f.terrain.rooms["yard"];
            let Some(coord) = room
                .next_coarse(false, u64::MAX)
                .or_else(|| room.next_coarse(true, u64::MAX))
            else {
                break;
            };
            f.upload_at(coord, 0, true);
            f.poll();
        }
        assert_eq!(f.terrain.counts("yard"), (25, 0));
        assert_eq!(f.rooms.terrain_draw_count("yard"), 25);
        assert_eq!(f.terrain.reservation(), (25 * page_bytes, 25 * page_bytes));
        f.world.flush();
    }
}

#[test]
fn movement_waits_for_the_diagonal_edge_core_and_keeps_rotation_when_held() {
    use crate::{
        SceneIndex,
        portal::{Motion, advance},
    };
    use bevy::ecs::system::RunSystemOnce;
    let mut f = Fixture::grid(64, 64, false);
    let proposed = Vec3::new(17., 1., 17.);
    let start = Vec3::splat(1.);
    assert_eq!(f.terrain.flight_coverage("yard", start), Some((4, 0)));
    let source = f.terrain.rooms["yard"].source.clone();
    for coord in source.window([1, 1], 1).filter(|&c| c != [2, 2]) {
        f.upload_at(coord, 0, true);
        f.poll();
    }
    f.upload_at([2, 2], 0, false);
    f.poll();
    let far = f
        .terrain
        .limit_step("yard", start, Vec3::new(1023., 1., 1023.));
    assert_eq!(source.center(far.xz()), [1, 1]);
    assert_eq!(source.center(Vec2::new(-1000., 9999.)), [0, 63]);
    assert_eq!(f.terrain.flight_coverage("yard", start), Some((4, 4)));
    assert_eq!(f.terrain.flight_coverage("yard", proposed), Some((9, 8)));
    f.rooms.mark_test_view_ready("yard");
    f.world.insert_resource(Pilot {
        space: "yard".into(),
        pose: crate::pose(Transform::from_translation(start)),
        open: true,
        crossings: 0,
        blocked: 0,
    });
    let index = mundus_world::WorldIndex::from_bytes(include_bytes!(
        "../../../../data/portal-lab/world/portal-lab/index.json"
    ))
    .unwrap();
    f.world.insert_resource(SceneIndex::new(Arc::new(index)));
    let target = Transform::from_translation(proposed).with_rotation(Quat::from_rotation_y(0.7));
    f.world.insert_resource(Motion(Some(target)));
    f.world.insert_resource(f.rooms);
    f.world.insert_resource(f.terrain);
    f.world.run_system_once(advance).unwrap();
    let held = &f.world.resource::<Pilot>().pose;
    assert_eq!(held.translation, start.to_array());
    assert_eq!(held.rotation, target.rotation.to_array());
    f.terrain = f.world.remove_resource::<TerrainStream>().unwrap();
    f.rooms = f.world.remove_resource::<Stream>().unwrap();
    let Stage::Uploading { ready, .. } = &mut f.terrain.job.as_mut().unwrap().stage else {
        unreachable!()
    };
    *ready = true;
    let charge = f.terrain.reserved;
    f.world.insert_resource(f.terrain);
    f.world.insert_resource(f.rooms);
    // An unconsumed render acknowledgement cannot satisfy the ordinary movement guard.
    f.world.resource_mut::<Motion>().0 = Some(target);
    f.world.run_system_once(advance).unwrap();
    assert_eq!(
        f.world.resource::<Pilot>().pose.translation,
        start.to_array()
    );
    f.world
        .init_resource::<bevy::ecs::message::Messages<AppExit>>();
    f.world.resource_mut::<Motion>().0 = Some(target);
    f.world.run_system_once(publish_before_motion).unwrap();
    let terrain = f.world.resource::<TerrainStream>();
    assert_eq!(terrain.flight_coverage("yard", proposed), Some((9, 9)));
    assert_eq!(terrain.reserved, charge);
    assert!(terrain.job.is_none());
    assert_eq!(f.world.resource::<Stream>().terrain_draw_count("yard"), 9);
    f.world.run_system_once(advance).unwrap();
    assert_eq!(
        f.world.resource::<Pilot>().pose.translation,
        proposed.to_array()
    );
}

#[test]
fn motion_publication_checks_owner_epoch_demand_and_confirmation() {
    let mut f = Fixture::grid(64, 64, false);
    f.upload_at([1, 0], 0, true);
    let publish = |f: &mut Fixture, center| {
        f.terrain
            .publish_motion_core(
                "yard",
                center,
                &mut f.rooms,
                &mut f.world.commands(),
                &mut test_residency_budget(),
            )
            .unwrap();
        assert!(f.terrain.job.is_some());
        assert!(f.terrain.rooms["yard"].pages.is_empty());
    };
    publish(&mut f, [5, 5]); // The proposed core no longer needs the old direction.
    f.terrain.job.as_mut().unwrap().stale = true;
    publish(&mut f, [1, 0]);
    f.terrain.job.as_mut().unwrap().stale = false;
    f.terrain.job.as_mut().unwrap().request.edit_epoch = 1;
    publish(&mut f, [1, 0]);
    f.terrain.job.as_mut().unwrap().request.edit_epoch = 0;
    f.terrain.rooms.get_mut("yard").unwrap().revision += 1;
    f.terrain.job.as_mut().unwrap().request.revision += 1;
    publish(&mut f, [1, 0]); // Authoritative Stream still owns revision 0.
    f.terrain.rooms.get_mut("yard").unwrap().revision = 0;
    f.terrain.job.as_mut().unwrap().request.revision = 0;
    f.rooms
        .terrain_changes
        .insert("yard".into(), Default::default());
    publish(&mut f, [1, 0]);
    f.rooms.terrain_changes.clear();
    let Stage::Uploading { ready, .. } = &mut f.terrain.job.as_mut().unwrap().stage else {
        unreachable!()
    };
    *ready = false;
    publish(&mut f, [1, 0]);
    let source = f.terrain.rooms["yard"].source.clone();
    f.rooms
        .register_test_terrain("yard", f.world.spawn_empty().id(), source);
    let Stage::Uploading { ready, .. } = &mut f.terrain.job.as_mut().unwrap().stage else {
        unreachable!()
    };
    *ready = true;
    publish(&mut f, [1, 0]);
}

#[test]
fn motion_publication_leaves_portal_crossings_to_the_portal_guard() {
    let mut f = Fixture::grid(64, 64, false);
    f.rooms.mark_test_view_ready("yard");
    f.upload_at([0, 0], 0, true);
    let mut index = mundus_world::WorldIndex::from_bytes(include_bytes!(
        "../../../../data/portal-lab/world/portal-lab/index.json"
    ))
    .unwrap();
    index.spaces[0].id = "yard".into();
    index.portals[0].a.space = "yard".into();
    index.portals[0].a.pose.translation = [1., 1.65, 16.];
    let index = crate::SceneIndex::new(Arc::new(index));
    for x in [1., 4.] {
        let pilot = Pilot {
            space: "yard".into(),
            pose: crate::pose(Transform::from_xyz(x, 1.65, 17.)),
            open: true,
            crossings: 0,
            blocked: 0,
        };
        f.terrain
            .publish_step(
                &pilot,
                Some(Transform::from_xyz(x, 1.65, 15.)),
                &index,
                &mut f.rooms,
                &mut f.world.commands(),
            )
            .unwrap();
        assert_eq!(f.terrain.job.is_some(), x == 1.);
    }
}

#[test]
fn motion_publication_spends_the_shared_budget_and_retains_pending_owners() {
    let mut f = Fixture::grid(64, 64, false);
    f.upload_at([1, 0], 0, true);
    let mut first = f.terrain.job.take().unwrap();
    first.request.generation = 31;
    f.terrain.coarse_jobs.push_back(first);
    f.upload_at([1, 1], 0, true);
    f.terrain.job.as_mut().unwrap().request.generation = 32;
    let charge = f.terrain.reserved;
    let mut budget = timed_residency_budget(Duration::from_micros(1_100));
    f.terrain
        .publish_motion_core(
            "yard",
            [1, 0],
            &mut f.rooms,
            &mut f.world.commands(),
            &mut budget,
        )
        .unwrap();
    assert_eq!(budget.completed, 1);
    assert_eq!(
        f.terrain.rooms["yard"]
            .page([1, 1])
            .unwrap()
            .coarse
            .request
            .generation,
        32
    );
    assert_eq!(
        f.terrain.coarse_jobs.front().unwrap().request.generation,
        31
    );
    assert!(budget.run(|| Some(())).is_none());
    assert_eq!(f.terrain.reserved, charge);
    f.poll(); // Normal Update attaches the other job exactly once.
    assert_eq!(f.rooms.terrain_draw_count("yard"), 2);
    assert_eq!(f.terrain.reserved, charge);
}

#[test]
fn failed_edge_upload_preserves_confirmed_camera_and_other_directions() {
    let mut f = Fixture::grid(64, 64, false);
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(Vec2::splat(33.));
    f.terrain.admit_views("yard").unwrap();
    let source = f.terrain.rooms["yard"].source.clone();
    for coord in source.window([2, 2], 1) {
        f.upload_at(coord, 0, true);
        f.poll();
    }
    f.upload_at([4, 2], 0, false);
    let job = f.terrain.job.take().unwrap();
    f.terrain
        .reject_upload(job, "unexpected vertex allocation")
        .unwrap();
    assert_eq!(
        f.terrain.flight_coverage("yard", Vec3::splat(33.)),
        Some((9, 9))
    );
    assert_eq!(
        f.terrain.flight_coverage("yard", Vec3::new(49., 1., 33.)),
        Some((9, 6))
    );
    assert_eq!(f.terrain.retired.len(), 1);
    let old = f.terrain.reserved;
    f.release();
    assert!(f.terrain.reserved < old);
    while let Some(coord) = f.terrain.rooms["yard"].next_coarse(true, u64::MAX) {
        assert_ne!(coord, [4, 2]);
        f.upload_at(coord, 0, true);
        f.poll();
    }
    assert_eq!(
        f.terrain.flight_coverage("yard", Vec3::new(49., 1., 33.)),
        Some((9, 8))
    );
    assert_eq!(
        f.terrain.flight_coverage("yard", Vec3::new(17., 1., 33.)),
        Some((9, 9))
    );
}

#[test]
fn admission_covers_partial_edges_with_more_vertices_than_a_full_coarse_page() {
    let source = PageSource::new(
        TerrainLayout {
            dimensions: [16 * 6 + 5, 16 * 8 + 1],
            spacing: 1.,
            origin: [-8.; 2],
        },
        PageData::Cooked,
        vec![],
        Bounds {
            min: [-1024.; 3],
            max: [1024.; 3],
        },
    );
    let full = source.coarse_cost([0, 0]).gpu;
    let edge = source.coarse_cost([6, 3]).gpu;
    assert!(edge > full);
    let edge_core = Cores {
        first: Some([5, 3]),
        second: None,
    };
    assert_eq!(edge_core.bytes(&source), u128::from(6 * full + 3 * edge));
}

#[test]
fn adjacent_handoffs_reclaim_the_wrong_edge_and_keep_the_current_core_under_pressure() {
    for (next, slots, can_move) in [([4, 3], 12, true), ([4, 4], 14, true), ([4, 4], 13, false)] {
        let mut f = Fixture::grid(64, 64, false);
        let from = Vec3::splat(49.);
        let to = Vec3::new((next[0] * 16 + 1) as f32, 1., (next[1] * 16 + 1) as f32);
        f.terrain.rooms.get_mut("yard").unwrap().eye = Some(from.xz());
        let source = f.terrain.rooms["yard"].source.clone();
        let bytes = source.coarse_cost([0, 0]).gpu;
        f.terrain.budgets.gpu_bytes = bytes * slots;
        f.terrain.radius_override = Some(-1.);
        f.terrain.admit_views("yard").unwrap();
        for _ in 0..slots {
            assert!(f.service_coarse());
        }
        assert!(!f.service_coarse());
        assert_eq!(f.terrain.reserved, slots * bytes);
        let saturated = f.terrain.rooms["yard"]
            .pages
            .keys()
            .copied()
            .collect::<Vec<_>>();
        assert_ne!(f.terrain.flight_coverage("yard", to), Some((9, 9)));
        f.terrain.request_steps(("yard", to), None, None);
        f.terrain.admit_views("yard").unwrap();
        for _ in 0..35 {
            assert_eq!(f.terrain.flight_coverage("yard", from), Some((9, 9)));
            assert!(f.terrain.reserved <= slots * bytes);
            if !f.service_coarse() {
                break;
            }
        }
        assert!(!f.service_coarse());
        assert_eq!(
            f.terrain.flight_coverage("yard", to) == Some((9, 9)),
            can_move
        );
        if !can_move {
            assert_eq!(
                saturated,
                f.terrain.rooms["yard"]
                    .pages
                    .keys()
                    .copied()
                    .collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn limit_step_respects_actual_representable_cell_boundaries() {
    let mut f = Fixture::grid(64, 64, false);
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    let layout = TerrainLayout {
        origin: [100000., 0.],
        spacing: 0.015,
        dimensions: [1025; 2],
    };
    room.source = Arc::new(PageSource::new(
        layout,
        PageData::Cooked,
        vec![],
        room.source.bounds,
    ));
    let source = room.source.clone();
    let from = Vec3::new(100_000.72, 0., 0.);
    let to = Vec3::new(100_001.57, 0., 0.);
    let clipped = f.terrain.limit_step("yard", from, to);
    assert_eq!(source.center(from.xz()), [2, 0]);
    assert_eq!(source.center(clipped.xz()), [3, 0]);
}

#[test]
fn held_portal_requests_the_actual_exit_when_its_mapped_eye_is_many_cells_away() {
    use crate::{
        SceneIndex,
        portal::{HOLD_DISTANCE, Motion, advance},
    };
    use bevy::ecs::system::RunSystemOnce;
    let mut f = Fixture::covered();
    let source_room = f.terrain.rooms.remove("yard").unwrap();
    f.rooms
        .register_test_terrain("courtyard", source_room.root, source_room.source.clone());
    f.terrain.rooms.insert("courtyard".into(), source_room);
    f.rooms.mark_test_view_ready("courtyard");
    let mut second = Fixture::grid(64, 64, false)
        .terrain
        .rooms
        .remove("yard")
        .unwrap();
    second.root = f.world.spawn_empty().id();
    second.main = false;
    let source = Arc::new(PageSource::new(
        TerrainLayout {
            dimensions: [1025; 2],
            origin: [-0.05; 2],
            spacing: 0.0001,
        },
        PageData::Cooked,
        vec![],
        second.source.bounds,
    ));
    second.source = source.clone();
    let entry = Vec3::new(0., 0., HOLD_DISTANCE);
    let mapped_eye = Vec3::new(0., 0., -HOLD_DISTANCE);
    second.eye = Some(mapped_eye.xz());
    f.rooms
        .register_test_terrain("observatory", second.root, source.clone());
    f.terrain.rooms.insert("observatory".into(), second);
    let bytes = source.coarse_cost([0, 0]).gpu;
    f.terrain.budgets.gpu_bytes = f.terrain.reserved + 9 * bytes;
    f.terrain.radius_override = Some(-1.);
    f.terrain.admit_views("courtyard").unwrap();
    for _ in 0..9 {
        assert!(f.service_coarse());
    }
    f.rooms.mark_test_view_ready("observatory");
    let mut index = mundus_world::WorldIndex::from_bytes(include_bytes!(
        "../../../../data/portal-lab/world/portal-lab/index.json"
    ))
    .unwrap();
    let frame = crate::pose(Transform::IDENTITY);
    index.portals[0].a.pose = frame;
    index.portals[0].b.pose = frame;
    f.world.insert_resource(SceneIndex::new(Arc::new(index)));
    f.world.insert_resource(Pilot {
        space: "courtyard".into(),
        pose: crate::pose(Transform::from_translation(entry)),
        open: true,
        crossings: 0,
        blocked: 0,
    });
    let target = Transform::from_xyz(0., 0., -0.001);
    f.world.insert_resource(Motion(Some(target)));
    f.world.insert_resource(f.terrain);
    f.world.insert_resource(f.rooms);
    f.world.run_system_once(advance).unwrap();
    assert_eq!(f.world.resource::<Pilot>().space, "courtyard");
    f.terrain = f.world.remove_resource().unwrap();
    f.rooms = f.world.remove_resource().unwrap();
    f.terrain.admit_views("courtyard").unwrap();
    let dest = &f.terrain.rooms["observatory"];
    assert_ne!(dest.cores.first, Some(source.center(mapped_eye.xz())));
    assert!(dest.cores.first.is_some());
    assert_eq!(dest.cores.second, None);
    for _ in 0..30 {
        if !f.service_coarse() {
            break;
        }
    }
    assert!(!f.service_coarse());
    assert_eq!(
        f.terrain.flight_coverage("observatory", mapped_eye),
        Some((9, 0))
    );
    f.world.insert_resource(f.terrain);
    f.world.insert_resource(f.rooms);
    f.world.resource_mut::<Motion>().0 = Some(target);
    f.world.run_system_once(advance).unwrap();
    assert_eq!(f.world.resource::<Pilot>().space, "observatory");
}

#[test]
fn terrain_detail_radius_selects_fine_pages_and_yields_to_scripted_overrides() {
    let mut f = Fixture::new(3, false);
    f.terrain.rooms.get_mut("yard").unwrap().eye = Some(Vec2::splat(8.));
    for x in 0..3 {
        f.upload(x, 0, true);
        f.poll();
    }
    let candidates = |t: &TerrainStream| t.rooms["yard"].detail_candidates(t.radius()).len();
    assert_eq!(candidates(&f.terrain), 1);
    f.terrain.detail_radius_meters = 112.;
    assert_eq!(candidates(&f.terrain), 3);
    for (radius, expected) in [(-1., 0), (4., 1), (12., 2)] {
        f.terrain.radius_override = Some(radius);
        assert_eq!(candidates(&f.terrain), expected);
    }
    f.terrain.radius_override = None;
    assert_eq!(candidates(&f.terrain), 3);
}
