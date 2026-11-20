use super::*;
use bevy::tasks::TaskPool;
use mundus_world::{Bounds, MeshLod, Pose, SpawnPoint, WORLD_FORMAT_VERSION, WorldRepresentation};

fn stream() -> MeshStream {
    stream_with_evidence(None)
}

fn stream_with_evidence(evidence: Option<(&Path, MeshAttachments)>) -> MeshStream {
    let mesh = MeshAsset {
        skin: None,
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
        evidence,
    )
    .unwrap();
    stream.max_buffer_size = Some(u64::MAX);
    stream.demand.insert(
        0,
        Demand {
            main: Some(0),
            portal: None,
            spatial: false,
        },
    );
    stream
}

fn publish(stream: &mut MeshStream, assets: &mut Assets<Mesh>, level: usize) {
    stream.publish_test_lod(assets, 0, level);
}

impl MeshStream {
    pub(crate) fn update_test_demand(&mut self, projected: &PlacementDemand) {
        self.collect(projected).unwrap();
        self.reconcile();
    }

    /// Supply the render acknowledgement without starting a GPU device; use
    /// the production upload-completion path to hand off the allocation.
    pub(crate) fn confirm_test_lod(
        &mut self,
        assets: &mut Assets<Mesh>,
        slot: usize,
        level: usize,
    ) -> AssetId<Mesh> {
        let tier = Tier { slot, level };
        self.generation += 1;
        let mesh = assets.add(Mesh::from(Cuboid::default()));
        let id = mesh.id();
        self.job = Some(Job {
            allocation: Reservation {
                tier,
                generation: self.generation,
                bytes: self.range_size(tier).1,
            },
            wanted: self.demand[&slot].level(),
            stale: false,
            stage: Stage::Uploading {
                mesh,
                skin: None,
                ready: true,
            },
        });
        self.poll(assets, &mut Assets::default()).unwrap();
        id
    }

    pub(crate) fn request_test_coarse_at_capacity(&mut self, slot: usize) {
        self.budgets.gpu_bytes = self.reserved();
        self.max_buffer_size = Some(u64::MAX);
        self.demand.insert(
            slot,
            Demand {
                main: Some(self.coarse(slot)),
                ..default()
            },
        );
        self.schedule();
    }

    pub(crate) fn set_test_skin(&mut self, slot: usize, level: usize, skin: PreparedSkin) {
        self.live.get_mut(&Tier { slot, level }).unwrap().skin = Some(skin);
    }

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
                skin: None,
            },
        );
    }
}

#[test]
fn startup_requires_main_lod_and_every_physical_binding_to_its_gpu_handle() {
    let mut stream = stream();
    let mut assets = Assets::<Mesh>::default();
    publish(&mut stream, &mut assets, 2);
    let coarse = Some(stream.selected(0).unwrap().1.id());
    stream.hold(Tier { slot: 0, level: 0 });
    let direct = |id| (None, id);
    let held = stream.startup_slot(0, coarse, [direct(coarse)].into_iter());
    assert_eq!(
        (held.required, held.selected, held.held_lod),
        (Some(0), Some(2), Some(0))
    );
    assert!(!held.ready());

    publish(&mut stream, &mut assets, 0);
    let fine = Some(stream.selected(0).unwrap().1.id());
    assert!(
        !stream
            .startup_slot(0, coarse, [direct(fine)].into_iter())
            .ready()
    );
    let mixed = stream.startup_slot(0, fine, [fine, coarse, None].map(direct).into_iter());
    assert_eq!((mixed.confirmed_draws, mixed.draws), (1, 3));
    assert!(!mixed.ready());
    let split = stream.startup_slot(0, fine, [(Some(120), fine), (Some(2), coarse)].into_iter());
    assert!(split.ready());
    assert_eq!(split.confirmed_draws_by_lod, [(0, 1), (2, 1)].into());
    assert!(
        !stream
            .startup_slot(0, fine, [(Some(2), fine)].into_iter())
            .ready()
    );
    stream.demand.get_mut(&0).unwrap().main = Some(1);
    assert!(
        stream
            .startup_slot(0, fine, [direct(fine); 2].into_iter())
            .ready()
    );
    assert!(!stream.startup_slot(0, fine, std::iter::empty()).ready());
    stream.demand.get_mut(&0).unwrap().main = None;
    assert!(
        !stream
            .startup_slot(0, fine, [direct(fine)].into_iter())
            .ready()
    );
}

#[test]
fn group_trace_counts_bindings_without_visiting_members_and_detail_keeps_their_poses() {
    let temp = tempfile::tempdir().unwrap();
    let p = mundus_world::Placement {
        id: "west".into(),
        base: "stone".into(),
        pose: Pose::IDENTITY,
        origin: None,
        marker: None,
    };
    let mut q = p.clone();
    q.id = "east".into();
    q.pose.translation = [1., 2., 3.];
    for mode in [
        None,
        Some(MeshAttachments::Summary),
        Some(MeshAttachments::Placements),
    ] {
        let directory = temp.path().join(format!("{mode:?}"));
        let mut s = stream_with_evidence(mode.map(|v| (directory.as_path(), v)));
        let mut assets = Assets::<Mesh>::default();
        publish(&mut s, &mut assets, 0);
        let (tier, handle) = s.selected(0).unwrap();
        let mesh = handle_text(handle.id());
        let material = AssetId::<StandardMaterial>::default();
        let visited = std::cell::Cell::new(0);
        s.attachments(
            tier,
            "outdoor",
            [&p, &q].into_iter().map(|p| {
                visited.set(visited.get() + 1);
                (p, material)
            }),
        );
        s.note("gpu_release", tier, 1, None, 0, None);
        s.flush().unwrap();
        let path = directory.join("meshes.csv");
        assert_eq!(
            visited.get(),
            if mode == Some(MeshAttachments::Placements) {
                2
            } else {
                0
            }
        );
        let Some(mode) = mode else {
            assert!(!path.exists());
            continue;
        };
        let csv = fs::read_to_string(path).unwrap();
        let lines: Vec<_> = csv
            .lines()
            .map(|r| r.split(',').collect::<Vec<_>>())
            .collect();
        assert_eq!(lines[0].last(), Some(&"instances"));
        assert!(lines.iter().all(|row| row.len() == 28));
        let last = lines.last().unwrap();
        assert_eq!(last[1], "gpu_release");
        assert!(last[16..].iter().all(|field| field.is_empty()));
        for row in &lines[1..lines.len() - 1] {
            assert_eq!(
                (row[2], row[3], row[6], row[15], row[16]),
                ("test", "1", "0", mesh.as_str(), "outdoor")
            );
        }
        match mode {
            MeshAttachments::Summary => {
                assert_eq!(lines.len(), 3);
                assert_eq!((lines[1][1], lines[1][27]), ("attach_group", "2"));
                assert!(lines[1][17..27].iter().all(|field| field.is_empty()));
            }
            MeshAttachments::Placements => {
                assert_eq!(lines.len(), 4);
                let mat = handle_text(material);
                for (row, id, translation) in [
                    (&lines[1], "west", ["0", "0", "0"]),
                    (&lines[2], "east", ["1", "2", "3"]),
                ] {
                    assert_eq!(
                        (row[1], row[17], row[18], row[19]),
                        ("attach", id, "stone", mat.as_str())
                    );
                    assert_eq!(&row[20..23], &translation);
                    assert_eq!(&row[23..], &["0", "0", "0", "1", "1"]);
                }
            }
        }
    }
}

#[test]
fn warm_detail_reversal_reuses_handles_and_selects_all_three_spatial_tiers() {
    let mut s = stream().with_retained_detail_budget(1 << 20);
    let mut assets = Assets::default();
    s.demand.get_mut(&0).unwrap().spatial = true;
    let coarse = s.confirm_test_lod(&mut assets, 0, 2);
    let fine = s.confirm_test_lod(&mut assets, 0, 0);
    s.demand.get_mut(&0).unwrap().main = Some(1);
    let middle = s.confirm_test_lod(&mut assets, 0, 1);
    assert_eq!(s.selected(0).unwrap().1.id(), middle);
    assert_eq!(
        s.spatial_lods(0).handles(),
        [Some(coarse), Some(middle), None]
    );
    assert_eq!(s.handle("test", 0), Some(fine));
    assert_eq!(s.selected_for_draw(0, Some(500)).unwrap().1.id(), middle);
    let charge = s.reserved();
    s.demand.get_mut(&0).unwrap().main = Some(0);
    s.reconcile();
    s.schedule();
    assert!(s.settled() && s.job.is_none());
    assert_eq!(s.generation, 3);
    assert_eq!(s.selected(0).unwrap().1.id(), fine);
    assert_eq!(
        s.spatial_lods(0).handles(),
        [Some(coarse), Some(middle), Some(fine)]
    );
    for (px, expected) in [(500, fine), (50, middle), (3, coarse)] {
        assert_eq!(s.selected_for_draw(0, Some(px)).unwrap().1.id(), expected);
    }
    assert_eq!(s.reserved(), charge);
    s.demand.clear();
    s.reconcile();
    assert!(s.retained.is_empty() && s.live.is_empty());
    assert!(!s.released("test") && s.handle("test", 1).is_none());
    assert_eq!(s.reserved(), charge);
    s.retired.clear();
    assert!(s.released("test"));
}

#[test]
fn culled_then_far_batch_keeps_finer_detail_warm_until_exact_demand_returns() {
    let mut s = stream().with_retained_detail_budget(1 << 20);
    let mut assets = Assets::default();
    s.demand.get_mut(&0).unwrap().spatial = true;
    let coarse = s.confirm_test_lod(&mut assets, 0, 2);
    let fine = s.confirm_test_lod(&mut assets, 0, 0);
    // The conservative batch projection still scores 500 pixels, even when
    // the exact placement query reports nothing visible and later LOD1.
    s.demand.get_mut(&0).unwrap().main = Some(2);
    s.reconcile();
    assert_eq!(s.selected_for_draw(0, Some(500)).unwrap().1.id(), coarse);
    s.demand.get_mut(&0).unwrap().main = Some(1);
    let middle = s.confirm_test_lod(&mut assets, 0, 1);
    assert_eq!(s.handle("test", 0), Some(fine));
    assert_eq!(s.selected_for_draw(0, Some(500)).unwrap().1.id(), middle);
    assert!(
        !s.startup_slot(0, Some(middle), [(Some(500), Some(fine))].into_iter())
            .ready()
    );
    s.demand.get_mut(&0).unwrap().main = Some(0);
    s.reconcile();
    s.schedule();
    assert!(s.settled());
    assert_eq!(s.generation, 3);
    assert_eq!(s.selected_for_draw(0, Some(500)).unwrap().1.id(), fine);
    assert_eq!(s.selected_for_draw(0, Some(50)).unwrap().1.id(), middle);
}

#[test]
fn cold_coarse_and_other_active_detail_preempt_standby_with_deferred_gpu_release() {
    IoTaskPool::get_or_init(TaskPool::default);
    for cold in [true, false] {
        let mut s = stream().with_retained_detail_budget(1 << 20);
        let mut second = s.index.meshes[0].clone();
        second.id = "second".into();
        Arc::make_mut(&mut s.index).meshes.push(second);
        let mut meshes = Assets::default();
        s.demand.get_mut(&0).unwrap().spatial = true;
        s.confirm_test_lod(&mut meshes, 0, 2);
        let retained = s.confirm_test_lod(&mut meshes, 0, 0);
        s.demand.get_mut(&0).unwrap().main = Some(1);
        let active = s.confirm_test_lod(&mut meshes, 0, 1);
        let level = if cold { 2 } else { 0 };
        s.demand.insert(
            1,
            Demand {
                main: Some(level),
                ..default()
            },
        );
        if !cold {
            s.confirm_test_lod(&mut meshes, 1, 2);
        }
        let charge = s.reserved();
        s.budgets.gpu_bytes = charge;
        s.schedule();
        assert_eq!(s.retired[0].1, retained);
        assert_eq!(s.selected(0).unwrap().1.id(), active);
        assert_eq!(s.selected_for_draw(0, Some(500)).unwrap().1.id(), active);
        assert_eq!(s.retained_bytes, 0);
        assert_eq!(s.reserved(), charge);
        s.schedule();
        assert!(s.job.is_none());
        s.retired.clear();
        s.schedule();
        assert_eq!(s.job.as_ref().unwrap().allocation.tier.level, level);
        assert!(s.reserved() <= charge);
    }
}

#[test]
fn standby_cap_is_shared_and_unpublished_spatial_groups_relinquish_their_bytes() {
    let mut s = stream();
    let mut second = s.index.meshes[0].clone();
    second.id = "second".into();
    Arc::make_mut(&mut s.index).meshes.push(second);
    let cap = s.range_size(Tier { slot: 0, level: 0 }).1;
    s.retained_budget = cap;
    let mut meshes = Assets::default();
    for slot in 0..2 {
        s.demand.insert(
            slot,
            Demand {
                main: Some(0),
                spatial: true,
                ..default()
            },
        );
        s.confirm_test_lod(&mut meshes, slot, 2);
        s.confirm_test_lod(&mut meshes, slot, 0);
        s.demand.get_mut(&slot).unwrap().main = Some(1);
        s.confirm_test_lod(&mut meshes, slot, 1);
        assert_eq!(s.retained_bytes, cap);
    }
    assert_eq!(s.retained.keys().copied().collect::<Vec<_>>(), [1]);
    assert_eq!(s.retired[0].0.tier.slot, 0);
    let charge = s.reserved();
    s.demand.get_mut(&1).unwrap().spatial = false;
    s.reconcile();
    assert_eq!(s.retained_bytes, 0);
    assert_eq!(s.reserved(), charge);
    assert_eq!(s.selected(1).unwrap().0.level, 1);
}

#[test]
fn direct_only_and_over_cap_previous_detail_follow_the_legacy_retirement_path() {
    for (cap, spatial) in [(0, true), (1, true), (1 << 20, false)] {
        let mut s = stream().with_retained_detail_budget(cap);
        let mut meshes = Assets::default();
        s.demand.get_mut(&0).unwrap().spatial = spatial;
        s.confirm_test_lod(&mut meshes, 0, 2);
        let old = s.confirm_test_lod(&mut meshes, 0, 0);
        s.demand.get_mut(&0).unwrap().main = Some(1);
        s.confirm_test_lod(&mut meshes, 0, 1);
        assert_eq!(s.retired[0].1, old);
        assert!(s.retained.is_empty());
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
    assert_eq!(s.draw_level("test", None), Some(2));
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
    let mut bindposes = Assets::default();
    while s.job.is_some() {
        assert!(std::time::Instant::now() < deadline);
        s.poll(&mut assets, &mut bindposes).unwrap();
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
    assert_eq!(s.draw_level("test", None), Some(2));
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

#[test]
fn weighted_mesh_preserves_palette_indices_weights_and_inverse_bindposes() {
    use mundus_world::{MeshSkin, MeshVertex, SkinJoint, SkinRig, VertexInfluences};
    let child = Pose {
        translation: [0., 2., 0.],
        ..Pose::IDENTITY
    };
    let influences = [
        VertexInfluences {
            joints: [0, 1, 0, 0],
            weights: [0.25, 0.75, 0., 0.],
        },
        VertexInfluences {
            joints: [1, 0, 0, 0],
            weights: [1., 0., 0., 0.],
        },
        VertexInfluences {
            joints: [0, 0, 0, 0],
            weights: [1., 0., 0., 0.],
        },
    ];
    let decoded = render_mesh(MeshGeometry {
        vertices: [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]]
            .map(|position| MeshVertex {
                position,
                normal: [0., 0., 1.],
                uv: [0.; 2],
            })
            .to_vec(),
        indices: vec![0, 1, 2],
        skin: Some(MeshSkin {
            influences: influences.to_vec(),
            rig: SkinRig {
                joints: vec![
                    SkinJoint {
                        parent: None,
                        rest: Pose::IDENTITY,
                    },
                    SkinJoint {
                        parent: Some(0),
                        rest: child,
                    },
                ],
                tracks: Vec::new(),
                duration: 1.,
                playback: default(),
            },
        }),
    })
    .unwrap();
    let Some(VertexAttributeValues::Uint16x4(joints)) =
        decoded.mesh.attribute(Mesh::ATTRIBUTE_JOINT_INDEX)
    else {
        panic!("expected four u16 joint indices");
    };
    let Some(VertexAttributeValues::Float32x4(weights)) =
        decoded.mesh.attribute(Mesh::ATTRIBUTE_JOINT_WEIGHT)
    else {
        panic!("expected four f32 weights");
    };
    assert_eq!(joints.as_slice(), influences.map(|v| v.joints));
    assert_eq!(weights.as_slice(), influences.map(|v| v.weights));
    let (rig, matrices) = decoded.skin.unwrap();
    assert_eq!(rig.joints().len(), 2);
    assert_eq!(
        &*matrices,
        &[Mat4::IDENTITY, Mat4::from_translation(Vec3::NEG_Y * 2.)]
    );
}

#[test]
fn weighted_admission_separates_rig_reads_from_gpu_geometry_and_rejects_oversized_palettes() {
    let mut s = stream();
    let asset = &mut Arc::get_mut(&mut s.index).unwrap().meshes[0];
    asset.lods.truncate(1);
    asset.skin = Some(mundus_world::SkinLayout {
        joint_count: 2,
        rig_bytes: 123,
        palette_translation_bound: 4.0,
    });
    let vertex_bytes = u64::from(asset.lods[0].vertices) * 56;
    let gpu = vertex_bytes + u64::from(asset.lods[0].indices) * 4;
    let tier = Tier { slot: 0, level: 0 };
    let (range, reservation, read_bound) = s.range_size(tier);
    assert_eq!(range, 0..gpu + 123);
    assert_eq!(reservation, gpu);
    s.budgets = Budgets {
        gpu_bytes: gpu,
        read_bytes: read_bound,
    };
    s.max_buffer_size = Some(vertex_bytes);
    s.check_main_budget().unwrap();
    s.max_buffer_size = Some(vertex_bytes - 1);
    assert!(!s.device_fits(tier));
    s.max_buffer_size = Some(vertex_bytes);
    s.budgets.read_bytes -= 1;
    assert!(s.check_main_budget().is_err());

    Arc::get_mut(&mut s.index).unwrap().meshes[0]
        .skin
        .as_mut()
        .unwrap()
        .joint_count = MAX_JOINTS as u32 + 1;
    let Err(error) = MeshStream::new(s.vfs, s.index, s.budgets, Duration::ZERO, None) else {
        panic!("expected to reject over-limit rig before streaming");
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("skin joints"));
}
