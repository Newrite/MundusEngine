use super::*;

#[test]
fn visible_spatial_shadow_lod_rebinds_and_retires_with_a_stationary_view() {
    use bevy::ecs::{system::SystemState, world::CommandQueue};

    let mut index = mundus_world::WorldIndex::from_bytes(include_bytes!(
        "../../../../data/portal-lab/world/portal-lab/index.json"
    ))
    .unwrap();
    let slot = index
        .meshes
        .iter()
        .position(|m| m.id == "sculpture")
        .unwrap();
    let asset = &mut index.meshes[slot];
    assert_eq!(asset.lods.len(), 3);
    asset.bounds = mundus_world::Bounds {
        min: [-1.; 3],
        max: [1.; 3],
    };
    asset.lods[1].error = 0.2;
    asset.lods[2].error = 0.5;

    let mut world = World::new();
    let root = world.spawn_empty().id();
    let page_root = world.spawn_empty().id();
    let parked_root = world.spawn_empty().id();
    let camera = world.spawn_empty().id();
    let sun = world.spawn_empty().id();
    let replacement_sun = world.spawn_empty().id();
    let make_room = |outer: Entity, draw_root: Entity, positions: &[f32], world: &mut World| {
        let mut placements = PlacementDraws::empty(draw_root);
        let mut subjects = Vec::new();
        for (draw, &z) in positions.iter().enumerate() {
            let entity = world.spawn_empty().id();
            placements
                .assets
                .push((entity, None, Handle::<StandardMaterial>::default().id()));
            let mut lod = SpatialDraw::new(
                bevy::camera::primitives::Aabb::from_min_max(
                    Vec3::new(-1., -1., z - 1.),
                    Vec3::new(1., 1., z + 1.),
                ),
                Vec3::splat(2.),
                2,
            );
            for member in 0..2 {
                let ordinal = subjects.len();
                let translation = [member as f32 * 0.5, 0., z];
                let pose = mundus_world::Pose {
                    translation,
                    ..mundus_world::Pose::IDENTITY
                };
                subjects.push(PlacementSubject {
                    mesh: Some(slot),
                    texture: None,
                    bounds: SubjectBounds::mesh(
                        transform(pose),
                        mundus_world::Bounds {
                            min: [-0.5; 3],
                            max: [0.5; 3],
                        },
                    ),
                });
                placements.mesh_placements.push(MeshPlacement {
                    record: Arc::new(Placement {
                        id: format!("draw-{draw}-{member}"),
                        base: "sculpture".into(),
                        marker: None,
                        origin: None,
                        pose,
                    }),
                    ordinal,
                    draw,
                });
                lod.members.push(ordinal);
            }
            placements.static_draws.counts.push(2);
            placements.static_draws.lods.push(Some(lod));
        }
        placements.index = PlacementIndex::new(subjects);
        let spatial = positions.len();
        placements.mesh_groups.insert(
            slot,
            MeshGroup {
                draws: (0..spatial).collect(),
                spatial_count: spatial,
                ..default()
            },
        );
        Resident {
            terrain: None,
            terrain_draws: default(),
            water_draws: default(),
            coverage_ready: true,
            sun: Some(sun),
            root: outer,
            layer: 1,
            revision: 0,
            requested_revision: 0,
            preparation: Preparation::Ready(RoomView {
                camera,
                shadows: true,
            }),
            placements,
            pages: None,
        }
    };
    let mut main = make_room(root, page_root, &[-300., -350., -60.], &mut world);
    let direct = world.spawn_empty().id();
    main.placements
        .assets
        .push((direct, None, Handle::<StandardMaterial>::default().id()));
    main.placements
        .mesh_groups
        .get_mut(&slot)
        .unwrap()
        .draws
        .push(3);
    let draws = main
        .placements
        .assets
        .iter()
        .map(|(entity, _, _)| *entity)
        .collect::<Vec<_>>();
    let parked = make_room(parked_root, parked_root, &[-300.], &mut world);
    let parked_draw = parked.placements.assets[0].0;
    let vfs = Arc::new(Vfs::new(vec![]));
    let mut stream = Stream::new(vfs.clone(), Duration::ZERO);
    stream.static_mesh_batch_spatial_lod = true;
    stream.resident.insert("main".into(), main);
    stream.resident.insert("parked".into(), parked);
    stream.aperture_ready = true;
    let view = crate::texture::TextureView::main(Transform::IDENTITY, UVec2::new(900, 600));
    let mut projected = PlacementDemand::default();
    assert!(projected.collect(&stream, "main", &view, None, true));
    projected.meshes.get_mut(&slot).unwrap().main = Some(100);
    world.insert_resource(stream);

    let log = tempfile::tempdir().unwrap();
    let mut geometry = MeshStream::new(
        vfs,
        Arc::new(index),
        default(),
        Duration::ZERO,
        Some((log.path(), crate::config::MeshAttachments::Placements)),
    )
    .unwrap();
    let mut meshes = Assets::default();
    geometry.update_test_demand(&projected);
    geometry.publish_test_lod(&mut meshes, slot, 2);
    geometry.publish_test_lod(&mut meshes, slot, 0);
    let fine = geometry.selected(slot).unwrap().1.id();
    let coarse = geometry.handle("sculpture", 2).unwrap();
    let tick = Duration::from_micros(2);
    let bind = |world: &mut World, geometry: &mut MeshStream, view: &PlacementDemand| {
        let mut queue = CommandQueue::default();
        let mut now = Instant::now();
        world.resource_scope(|world, mut stream: Mut<Stream>| {
            stream
                .bind_geometry_timed(
                    geometry,
                    view,
                    &mut Commands::new(&mut queue, world),
                    || {
                        now += tick;
                        now
                    },
                )
                .unwrap();
        });
        let changed = !queue.is_empty();
        queue.apply(world);
        changed
    };
    let scan = |world: &mut World, geometry: &mut MeshStream, view: &PlacementDemand| {
        let mut now = Instant::now();
        world.resource_scope(|world, mut stream: Mut<Stream>| {
            let stats = stream
                .scan_shared_spatial(geometry, view.revision, world, || {
                    now += tick;
                    now
                })
                .unwrap();
            (stats.steps, stats.bindings)
        })
    };
    let physical = |world: &World| {
        draws
            .iter()
            .map(|&entity| world.get::<Mesh3d>(entity).unwrap().id())
            .collect::<Vec<_>>()
    };
    let coverage = |world: &mut World, geometry: &MeshStream| {
        let mut state = SystemState::<Query<&Mesh3d>>::new(world);
        let query = state.get(world).unwrap();
        world
            .resource::<Stream>()
            .startup_mesh_coverage("main", geometry, &query)
    };

    assert!(bind(&mut world, &mut geometry, &projected));
    assert_eq!(physical(&world), [fine, fine, fine, fine]);
    // Substitute the initial Render readiness after the first base binding.
    world
        .resource_mut::<Stream>()
        .resident
        .get_mut("main")
        .unwrap()
        .preparation = Preparation::Ready(RoomView {
        camera,
        shadows: true,
    });
    geometry.configure_test_spatial_shadow(root, camera, sun, Duration::from_micros(1));
    let (middle, generation) = geometry.publish_test_spatial_shadow(&mut meshes, slot, 1);
    assert_eq!(
        geometry
            .shared_spatial_tier(slot, root)
            .map(|(_, id, _)| id),
        Some(middle)
    );
    let p = &world.resource::<Stream>().resident["main"]
        .placements
        .static_draws
        .lods;
    assert!(
        p[..2]
            .iter()
            .all(|lod| (5..=10).contains(&lod.as_ref().unwrap().pixels)),
        "pixels: {:?}",
        p.iter()
            .map(|v| v.as_ref().unwrap().pixels)
            .collect::<Vec<_>>()
    );
    // Availability at the same pose cannot trigger mandatory acquisition.
    assert!(!bind(&mut world, &mut geometry, &projected));
    assert_eq!(physical(&world), [fine, fine, fine, fine]);
    assert_eq!(scan(&mut world, &mut geometry, &projected), (1, 1));
    assert_eq!(physical(&world), [middle, fine, fine, fine]);
    assert!(coverage(&mut world, &geometry).ready);

    // Update the actual camera, leaving the same two groups eligible. The
    // cursor must advance rather than restarting at the already-bound head.
    let moved =
        crate::texture::TextureView::main(Transform::from_xyz(0., 0., 1.), UVec2::new(900, 600));
    assert!(projected.collect(world.resource::<Stream>(), "main", &moved, None, true));
    projected.meshes.get_mut(&slot).unwrap().main = Some(100);
    geometry.update_test_demand(&projected);
    assert!(!bind(&mut world, &mut geometry, &projected));
    assert_eq!(scan(&mut world, &mut geometry, &projected), (1, 1));
    assert_eq!(physical(&world), [middle, middle, fine, fine]);
    assert!(coverage(&mut world, &geometry).ready);

    // Third draw misses the 1px threshold. Sweep completion also costs one
    // step. The next sweep charges the already-bound first draw.
    for _ in 0..3 {
        assert_eq!(scan(&mut world, &mut geometry, &projected), (1, 0));
    }
    let placed = world
        .resource::<Stream>()
        .mesh_placement("main", "draw-0-0")
        .unwrap();
    let actual = world.get::<Mesh3d>(placed.entity).unwrap().id();
    assert_eq!(actual, middle);
    assert_eq!(
        geometry.bound_draw_level(placed.mesh_slot, placed.room, placed.lod_pixels, actual),
        Some(1),
    );
    assert_eq!(
        geometry.bound_draw_level(placed.mesh_slot, parked_root, placed.lod_pixels, actual),
        None,
    );
    assert_eq!(world.get::<Mesh3d>(parked_draw).unwrap().id(), coarse);
    assert!(geometry.handle("sculpture", 1).is_none());

    geometry.configure_test_spatial_shadow(root, camera, replacement_sun, tick);
    geometry.update_test_demand(&projected);
    assert!(!coverage(&mut world, &geometry).ready);
    assert!(bind(&mut world, &mut geometry, &projected));
    assert_eq!(physical(&world), [fine, fine, fine, fine]);
    assert!(coverage(&mut world, &geometry).ready);
    assert_eq!(scan(&mut world, &mut geometry, &projected), (0, 0));

    let (replacement, new_generation) = geometry.publish_test_spatial_shadow(&mut meshes, slot, 1);
    assert_ne!(middle, replacement);
    assert_ne!(generation, new_generation);
    assert!(!bind(&mut world, &mut geometry, &projected));
    assert_eq!(scan(&mut world, &mut geometry, &projected), (1, 1));
    assert_eq!(physical(&world), [replacement, fine, fine, fine]);

    // Same owner and camera, but a withdrawn target must still detach.
    geometry.clear_test_spatial_shadow_target(slot);
    geometry.update_test_demand(&projected);
    assert!(bind(&mut world, &mut geometry, &projected));
    assert_eq!(physical(&world), [fine, fine, fine, fine]);
    geometry.flush().unwrap();
    let ledger = std::fs::read_to_string(log.path().join("meshes.csv")).unwrap();
    assert!(ledger.lines().any(|line| {
        line.contains(&format!(",shared_attach_group,sculpture,{generation},"))
            && line.contains(",shadow,shadow,")
    }));
    assert!(
        ledger
            .lines()
            .any(|line| line.contains(&format!(",shadow_retire,sculpture,{generation},")))
    );
    assert!(!ledger.lines().any(|line| line.contains(",request,")));
}
