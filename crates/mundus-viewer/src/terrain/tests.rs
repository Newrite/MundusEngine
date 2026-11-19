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
        let vfs = Arc::new(Vfs::new(vec![]));
        let mut terrain =
            TerrainStream::new(vfs.clone(), Budgets::default(), Duration::ZERO, None).unwrap();
        terrain.device_limit = 1 << 24;
        let mut meshes = Assets::<Mesh>::default();
        let mut materials = Assets::<StandardMaterial>::default();
        let mut world = World::new();
        let root = world.spawn_empty().id();
        let source = Arc::new(
            PageSource::new(
                Some(TerrainLayout {
                    origin: [0.; 2],
                    spacing: 1.,
                    dimensions: [17; 2],
                }),
                None,
                vec![],
                Bounds {
                    min: [-32.; 3],
                    max: [32.; 3],
                },
            )
            .unwrap(),
        );
        let coord = [0, 0];
        let cost = source.cost(coord, TerrainLod::Coarse);
        let fine_cost = source.cost(coord, TerrainLod::Fine);
        let request = Request {
            space: "yard".into(),
            root,
            revision: 0,
            generation: 1,
            coord,
            lod: TerrainLod::Coarse,
            view: "main",
            cost,
        };
        terrain.reserved = cost.gpu;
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
                pages: vec![Draw {
                    coarse: Allocation {
                        request,
                        buffers: Uploaded {
                            surface: Buffer::new(Mesh::from(Cuboid::default()), &mut meshes),
                            grass: vec![],
                            counts: default(),
                        },
                    },
                    fine: None,
                    entity: world.spawn_empty().id(),
                    slot: 0,
                    fine_cost,
                    bounds: [Vec2::ZERO, Vec2::splat(16.)],
                    held: false,
                    failed: false,
                }],
            },
        );
        Self {
            terrain,
            rooms: Stream::new(vfs, Duration::ZERO),
            meshes,
            materials,
            world,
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
            .schedule(&mut f.rooms, &mut f.world.commands())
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
