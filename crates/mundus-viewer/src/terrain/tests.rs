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
                dimensions: [columns * TerrainLayout::PAGE_CELLS + 1, 17],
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
                pages: vec![],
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
        let room = &self.terrain.rooms["yard"];
        let coord = [x, 0];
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
        let draw = &f.terrain.rooms["yard"].pages[0];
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
    let draw = &f.terrain.rooms["yard"].pages[0];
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
    let budget = f.terrain.rooms["yard"].source.coarse_gpu as u64;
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
        f.terrain.rooms["yard"].source.coarse_gpu as u64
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
