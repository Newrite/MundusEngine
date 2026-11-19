use super::*;
use mundus_world::{Bounds, TerrainLayout};

struct Fixture {
    terrain: TerrainStream,
    rooms: Stream,
    meshes: Assets<Mesh>,
    materials: Assets<StandardMaterial>,
    world: World,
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

    fn grid(columns: u32, rows: u32, editor: bool) -> Self {
        let vfs = Arc::new(Vfs::new(vec![]));
        let mut terrain =
            TerrainStream::new(vfs.clone(), Budgets::default(), Duration::ZERO, None).unwrap();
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
        let mut materials = Assets::<StandardMaterial>::default();
        terrain.rooms.insert(
            "yard".into(),
            Room {
                root,
                revision: 0,
                source,
                material: materials.add(StandardMaterial::default()),
                eye: Some(Vec2::ZERO),
                main: true,
                allowed: true,
                failed: false,
                ready: true,
                edits: default(),
                bootstrap: editor.then(Bootstrap::default),
                pages: default(),
                detail_visible: true,
            },
        );
        Self {
            terrain,
            rooms,
            meshes: default(),
            materials,
            world,
        }
    }

    // Drive the same completion stages as observe_gpu using deterministic render
    // outcomes. The CLI evidence route exercises the real allocator and device.
    fn upload(&mut self, x: u32, edit_epoch: u64, ready: bool) {
        self.upload_at([x, 0], edit_epoch, ready);
    }

    fn upload_at(&mut self, coord: [u32; 2], edit_epoch: u64, ready: bool) {
        let room = &self.terrain.rooms["yard"];
        let cost = room.source.cost(coord, TerrainLod::Coarse);
        self.terrain.reserved += cost.gpu;
        assert!(self.terrain.reserved <= self.terrain.budgets.gpu_bytes);
        assert!(self.terrain.job.is_none());
        let request = Request {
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
            stage: Stage::Uploading {
                buffers: Uploaded {
                    surface: Buffer::new(Mesh::from(Cuboid::default()), &mut self.meshes),
                    grass: vec![],
                    counts: default(),
                },
                ready,
            },
        });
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
    fn poll(&mut self) {
        self.terrain
            .poll(
                &mut self.rooms,
                &mut self.meshes,
                &mut self.materials,
                &mut self.world.commands(),
            )
            .unwrap();
    }
}

#[test]
fn read_or_gpu_pressure_holds_the_confirmed_coarse_handle_without_a_job() {
    for constrain_read in [true, false] {
        let mut f = Fixture::covered();
        let draw = &f.terrain.rooms["yard"].pages[&0];
        let coarse = f.terrain.binding("yard", [0, 0]);
        let pinned = draw.coarse.request.cost.gpu;
        if constrain_read {
            f.terrain.budgets.read_bytes = draw.fine_cost.read - 1;
        } else {
            f.terrain.budgets.gpu_bytes = pinned + draw.fine_cost.gpu - 1;
        }
        f.terrain
            .schedule(&mut f.rooms, &mut f.world.commands(), None)
            .unwrap();
        assert!(f.terrain.held_page("yard", [0, 0]));
        assert!(f.terrain.settled());
        assert_eq!(f.terrain.binding("yard", [0, 0]), coarse);
        assert_eq!(f.terrain.reserved, pinned);
        assert_eq!(f.terrain.counts("yard"), (1, 0));
    }
}

#[test]
fn canceled_upload_stays_stale_if_the_eye_returns_before_gpu_confirmation() {
    let mut f = Fixture::covered();
    let draw = &f.terrain.rooms["yard"].pages[&0];
    let coarse = f.terrain.binding("yard", [0, 0]);
    let request = Request {
        generation: 2,
        lod: TerrainLod::Fine,
        cost: draw.fine_cost,
        ..draw.coarse.request.clone()
    };
    let pinned = f.terrain.reserved;
    f.terrain.reserved += request.cost.gpu;
    f.terrain.job = Some(Job {
        request,
        stale: false,
        stage: Stage::Uploading {
            buffers: Uploaded {
                surface: Buffer::new(Mesh::from(Cuboid::default()), &mut f.meshes),
                grass: vec![],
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
    let budget = f.terrain.rooms["yard"].source.coverage_gpu as u64;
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
    f.terrain
        .reject_edit_upload("invalid vertex allocation")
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
        f.terrain.rooms["yard"].source.coverage_gpu as u64
    );
    // A subsequent edit must retry the complete unpublished group.
    f.terrain.changed("yard", 2, [[0, 0]].into()).unwrap();
    assert!(f.terrain.rooms["yard"].edits.contains([1, 0]));
}

#[test]
fn losing_admission_during_last_group_upload_cannot_revive_a_partial_seam() {
    let mut f = editing_two_pages();
    let room = f.terrain.rooms.get_mut("yard").unwrap();
    room.allowed = false;
    room.main = false;
    f.terrain
        .reconcile(&mut f.rooms, &mut f.world.commands())
        .unwrap();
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
    f.rooms.terrain_changed("yard".into(), [[0, 0]].into());
    f.rooms.terrain_changed("yard".into(), [[1, 0]].into());
    let (epoch, dirty) = f.rooms.terrain_changes.remove("yard").unwrap();
    assert_eq!(epoch, 2);
    f.terrain.changed("yard", epoch, dirty).unwrap();
    f.terrain
        .schedule(&mut f.rooms, &mut f.world.commands(), None)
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
    let page_bytes = source.cost([0, 0], TerrainLod::Coarse).gpu;
    assert_eq!(source.page_count(), 4096);
    assert_eq!(source.coverage_gpu, u128::from(25 * page_bytes));
    f.terrain.budgets.gpu_bytes = source.coverage_gpu as u64;
    // Hold the current 3x3 while the shifted window drops its trailing edge.
    for x in (2..12).chain((2..12).rev()).cycle().take(60) {
        let eye = Vec2::new(x as f32 * 16. + 1., 33.);
        f.terrain.rooms.get_mut("yard").unwrap().eye = Some(eye);
        for _ in 0..26 {
            let before = f.terrain.counts("yard").0;
            f.terrain
                .reconcile(&mut f.rooms, &mut f.world.commands())
                .unwrap();
            let after = f.terrain.counts("yard").0;
            assert!(before - after <= 1);
            if !f.terrain.retired.is_empty() {
                assert_eq!(f.terrain.reserved, 25 * page_bytes);
                assert!(f.terrain.rooms["yard"].covered());
                f.release();
            }
            let room = &f.terrain.rooms["yard"];
            let Some(coord) = room.next_coarse(false).or_else(|| room.next_coarse(true)) else {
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
    f.confirm();
    f.world.insert_resource(f.terrain);
    f.world.insert_resource(f.rooms);
    f.world.resource_mut::<Motion>().0 = Some(target);
    f.world.run_system_once(advance).unwrap();
    assert_eq!(
        f.world.resource::<Pilot>().pose.translation,
        proposed.to_array()
    );
}
