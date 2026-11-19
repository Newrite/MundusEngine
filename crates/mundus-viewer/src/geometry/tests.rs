use super::*;
use bevy::tasks::TaskPool;
use mundus_world::{Bounds, MeshLod, Pose, SpawnPoint, WORLD_FORMAT_VERSION, WorldRepresentation};

fn stream() -> MeshStream {
    let mesh = MeshAsset {
        id: "test".into(),
        key: "test.mesh".into(),
        bounds: Bounds {
            min: [-1.; 3],
            max: [1.; 3],
        },
        lods: [(12, 18, 0.), (8, 12, 0.025), (4, 6, 0.2)]
            .into_iter()
            .map(|(vertices, indices, error)| MeshLod {
                vertices,
                indices,
                error,
            })
            .collect(),
    };
    let index = WorldIndex {
        version: WORLD_FORMAT_VERSION,
        representation: WorldRepresentation::Cooked,
        id: "world".into(),
        spawn: SpawnPoint {
            space: "room".into(),
            pose: Pose::IDENTITY,
        },
        spaces: vec![],
        portals: vec![],
        textures: vec![],
        base_objects: vec![],
        meshes: vec![mesh],
    };
    let mut stream = MeshStream::new(
        Arc::new(Vfs::new(vec![])),
        Arc::new(index),
        Budgets::default(),
        Duration::ZERO,
        None,
    )
    .unwrap();
    stream.max_buffer_size = Some(u64::MAX);
    stream.demand.insert(
        0,
        Demand {
            main: Some(0),
            portal: None,
        },
    );
    stream
}

fn publish(stream: &mut MeshStream, assets: &mut Assets<Mesh>, level: usize) {
    stream.publish_test_lod(assets, 0, level);
}

impl MeshStream {
    pub(crate) fn publish_test_lod(
        &mut self,
        assets: &mut Assets<Mesh>,
        slot: usize,
        level: usize,
    ) {
        let tier = Tier { slot, level };
        let (_, bytes, _) = self.range_size(tier);
        let mesh = assets.add(Mesh::from(Cuboid::default()));
        self.live.insert(
            tier,
            Loaded {
                allocation: Reservation {
                    tier,
                    generation: level as u64 + 1,
                    bytes,
                },
                mesh,
            },
        );
    }
}

#[test]
fn pinned_coarse_covers_tight_detail_downgrade_until_render_release() {
    let mut s = stream();
    let mut assets = Assets::<Mesh>::default();
    publish(&mut s, &mut assets, 2);
    let coarse = s.handle("test", 2).unwrap();
    publish(&mut s, &mut assets, 0);
    s.budgets.gpu_bytes = s.reserved();
    s.demand.get_mut(&0).unwrap().main = Some(1);
    s.schedule();
    assert_eq!(s.level("test"), Some(2));
    assert_eq!(s.handle("test", 2), Some(coarse));
    assert_eq!(s.retired.len(), 1);
    assert_eq!(s.reserved(), s.budgets.gpu_bytes);
    s.schedule();
    assert!(s.job.is_none());
    s.retired.clear(); // RenderMesh and both allocator slices have disappeared.
    IoTaskPool::get_or_init(TaskPool::default);
    s.schedule();
    assert_eq!(s.job.as_ref().unwrap().allocation.tier.level, 1);
    assert!(s.reserved() <= s.budgets.gpu_bytes);
}

#[test]
fn detail_read_failure_keeps_coarse_and_prevents_same_demand_retry() {
    let mut s = stream();
    let mut assets = Assets::<Mesh>::default();
    publish(&mut s, &mut assets, 2);
    let coarse = s.handle("test", 2);
    // This VFS has no mounts. Exercise the normal read and error path.
    IoTaskPool::get_or_init(TaskPool::default);
    s.schedule();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while s.job.is_some() {
        assert!(std::time::Instant::now() < deadline);
        s.poll(&mut assets).unwrap();
        std::thread::yield_now();
    }
    s.schedule();
    assert!(s.settled());
    assert_eq!(s.handle("test", 2), coarse);
    assert_eq!(s.failed_detail.get(&0), Some(&0));
}

#[test]
fn main_room_reports_insufficient_coarse_budget_before_reading() {
    let mut s = stream();
    let (_, bytes, read) = s.range_size(Tier { slot: 0, level: 2 });
    s.budgets = Budgets {
        gpu_bytes: bytes,
        read_bytes: read,
    };
    s.check_main_budget().unwrap();
    s.budgets.gpu_bytes -= 1;
    assert!(
        s.check_main_budget()
            .unwrap_err()
            .to_string()
            .contains("GPU bytes")
    );
    s.budgets.gpu_bytes = bytes;
    s.budgets.read_bytes -= 1;
    assert!(
        s.check_main_budget()
            .unwrap_err()
            .to_string()
            .contains("coarse read")
    );
}

#[test]
fn device_caps_apply_to_individual_buffers_and_keep_the_pinned_mesh() {
    let mut s = stream();
    let coarse = Tier { slot: 0, level: 2 };
    let vertices = u64::from(s.index.meshes[0].lods[2].vertices) * 32;
    s.max_buffer_size = Some(vertices - 1);
    assert!(
        s.check_main_budget()
            .unwrap_err()
            .to_string()
            .contains("max_buffer_size")
    );
    s.max_buffer_size = Some(vertices);
    assert!(s.device_fits(coarse));
    assert!(s.range_size(coarse).1 > vertices);
    s.check_main_budget().unwrap();
    let mut assets = Assets::<Mesh>::default();
    publish(&mut s, &mut assets, 2);
    s.schedule();
    assert!(s.job.is_none());
    assert_eq!(s.level("test"), Some(2));
    assert!(s.budget_held("test"));
}

#[test]
fn coarsest_lod_with_subpixel_error_respects_the_finer_camera_demand() {
    let s = stream();
    let asset = &s.index.meshes[0];
    let mut demand = Demand::default();
    demand.add(true, projected_level(asset, 5));
    demand.add(false, projected_level(asset, 50));
    assert_eq!(demand.main, Some(2));
    assert_eq!(demand.portal, Some(1));
    assert_eq!(demand.level(), 1);
    demand.add(true, projected_level(asset, 500));
    assert_eq!(demand.level(), 0);
}
