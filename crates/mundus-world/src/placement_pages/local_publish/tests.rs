use mundus_vfs::publish_delta;

use super::persistent::{PackedPlacementSource, PlacementProjection, PlacementResolveBudget};
use super::*;
use crate::placement_overrides::{PlacementOverride, key};
use crate::{
    BaseAlpha, BaseGeometry, BaseObject, Pose, Primitive, SpawnPoint, WORLD_FORMAT_VERSION,
};

fn row(id: &str, x: f32) -> Placement {
    Placement {
        id: id.into(),
        base: "rock".into(),
        pose: Pose {
            translation: [x, 0., 1.],
            ..Pose::IDENTITY
        },
        marker: None,
        origin: None,
    }
}

fn records() -> (Arc<NativeWorld>, SpaceScene) {
    let world = NativeWorld::test_with_bases(
        crate::WorldIndex {
            id: "world".into(),
            version: crate::WORLD_INDEX_FORMAT_VERSION,
            record_bases: Vec::new(),
            representation: WorldRepresentation::Cooked,
            spaces: vec![Space {
                id: "coast".into(),
                scene: "world/coast.json".into(),
                bounds: Bounds {
                    min: [-2000.; 3],
                    max: [2000.; 3],
                },
            }],
            spawn: SpawnPoint {
                space: "coast".into(),
                pose: Pose::IDENTITY,
            },
            portals: vec![],
            meshes: vec![],
            textures: vec![],
        },
        vec![BaseObject {
            id: "rock".into(),
            geometry: BaseGeometry::Primitive {
                primitive: Primitive::Box { size: [1.; 3] },
            },
            color: [1.; 3],
            alpha: BaseAlpha::default(),
            normal_texture: None,
            metallic_roughness_texture: None,
            base_color_texture: None,
            lod_materials: Default::default(),
            origin: None,
        }],
    );
    let mut placements: Vec<_> = (0..=PAGE_ROWS)
        .map(|i| row(&format!("id-{i:04}"), 1.))
        .collect();
    placements.push(row("untouched", 770.));
    let scene = SpaceScene {
        version: WORLD_FORMAT_VERSION,
        space: "coast".into(),
        placements,
        terrain: None,
        terrain_pages: None,
        sun: None,
        water_surfaces: vec![],
        grass_patches: vec![],
    };
    (Arc::new(world), scene)
}

fn seed(root: &Path, world: &NativeWorld, scene: &SpaceScene) -> (Vfs, PathBuf) {
    seed_with_header(root, world.header(), world, scene)
}

#[test]
fn selected_graph_header_and_new_room_preserve_existing_room_authority() {
    use crate::{
        GraphPortal, GraphSceneSource, GraphSpace, Portal, PortalEndpoint, SpatialGraphBindings,
        SpatialGraphInputs, Sun,
    };
    use mundus_records::{SpaceKey, WorldKey};

    let temp = tempfile::tempdir().unwrap();
    let (fixture, courtyard) = records();
    let mut baseline = fixture.header().as_ref().clone();
    baseline.record_bases.clear();
    let baseline = Arc::new(baseline);
    let courtyard = SpaceScene {
        placements: Vec::new(),
        ..courtyard
    };
    let source_key = "private/world.json";
    let scene_key = "private/interior.json";
    let interior_bytes = encode(&SpaceScene {
        space: "authored-interior".into(),
        ..courtyard.clone()
    })
    .unwrap();
    let source = temp.path().join("source");
    for (key, bytes) in [
        (source_key, encode(baseline.as_ref()).unwrap()),
        (&baseline.spaces[0].scene, encode(&courtyard).unwrap()),
    ] {
        let file = source.join(key);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
    }
    let other = temp.path().join("other");
    fs::create_dir_all(other.join("private")).unwrap();
    fs::write(
        other.join(source_key),
        b"higher package with unrelated bytes",
    )
    .unwrap();
    fs::write(
        other.join(scene_key),
        b"higher package with unrelated scene bytes",
    )
    .unwrap();
    let house = temp.path().join("house");
    fs::create_dir_all(house.join("private")).unwrap();
    fs::write(house.join(scene_key), &interior_bytes).unwrap();
    let pack = |loose: &Path, name| {
        let path = temp.path().join(name);
        mundus_vfs::publish(&Vfs::new(vec![Mount::loose(loose).unwrap()]), &path).unwrap();
        Mount::packed(&path).unwrap()
    };
    let assets = Vfs::new(vec![
        pack(&source, "a"),
        pack(&house, "mod"),
        pack(&other, "b"),
    ]);
    let world_key: WorldKey = "fixture.native:0x1".parse().unwrap();
    let courtyard_key: SpaceKey = "fixture.native:0x2".parse().unwrap();
    let interior_key: SpaceKey = "fixture.mod:0x1".parse().unwrap();
    let empty_key: SpaceKey = "fixture.mod:0x3".parse().unwrap();
    let sun = Sun {
        direction: [0., -1., 0.],
        color: [1.; 3],
        illuminance: 100.,
        shadows: true,
        shadow_distance: 32.,
    };
    let graph = |extended| {
        let mut header = baseline.as_ref().clone();
        if extended {
            header.spaces.push(Space {
                id: "interior".into(),
                scene: "prepared-spaces/fixture-mod-1.json".into(),
                ..header.spaces[0].clone()
            });
            header.spaces.push(Space {
                id: "empty".into(),
                scene: "prepared-spaces/fixture-mod-3.json".into(),
                ..header.spaces[0].clone()
            });
            header.portals.push(Portal {
                id: "interior-door".to_owned(),
                a: PortalEndpoint {
                    space: "coast".into(),
                    pose: Pose::IDENTITY,
                },
                b: PortalEndpoint {
                    space: "interior".into(),
                    pose: Pose::IDENTITY,
                },
                frame_half_size: [1., 2.],
                half_size: [1., 2.],
            });
        }
        let header = Arc::new(header);
        let scopes = header.spaces.iter().zip([
            courtyard_key.clone(),
            interior_key.clone(),
            empty_key.clone(),
        ]);
        let spaces: Vec<GraphSpace> = scopes
            .map(|(space, key)| GraphSpace {
                provider: key.origin().clone(),
                key,
                room: space.id.clone(),
                label: if space.id == "interior" {
                    "authored-interior".into()
                } else {
                    space.id.clone()
                },
                environment: "fixture.native:0x5".parse().unwrap(),
                environment_provider: world_key.origin().clone(),
            })
            .collect();
        let space_owners = spaces
            .iter()
            .map(|space| (space.key.clone(), world_key.clone()))
            .collect();
        let bindings = SpatialGraphBindings::new(SpatialGraphInputs {
            world: world_key.clone(),
            provider: world_key.origin().clone(),
            source_key: source_key.into(),
            source_mount: 0,
            source_header: baseline.clone(),
            header: header.clone(),
            spaces,
            portals: extended
                .then(|| GraphPortal {
                    key: "fixture.mod:0x2".parse().unwrap(),
                    id: "interior-door".into(),
                    label: "Interior Door".into(),
                    provider: interior_key.origin().clone(),
                    ends: [courtyard_key.clone(), interior_key.clone()],
                    priority: 0,
                })
                .into_iter()
                .collect(),
            space_owners,
            sun: extended
                .then(|| ("coast".into(), Some(sun)))
                .into_iter()
                .collect(),
            scenes: extended
                .then(|| {
                    [
                        (
                            "interior".into(),
                            GraphSceneSource::Backed {
                                mount: 1,
                                key: scene_key.into(),
                                label: "authored-interior".into(),
                                fingerprint: ResourceFingerprint::from_bytes(&interior_bytes),
                            },
                        ),
                        ("empty".into(), GraphSceneSource::Empty),
                    ]
                })
                .into_iter()
                .flatten()
                .collect(),
        })
        .unwrap();
        Arc::new(
            NativeWorld::new_with_graph(
                header,
                baseline.clone(),
                Arc::default(),
                Arc::new(bindings),
            )
            .unwrap(),
        )
    };
    let cache = temp.path().join("cache");
    let original = PackedPlacementSource::load_prepared(&assets, 1 << 20, graph(false)).unwrap();
    let prior = original
        .resolve("coast", &assets, &cache, limits(1 << 20), || true)
        .unwrap();
    assert_eq!(prior.pages.sun(), None);
    let mut modified = PackedPlacementSource::load_prepared(&assets, 1 << 20, graph(true)).unwrap();
    let discovery = modified
        .discover_geometry_changes(1 << 20, || true)
        .unwrap();
    assert_eq!(
        discovery.changed_rooms,
        ["empty".to_owned(), "interior".to_owned()].into()
    );
    let current = modified
        .resolve("coast", &assets, &cache, limits(1 << 20), || true)
        .unwrap();
    assert_eq!(current.pages.sun(), Some(sun));
    assert_eq!(current.pages.read_metadata().unwrap().sun, Some(sun));
    assert_eq!(prior.pages.sun(), None);
    assert_eq!(
        current.pages.index_fingerprint(),
        prior.pages.index_fingerprint()
    );
    assert_eq!(current.geometry_key, prior.geometry_key);
    assert_eq!(current.locator_backing, prior.locator_backing);
    assert!(current.publication.is_none());
    let interior = modified
        .resolve("interior", &assets, &cache, limits(1 << 20), || true)
        .unwrap();
    assert_eq!(interior.pages.space().id, "interior");
    assert_eq!(interior.pages.placement_count(), 0);
    assert_eq!(
        interior.reads.canonical_scene_bytes,
        interior_bytes.len() as u64
    );
    assert_ne!(interior.geometry_key, prior.geometry_key);
    assert!(interior.publication.is_some());
    let warm = modified
        .resolve("interior", &assets, &cache, limits(1), || true)
        .unwrap();
    assert_eq!(warm.reads.canonical_scene_bytes, 0);
    assert!(warm.publication.is_none());
    let denied = modified
        .resolve(
            "interior",
            &assets,
            &temp.path().join("cold-denied"),
            limits(1),
            || true,
        )
        .err()
        .unwrap();
    assert!(matches!(denied, WorldError::ReadGrant { .. }));
    let empty = modified
        .resolve("empty", &assets, &cache, limits(1), || true)
        .unwrap();
    assert_eq!(empty.pages.placement_count(), 0);
    assert_eq!(empty.reads.canonical_scene_bytes, 0);

    // The projected graph still addresses its inherited canonical room at the
    // original public Scene key. Only the package-local interior is pinned.
    let replaced = SpaceScene {
        water_surfaces: vec![WaterSurface {
            id: "replacement-pool".into(),
            vertices: vec![[0., 0., 0.], [0., 0., 1.], [1., 0., 0.]],
            triangles: vec![[0, 1, 2]],
            color: [0.4; 3],
            opacity: 0.5,
            flow: [0.; 2],
            wave_scale: 1.,
        }],
        ..courtyard.clone()
    };
    let updated = assets.with_authored_mount(layer(
        &temp.path().join("public-canonical-replacement"),
        &[(&baseline.spaces[0].scene, encode(&replaced).unwrap())],
    ));
    let project = PackedPlacementSource::load_prepared(&updated, 1 << 20, graph(true)).unwrap();
    let replaced_room = project
        .resolve("coast", &updated, &cache, limits(1 << 20), || true)
        .unwrap();
    let accepted_environment = replaced_room.pages.read_metadata().unwrap();
    assert_eq!(accepted_environment.water_surfaces, replaced.water_surfaces);
    assert_eq!(accepted_environment.sun, Some(sun));
    assert_ne!(
        replaced_room.pages.index_fingerprint(),
        current.pages.index_fingerprint()
    );
    assert!(replaced_room.publication.is_some());
    let warm_replaced = project
        .resolve("coast", &updated, &cache, limits(0), || true)
        .unwrap();
    assert_eq!(warm_replaced.authority, replaced_room.authority);
    assert!(warm_replaced.publication.is_none());
}

#[test]
fn projected_transfer_changes_only_affected_cells_and_retains_previous_readers() {
    let temp = tempfile::tempdir().unwrap();
    let (fixture, courtyard) = records();
    let mut header = fixture.header().as_ref().clone();
    header.spaces.push(Space {
        id: "interior".into(),
        scene: "world/interior.json".into(),
        ..header.spaces[0].clone()
    });
    let world = Arc::new(NativeWorld::test_with_bases(
        header,
        fixture.bases().to_vec(),
    ));
    let interior = SpaceScene {
        space: "interior".into(),
        placements: vec![row("interior-stone", 3.)],
        ..courtyard.clone()
    };
    let loose = temp.path().join("loose");
    for (key, bytes) in [
        (
            crate::WORLD_INDEX_KEY,
            encode(world.header().as_ref()).unwrap(),
        ),
        (&world.spaces[0].scene, encode(&courtyard).unwrap()),
        (&world.spaces[1].scene, encode(&interior).unwrap()),
    ] {
        let file = loose.join(key);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
    }
    let mut write_page = |key: &str, bytes: &[u8]| {
        let file = loose.join(key);
        fs::create_dir_all(file.parent().unwrap())?;
        fs::write(file, bytes)
    };
    for (space, scene) in world.spaces.iter().zip([courtyard, interior]) {
        write_pages(
            scene,
            &world,
            space,
            &world.geometry_lookup(),
            &mut write_page,
        )
        .unwrap();
    }
    let pack_path = temp.path().join("pack");
    mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&loose).unwrap()]), &pack_path).unwrap();
    let assets = packed(&pack_path).unwrap();
    let cache = temp.path().join("cache");
    let resolve = |profile: &Arc<PlacementProjection>, space| {
        PackedPlacementSource::load_prepared(&assets, 1 << 20, world.clone())
            .unwrap()
            .with_projection(profile.clone())
            .with_lookup()
            .resolve(space, &assets, &cache, limits(1 << 21), || true)
            .unwrap()
    };
    let put = |placement: Placement| PlacementOverride::Put { placement };
    let mut courtyard_profile = PlacementProjection::new(&world);
    courtyard_profile
        .insert(&world, "coast", "id-0000", true, put(row("id-0000", 2.)))
        .unwrap();
    let courtyard_profile = Arc::new(courtyard_profile);
    let before = resolve(&courtyard_profile, "coast");
    resolve(&courtyard_profile, "interior");

    let moved_id = "placement-key-example";
    let mut moved_profile = PlacementProjection::new(&world);
    moved_profile
        .insert(
            &world,
            "coast",
            "id-0000",
            true,
            PlacementOverride::Remove {},
        )
        .unwrap();
    moved_profile
        .insert(&world, "interior", moved_id, false, put(row(moved_id, 10.)))
        .unwrap();
    let moved_profile = Arc::new(moved_profile);
    let moved_out = resolve(&moved_profile, "coast");
    let moved_in = resolve(&moved_profile, "interior");
    for result in [&moved_out, &moved_in] {
        assert_eq!(result.reads.canonical_scene_bytes, 0);
        assert!(result.reads.effective_page_bytes > 0);
        assert!(
            result
                .page_changes
                .iter()
                .all(|change| change.id.cell == [0, 0])
        );
    }
    assert_eq!(moved_out.page_changes.len(), 2);
    assert_eq!(moved_out.page_changes[1].id.shard, 1);
    assert!(moved_out.page_changes[1].after.is_none());
    assert_eq!(moved_in.page_changes.len(), 1);
    assert_eq!(moved_in.page_changes[0].after.as_ref().unwrap().rows, 2);
    assert_eq!(
        moved_out.pages.placement_count() + 1,
        before.pages.placement_count()
    );

    let lookup = |result: &persistent::ResolvedPlacements, id| {
        let result = result
            .open_lookup(1 << 20)
            .unwrap()
            .unwrap()
            .prepare(id)
            .unwrap()
            .read(0)
            .unwrap();
        assert_eq!(result.read_bytes, 0);
        result.outcome
    };
    assert_eq!(
        lookup(&before, "id-0000"),
        crate::PlacementLookupOutcome::Found(row("id-0000", 2.))
    );
    assert_eq!(
        lookup(&moved_out, "id-0000"),
        crate::PlacementLookupOutcome::Removed
    );
    assert_eq!(
        lookup(&moved_in, moved_id),
        crate::PlacementLookupOutcome::Found(row(moved_id, 10.))
    );
    for space in ["coast", "interior"] {
        let warm = resolve(&moved_profile, space);
        assert!(warm.publication.is_none());
        assert!(warm.page_changes.is_empty());
        assert_eq!(warm.reads.effective_page_bytes, 0);
    }

    let restored = resolve(&courtyard_profile, "coast");
    assert_eq!(
        restored.pages.index_fingerprint(),
        before.pages.index_fingerprint()
    );
    // Disabling the move leaves the destination unselected. The ordinary
    // reader uses the authored pack, even while the old private reader lives.
    assert_eq!(courtyard_profile.spaces().collect::<Vec<_>>(), ["coast"],);
    let original_destination = PlacementPages::read(&assets, world.clone(), "interior").unwrap();
    assert_eq!(original_destination.placement_count(), 1);
    assert_eq!(
        original_destination
            .read_page(original_destination.pages()[0].id)
            .unwrap(),
        vec![row("interior-stone", 3.)],
    );
    assert_eq!(moved_in.pages.placement_count(), 2);
    assert_eq!(
        resolve(&courtyard_profile, "interior")
            .pages
            .placement_count(),
        1
    );
}

fn seed_with_header(
    root: &Path,
    header: &WorldIndex,
    world: &NativeWorld,
    scene: &SpaceScene,
) -> (Vfs, PathBuf) {
    let loose = root.join("loose");
    let mut write = |key: &str, bytes: &[u8]| {
        let path = loose.join(key);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, bytes)
    };
    write(crate::WORLD_INDEX_KEY, &encode(header).unwrap()).unwrap();
    write(&world.spaces[0].scene, &encode(scene).unwrap()).unwrap();
    write_pages(
        scene.clone(),
        world,
        &world.spaces[0],
        &world.geometry_lookup(),
        &mut write,
    )
    .unwrap();
    let staged = Vfs::new(vec![Mount::loose(&loose).unwrap()]);
    let base = root.join("assets");
    let pack = root.join("pages");
    mundus_vfs::publish(&staged, &base).unwrap();
    mundus_vfs::publish(&staged, &pack).unwrap();
    (packed(&base).unwrap(), pack)
}

#[test]
fn prepared_placement_source_authenticates_the_header_before_appended_descriptors() {
    let (fixture, _) = records();
    let mut source = fixture.header().as_ref().clone();
    source.record_bases.clear();
    let source = Arc::new(source);
    let dir = tempfile::tempdir().unwrap();
    let loose = dir.path().join("source");
    let file = loose.join(crate::WORLD_INDEX_KEY);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, encode(source.as_ref()).unwrap()).unwrap();
    let pack_path = dir.path().join("pack");
    let vfs = Vfs::new(vec![Mount::loose(&loose).unwrap()]);
    mundus_vfs::publish(&vfs, &pack_path).unwrap();
    let assets = packed(&pack_path).unwrap();

    let mut effective = source.as_ref().clone();
    effective.textures.push(crate::TextureAsset {
        id: "shared".into(),
        key: "textures/shared.rgba8".into(),
        format: crate::TextureFormat::BaseColorSrgb,
        width: 1,
        height: 1,
    });
    let effective = Arc::new(effective);
    let world = Arc::new(
        NativeWorld::new_with_source(effective.clone(), source.clone(), Arc::default()).unwrap(),
    );
    assert!(PackedPlacementSource::load_prepared(&assets, 1 << 20, world).is_ok());

    let wrong = Arc::new(NativeWorld::new(effective, Arc::default()).unwrap());
    assert!(PackedPlacementSource::load_prepared(&assets, 1 << 20, wrong).is_err());
}

fn mods(root: &Path, edits: Vec<(&str, PlacementOverride)>) -> (Vfs, BTreeSet<String>) {
    let mut ids = BTreeSet::new();
    for (id, op) in edits {
        let path = root.join(key("world", "coast", id).unwrap());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, op.into_bytes("world", "coast", id).unwrap()).unwrap();
        ids.insert(id.into());
    }
    (Vfs::new(vec![Mount::loose(root).unwrap()]), ids)
}

fn source(mounts: u64) -> PlacementSource {
    PlacementSource { base: 1, mounts }
}

fn budget(read_body_bytes: u64) -> PlacementPublishBudget {
    PlacementPublishBudget {
        read_body_bytes,
        staged_bytes: 1 << 20,
        published_bytes: 1 << 21,
    }
}

#[test]
fn packed_projection_rebuilds_stale_geometry_and_reuses_color_only_backing() {
    let temp = tempfile::tempdir().unwrap();
    let (world, scene) = records();
    let (assets, _) = seed(temp.path(), &world, &scene);
    let directory = temp.path().join("projected");
    let budget = PlacementResolveBudget {
        source_bytes: 2 << 20,
        metadata_bytes: 1 << 20,
        staged_bytes: 2 << 20,
        published_bytes: 4 << 20,
        max_placements: 2048,
        max_override_ids: 100,
    };
    let placement = row("id-0000", 1.);
    let page = PlacementPageId {
        cell: placement_cell(&placement),
        shard: 0,
    };
    let mut changed = (*world).clone();
    changed.test_edit(|_, bases| {
        bases[0].geometry = BaseGeometry::Primitive {
            primitive: Primitive::Box { size: [4., 1., 1.] },
        }
    });
    let resolve = |world| {
        let mut source = PackedPlacementSource::load_prepared(&assets, 1 << 20, Arc::new(world))
            .unwrap()
            .with_lookup();
        let changed = source
            .discover_geometry_changes(budget.metadata_bytes, || true)
            .unwrap();
        assert!(
            changed
                .changed_rooms
                .iter()
                .map(String::as_str)
                .eq(["coast"])
        );
        source
            .resolve("coast", &assets, &directory, budget, || true)
            .unwrap()
    };
    let rebuilt = resolve(changed.clone());
    assert_eq!(rebuilt.pages.descriptor(page).unwrap().bounds.min[0], -1.);
    assert!(rebuilt.reads.canonical_scene_bytes > 0);
    assert!(rebuilt.publication.is_some());

    changed.test_edit(|_, bases| bases[0].color = [0.2; 3]);
    let reused = resolve(changed.clone());
    assert_eq!(
        reused.pages.index_fingerprint(),
        rebuilt.pages.index_fingerprint()
    );
    assert_eq!(reused.authority, rebuilt.authority);
    assert_eq!(reused.reads.canonical_scene_bytes, 0);
    assert!(reused.publication.is_none());

    changed.test_edit(|_, bases| bases[0].origin = Some("inspection provenance".into()));
    let provenance = layer(
        &temp.path().join("provenance"),
        &[(
            crate::WORLD_INDEX_KEY,
            encode(changed.header().as_ref()).unwrap(),
        )],
    );
    let with_origin = Vfs::new(vec![
        Mount::packed(&temp.path().join("assets")).unwrap(),
        provenance,
    ]);
    let mut source =
        PackedPlacementSource::load_prepared(&with_origin, 1 << 20, Arc::new(changed)).unwrap();
    source
        .discover_geometry_changes(budget.metadata_bytes, || true)
        .unwrap();
    let after_origin = source
        .resolve("coast", &with_origin, &directory, budget, || true)
        .unwrap();
    assert_eq!(after_origin.authority, rebuilt.authority);
    assert_eq!(after_origin.geometry_key, rebuilt.geometry_key);
    assert_eq!(after_origin.locator_backing, rebuilt.locator_backing);
    assert!(after_origin.publication.is_none());
}

fn load_test_world(
    assets: &Vfs,
    max_world_bytes: u64,
) -> Result<PackedPlacementSource, WorldError> {
    PackedPlacementSource::load_with_native(assets, max_world_bytes, |header| {
        Ok(Arc::new(NativeWorld::test_with_bases(
            (**header).clone(),
            records().0.bases().to_vec(),
        )))
    })
}

#[test]
fn local_pages_move_restripe_restore_and_keep_source_owners_separate() {
    let temp = tempfile::tempdir().unwrap();
    let (world, scene) = records();
    let (assets, directory) = seed(temp.path(), &world, &scene);
    let resolver = ResidentPlacementOverrides::new(&world, &scene, 1).unwrap();
    let mut owner =
        PlacementPagePublisher::open(&assets, &directory, world.clone(), resolver, u64::MAX)
            .unwrap();
    let old = owner.pages().clone();
    let id = PlacementPageId {
        cell: [0, 0],
        shard: 0,
    };
    let retired = PlacementPageId {
        cell: [0, 0],
        shard: 1,
    };
    let read = old.descriptor(id).unwrap().byte_len() + old.descriptor(retired).unwrap().byte_len();
    let (overrides, ids) = mods(
        &temp.path().join("mod"),
        vec![(
            "id-0000",
            PlacementOverride::Put {
                placement: row("id-0000", -520.),
            },
        )],
    );
    let plan = owner
        .overrides()
        .prepare(&overrides, &ids, source(1), u64::MAX)
        .unwrap();
    assert!(owner.publish(plan, || source(1), budget(read - 1)).is_err());
    assert_eq!(
        owner.overrides().effective("id-0000"),
        Some(&row("id-0000", 1.))
    );
    let plan = owner
        .overrides()
        .prepare(&overrides, &ids, source(1), u64::MAX)
        .unwrap();
    let (delta, stats) = owner.publish(plan, || source(1), budget(read)).unwrap();
    assert_eq!(delta.changes[0].old_cell(), Some([0, 0]));
    assert_eq!(delta.changes[0].new_cell(), Some([-3, 0]));
    assert_eq!(stats.removed_entries, 1);
    let new = owner.pages().clone();
    assert!(new.read_page(retired).is_err());
    assert_eq!(old.read_page(retired).unwrap().len(), 1);
    assert!(
        packed(&directory)
            .unwrap()
            .resource_fingerprint(&old.page_key(retired), 0)
            .is_err()
    );
    let stale = new
        .source()
        .0
        .resource_fingerprint(&new.page_key(id), 0)
        .unwrap()
        .fingerprint;
    assert_ne!(new.page_fingerprint(id, 0).unwrap().fingerprint, stale);
    assert_eq!(old.page_fingerprint(id, 0).unwrap().fingerprint, stale);
    assert_eq!(new.read_page(id).unwrap()[0].id, "id-0001");
    // Restart reconstructs current mod winners from the canonical scene before verifying pages.
    let mut reopened = ResidentPlacementOverrides::new(&world, &scene, 1).unwrap();
    let plan = reopened
        .prepare(&overrides, &ids, source(1), u64::MAX)
        .unwrap();
    reopened.apply(plan, source(1)).unwrap();
    let mut reopened =
        PlacementPagePublisher::open(&assets, &directory, world.clone(), reopened, u64::MAX)
            .unwrap();
    let plan = reopened
        .overrides()
        .prepare(&Vfs::new(vec![]), &BTreeSet::new(), source(2), 0)
        .unwrap();
    reopened
        .publish(plan, || source(2), budget(u64::MAX))
        .unwrap();
    assert_eq!(reopened.pages().index_fingerprint, old.index_fingerprint);
    assert_eq!(
        reopened
            .pages()
            .page_fingerprint(retired, 0)
            .unwrap()
            .fingerprint,
        old.page_fingerprint(retired, 0).unwrap().fingerprint
    );
}

#[test]
fn local_pages_zero_row_cut_stales_competing_writer_without_advancing_its_resolver() {
    let temp = tempfile::tempdir().unwrap();
    let (world, scene) = records();
    let (assets, directory) = seed(temp.path(), &world, &scene);
    let open = || {
        PlacementPagePublisher::open(
            &assets,
            &directory,
            world.clone(),
            ResidentPlacementOverrides::new(&world, &scene, 1).unwrap(),
            u64::MAX,
        )
        .unwrap()
    };
    let (mut a, mut b) = (open(), open());
    let old = a.pages().clone();
    let (vfs, ids) = mods(
        &temp.path().join("mod"),
        vec![("absent", PlacementOverride::Remove {})],
    );
    let prep = |owner: &PlacementPagePublisher<'_>| {
        owner
            .overrides()
            .prepare(&vfs, &ids, source(1), u64::MAX)
            .unwrap()
    };
    let (pa, pb) = (prep(&a), prep(&b));
    assert!(
        a.publish(pa, || source(1), budget(0))
            .unwrap()
            .0
            .changes
            .is_empty()
    );
    assert_eq!(a.pages().index_fingerprint, old.index_fingerprint);
    assert!(
        matches!(b.publish(pb,||source(1),budget(0)),Err(WorldError::Io{source,..}) if source.kind()==io::ErrorKind::WouldBlock)
    );
    assert!(b.overrides().winner_fingerprint("absent").is_none());
    assert!(a.overrides().winner_fingerprint("absent").is_some());
    assert_eq!(
        b.pages().read_page(old.pages()[0].id).unwrap(),
        old.read_page(old.pages()[0].id).unwrap()
    );
}

#[test]
fn local_pages_last_removal_checks_source_again_at_the_publication_cut() {
    use std::cell::Cell;

    let temp = tempfile::tempdir().unwrap();
    let (world, mut scene) = records();
    scene.placements = vec![row("solo", -2.)];
    let (assets, directory) = seed(temp.path(), &world, &scene);
    let mut foreign = scene.clone();
    foreign.placements[0].origin = Some("other source".into());
    let wrong = ResidentPlacementOverrides::new(&world, &foreign, 1).unwrap();
    assert!(
        PlacementPagePublisher::open(&assets, &directory, world.clone(), wrong, u64::MAX).is_err()
    );
    let resolver = ResidentPlacementOverrides::new(&world, &scene, 1).unwrap();
    let mut owner =
        PlacementPagePublisher::open(&assets, &directory, world.clone(), resolver, u64::MAX)
            .unwrap();
    let old = owner.pages().clone();
    let (vfs, ids) = mods(
        &temp.path().join("mod"),
        vec![("solo", PlacementOverride::Remove {})],
    );
    let prepare = |p: &PlacementPagePublisher<'_>| {
        p.overrides()
            .prepare(&vfs, &ids, source(1), u64::MAX)
            .unwrap()
    };
    let first = prepare(&owner);
    let checked = Cell::new(false);
    assert!(
        owner
            .publish(
                first,
                || if checked.replace(true) {
                    source(2)
                } else {
                    source(1)
                },
                budget(u64::MAX)
            )
            .is_err()
    );
    assert!(owner.overrides().effective("solo").is_some());
    assert!(
        packed(&directory)
            .unwrap()
            .resource_fingerprint(&owner_key(&old), 0)
            .is_err()
    );
    let retry = prepare(&owner);
    owner
        .publish(retry, || source(1), budget(u64::MAX))
        .unwrap();
    assert_eq!(owner.pages().placement_count(), 0);
    assert!(owner.pages().pages().is_empty());
    assert_eq!(old.read_page(old.pages()[0].id).unwrap(), scene.placements);
}

fn ordinary(root: &Path, world: &NativeWorld, scene: &SpaceScene) -> Vfs {
    let src = root.join("loose");
    for (key, bytes) in [
        (
            crate::WORLD_INDEX_KEY,
            encode(world.header().as_ref()).unwrap(),
        ),
        (&world.spaces[0].scene, encode(scene).unwrap()),
    ] {
        let path = src.join(key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let out = root.join("pack");
    mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&src).unwrap()]), &out).unwrap();
    packed(&out).unwrap()
}

fn mod_mount(root: &Path, id: &str, action: PlacementOverride) -> Mount {
    let (loose, _) = mods(&root.join("loose"), vec![(id, action)]);
    let pack = root.join("pack");
    mundus_vfs::publish(&loose, &pack).unwrap();
    Mount::packed(&pack).unwrap()
}

fn layer(root: &Path, entries: &[(&str, Vec<u8>)]) -> Mount {
    let src = root.join("loose");
    for (key, bytes) in entries {
        let path = src.join(key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let out = root.join("pack");
    mundus_vfs::publish(&Vfs::new(vec![Mount::loose(&src).unwrap()]), &out).unwrap();
    Mount::packed(&out).unwrap()
}

#[test]
fn persistent_pages_new_scene_supersedes_lower_environment_and_honors_explicit_environment() {
    let temp = tempfile::tempdir().unwrap();
    let (world, mut scene) = records();
    scene.placements.truncate(2);
    scene.water_surfaces.push(WaterSurface {
        id: "pool".into(),
        vertices: vec![[0., 0., 0.], [0., 0., 1.], [1., 0., 0.]],
        triangles: vec![[0, 1, 2]],
        color: [0.4; 3],
        opacity: 0.5,
        flow: [0., 0.],
        wave_scale: 1.,
    });
    let (base, _) = seed(temp.path(), &world, &scene);
    let low = Mount::packed(&temp.path().join("assets")).unwrap();
    let prefix = space_prefix(&world.id, &scene.space);
    let index = index_key(&prefix);
    let environment = environment_key(&prefix);
    let path = &world.spaces[0].scene;
    scene.water_surfaces.clear();
    let top = layer(
        &temp.path().join("scene-only"),
        &[(path, encode(&scene).unwrap())],
    );
    let src = Vfs::new(vec![low.clone(), top.clone()]);
    let cache = temp.path().join("cache");
    for bytes in [1 << 20, 0] {
        let run = load_test_world(&src, 1 << 20)
            .unwrap()
            .resolve("coast", &src, &cache, limits(bytes), || true)
            .unwrap();
        assert!(run.pages.read_metadata().unwrap().water_surfaces.is_empty());
        assert_eq!(run.publication.is_none(), bytes == 0);
    }
    for (name, resource) in [("explicit-index", &index), ("explicit-body", &environment)] {
        let bad = layer(
            &temp.path().join(name),
            &[(resource, base.read(resource).unwrap())],
        );
        let mounts = Vfs::new(vec![low.clone(), top.clone(), bad]);
        let loaded = load_test_world(&mounts, 1 << 20).unwrap();
        for directory in [cache.clone(), temp.path().join(format!("cold-{name}"))] {
            assert!(
                loaded
                    .resolve("coast", &mounts, &directory, limits(1 << 20), || true)
                    .is_err()
            );
        }
    }
    // A current index that declares no environment does not reference the inherited body.
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&base.read(&index).unwrap()).unwrap();
    metadata["environment"] = serde_json::Value::Null;
    let high = layer(
        &temp.path().join("current-index"),
        &[(&index, serde_json::to_vec_pretty(&metadata).unwrap())],
    );
    let mounts = Vfs::new(vec![low.clone(), top, high]);
    let current = load_test_world(&mounts, 1 << 20)
        .unwrap()
        .resolve("coast", &mounts, &cache, limits(0), || true)
        .unwrap();
    assert!(
        current
            .pages
            .read_metadata()
            .unwrap()
            .water_surfaces
            .is_empty()
    );
    let same = layer(
        &temp.path().join("same-layer"),
        &[
            (path, encode(&scene).unwrap()),
            (&environment, base.read(&environment).unwrap()),
        ],
    );
    let mounts = Vfs::new(vec![low, same]);
    assert!(
        load_test_world(&mounts, 1 << 20)
            .unwrap()
            .resolve("coast", &mounts, &cache, limits(0), || true)
            .is_err()
    );
}

fn limits(bytes: u64) -> PlacementResolveBudget {
    PlacementResolveBudget {
        source_bytes: bytes,
        metadata_bytes: 1 << 21,
        staged_bytes: 1 << 22,
        published_bytes: 1 << 23,
        max_placements: 2048,
        max_override_ids: 100,
    }
}

#[test]
fn explicit_cooked_index_and_page_require_canonical_parent_before_handoff() {
    let temp = tempfile::tempdir().unwrap();
    let (world, mut scene) = records();
    scene.placements.truncate(2);
    let base_path = temp.path().join("ordinary");
    let base = ordinary(&base_path, &world, &scene);
    let source = load_test_world(&base, 1 << 20).unwrap();
    let cache = temp.path().join("cache");
    let original = source
        .resolve("coast", &base, &cache, limits(1 << 20), || true)
        .unwrap();
    let id = original.pages.pages()[0].id;
    let prefix = space_prefix(&world.id, "coast");
    let index = index_key(&prefix);
    let body = page_key(&prefix, id);
    let index_bytes = original.pages.bodies.read(&index).unwrap();
    let body_bytes = original.pages.bodies.read(&body).unwrap();
    let physical_base = Mount::packed(&base_path.join("pack")).unwrap();
    let good = Vfs::new(vec![
        physical_base.clone(),
        layer(
            &temp.path().join("equivalent"),
            &[(&index, index_bytes.clone()), (&body, body_bytes)],
        ),
    ]);
    let scope = BTreeSet::from([index.clone(), body.clone()]);
    let good_source = load_test_world(&good, 1 << 20).unwrap();
    let unchanged = good_source
        .resolve_with_cooked_candidates("coast", &good, &cache, limits(0), &scope, || true)
        .expect(
            "an equivalent late index must reuse the checked canonical cache at zero source grant",
        );
    assert_eq!(unchanged.authority, original.authority);
    assert_eq!(unchanged.reads.canonical_scene_bytes, 0);
    assert!(unchanged.publication.is_none());
    let mut alternative: serde_json::Value = serde_json::from_slice(&index_bytes).unwrap();
    alternative["placement_count"] = serde_json::json!(1);
    let stale_index = layer(
        &temp.path().join("stale-index"),
        &[(&index, serde_json::to_vec_pretty(&alternative).unwrap())],
    );
    let stale_body = layer(
        &temp.path().join("stale-body"),
        &[(&body, b"wrong body".to_vec())],
    );
    for (key, mount) in [(index, stale_index), (body, stale_body)] {
        let inputs = Vfs::new(vec![physical_base.clone(), mount]);
        let source = load_test_world(&inputs, 1 << 20).unwrap();
        let scope = BTreeSet::from([key]);
        for directory in [&cache, &temp.path().join("cold-rejected")] {
            assert!(
                source
                    .resolve_with_cooked_candidates(
                        "coast",
                        &inputs,
                        directory,
                        limits(1 << 20),
                        &scope,
                        || true
                    )
                    .is_err()
            );
        }
    }
    let again = good_source
        .resolve_with_cooked_candidates("coast", &good, &cache, limits(0), &scope, || true)
        .unwrap();
    assert!(again.publication.is_none());
}

#[test]
fn unpaged_canonical_geometry_revalidates_bases_hidden_by_removal() {
    let temp = tempfile::tempdir().unwrap();
    let (world, mut scene) = records();
    scene.placements.truncate(1);
    let assets = ordinary(&temp.path().join("source"), &world, &scene);
    let overrides = Vfs::new(vec![mod_mount(
        &temp.path().join("mod"),
        &scene.placements[0].id,
        PlacementOverride::Remove {},
    )]);
    let store = temp.path().join("cache");
    let resolve = |world| {
        PackedPlacementSource::load_prepared(&assets, 1 << 20, world)
            .unwrap()
            .resolve("coast", &overrides, &store, limits(1 << 20), || true)
            .unwrap()
    };
    let before = resolve(world.clone());
    assert_eq!(before.pages.placement_count(), 0);
    let mut changed = (*world).clone();
    changed.test_edit(|_, bases| {
        bases[0].geometry = BaseGeometry::Primitive {
            primitive: Primitive::Box { size: [4., 1., 1.] },
        };
    });
    let after = resolve(Arc::new(changed));
    assert_eq!(after.pages.placement_count(), 0);
    assert!(after.reads.repaired && after.reads.canonical_scene_bytes > 0);
    assert_ne!(before.authority, after.authority);
}

#[test]
fn persistent_pages_cold_from_ordinary_source_and_warm_local_mod_restoration() {
    let temp = tempfile::tempdir().unwrap();
    let (world, mut scene) = records();
    scene.water_surfaces.push(WaterSurface {
        id: "pool".into(),
        vertices: vec![[0., 0., 0.], [0., 0., 1.], [1., 0., 0.]],
        triangles: vec![[0, 1, 2]],
        color: [0.1; 3],
        opacity: 0.7,
        flow: [0.; 2],
        wave_scale: 1.,
    });
    let assets = ordinary(&temp.path().join("source"), &world, &scene);
    let root = temp.path().join("cache");
    let source = load_test_world(&assets, 1 << 18).unwrap();
    let base = source
        .resolve("coast", &assets, &root, limits(1 << 21), || true)
        .unwrap();
    assert!(base.reads.canonical_scene_bytes > 0);
    let stats = base.publication.as_ref().unwrap();
    let logical_bytes: u64 = base
        .pages
        .bodies
        .keys()
        .unwrap()
        .iter()
        .map(|key| base.pages.bodies.resource_len(key).unwrap())
        .sum();
    let shared_bytes = base.pages.index_fingerprint().len
        + base
            .pages
            .pages()
            .iter()
            .map(PlacementPage::byte_len)
            .sum::<u64>();
    assert_eq!(stats.entries.written_bytes + shared_bytes, logical_bytes);
    let mut exact_grant = limits(1 << 21);
    exact_grant.staged_bytes = stats.entries.written_bytes;
    exact_grant.published_bytes = stats.entries.written_bytes + stats.catalog_bytes;
    let independently_seeded = source
        .resolve(
            "coast",
            &assets,
            &temp.path().join("tight-cache"),
            exact_grant,
            || true,
        )
        .unwrap();
    assert_eq!(independently_seeded.authority, base.authority);
    assert_eq!(
        base.pages.read_metadata().unwrap().water_surfaces,
        scene.water_surfaces
    );
    let restart = load_test_world(&assets, 1 << 18).unwrap();
    let warm = restart
        .resolve("coast", &assets, &root, limits(0), || true)
        .unwrap();
    assert_eq!(warm.authority, base.authority);
    assert_eq!(
        warm.pages.index_fingerprint(),
        base.pages.index_fingerprint()
    );
    assert!(warm.publication.is_none() && warm.reads.metadata_bytes > 0);

    let lower = mod_mount(
        &temp.path().join("lower"),
        "id-0000",
        PlacementOverride::Put {
            placement: row("id-0000", -520.),
        },
    );
    let upper = mod_mount(
        &temp.path().join("upper"),
        "id-0000",
        PlacementOverride::Remove {},
    );
    let lower_only = Vfs::new(vec![lower.clone()]);
    let moved = restart
        .resolve("coast", &lower_only, &root, limits(1 << 21), || true)
        .unwrap();
    assert_ne!(moved.authority, base.authority);
    assert_eq!(moved.reads.canonical_scene_bytes, 0);
    let old_home = PlacementPageId {
        cell: [0, 0],
        shard: 0,
    };
    let tail = PlacementPageId {
        cell: [0, 0],
        shard: 1,
    };
    assert_eq!(
        moved.reads.canonical_page_bytes,
        base.pages.descriptor(old_home).unwrap().byte_len()
    );
    assert_eq!(
        moved.reads.effective_page_bytes,
        base.pages.descriptor(old_home).unwrap().byte_len()
            + base.pages.descriptor(tail).unwrap().byte_len()
    );
    let moved_id = PlacementPageId {
        cell: [-3, 0],
        shard: 0,
    };
    assert_eq!(
        moved.pages.read_page(moved_id).unwrap(),
        vec![row("id-0000", -520.)]
    );
    let all = Vfs::new(vec![lower, upper]);
    let removed = restart
        .resolve("coast", &all, &root, limits(1 << 21), || true)
        .unwrap();
    assert!(removed.pages.read_page(moved_id).is_err());
    assert_eq!(removed.reads.canonical_page_bytes, 0);
    let lower_again = restart
        .resolve("coast", &lower_only, &root, limits(1 << 21), || true)
        .unwrap();
    assert_eq!(lower_again.authority, moved.authority);
    let restored = restart
        .resolve("coast", &assets, &root, limits(1 << 21), || true)
        .unwrap();
    assert_eq!(restored.authority, base.authority);
    assert_eq!(
        restored.pages.read_page(tail).unwrap(),
        base.pages.read_page(tail).unwrap()
    );
    assert!(
        restart
            .resolve("coast", &assets, &root, limits(0), || true)
            .unwrap()
            .publication
            .is_none()
    );
}

#[test]
fn persistent_pages_source_change_rejects_old_namespace_and_stale_writer_loses_cas() {
    use std::cell::Cell;
    let temp = tempfile::tempdir().unwrap();
    let (world, mut scene) = records();
    scene.placements = vec![row("one", 1.)];
    let assets = ordinary(&temp.path().join("first"), &world, &scene);
    let source = load_test_world(&assets, 1 << 18).unwrap();
    let root = temp.path().join("cache");
    let existing = source
        .resolve("coast", &assets, &root, limits(1 << 21), || true)
        .unwrap();
    let a = Vfs::new(vec![mod_mount(
        &temp.path().join("a"),
        "one",
        PlacementOverride::Remove {},
    )]);
    let b = Vfs::new(vec![mod_mount(
        &temp.path().join("b"),
        "two",
        PlacementOverride::Put {
            placement: row("two", 800.),
        },
    )]);
    let calls = Cell::new(0);
    let rejected = source.resolve("coast", &a, &root, limits(1 << 21), || {
        calls.set(calls.get() + 1);
        if calls.get() == 2 {
            source
                .resolve("coast", &b, &root, limits(1 << 21), || true)
                .unwrap();
        }
        true
    });
    assert!(
        matches!(rejected,Err(WorldError::Io{source,..}) if source.kind()==io::ErrorKind::WouldBlock)
    );
    assert_eq!(
        source
            .resolve("coast", &b, &root, limits(0), || true)
            .unwrap()
            .pages
            .placement_count(),
        2
    );
    assert_eq!(existing.pages.placement_count(), 1);
    scene.placements[0] = row("one", -500.);
    let assets2 = ordinary(&temp.path().join("second"), &world, &scene);
    let newer = load_test_world(&assets2, 1 << 18).unwrap();
    assert!(
        newer
            .resolve("coast", &assets2, &root, limits(0), || true)
            .is_err()
    );
    assert!(
        source
            .resolve("coast", &a, &root, limits(1 << 21), || false)
            .is_err()
    );
    let new = newer
        .resolve("coast", &assets2, &root, limits(1 << 21), || true)
        .unwrap();
    assert_ne!(new.authority, existing.authority);
    assert_eq!(
        new.pages
            .read_page(PlacementPageId {
                cell: [-2, 0],
                shard: 0
            })
            .unwrap(),
        scene.placements
    );
}

#[test]
fn persistent_pages_private_repair_reauthenticates_mods_and_loses_stale_cas() {
    use std::cell::Cell;
    let temp = tempfile::tempdir().unwrap();
    let (world, mut scene) = records();
    scene.placements = vec![row("one", 1.)];
    let assets = ordinary(&temp.path().join("authored"), &world, &scene);
    let source = load_test_world(&assets, 1 << 18).unwrap();
    let cache = temp.path().join("cache");
    let prior = source
        .resolve("coast", &assets, &cache, limits(1 << 20), || true)
        .unwrap();
    let directory = fs::read_dir(&cache)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let old = packed(&directory).unwrap();
    let prefix = space_prefix(&world.id, "coast");
    let state = format!("{prefix}/state.json");
    let obsolete = format!("{prefix}/obsolete-derived");
    let unrelated = "unrelated/product";
    let mut document: serde_json::Value =
        serde_json::from_slice(&old.read(&state).unwrap()).unwrap();
    document["version"] = 0.into();
    let invalid_state = serde_json::to_vec(&document).unwrap();
    let bad = layer(
        &temp.path().join("obsolete"),
        &[
            (&state, invalid_state.clone()),
            (&obsolete, vec![1]),
            (unrelated, vec![2]),
        ],
    );
    publish_delta(
        &Vfs::new(vec![bad]),
        &directory,
        DeltaPublication {
            marker: &state,
            expected_marker: Some(old.resource_fingerprint(&state, 0).unwrap().fingerprint),
            changed: &[&state, &obsolete, unrelated],
            removed: &[],
            aliases: &[],
            max_written_bytes: 1 << 20,
        },
    )
    .unwrap();
    let removed = Vfs::new(vec![mod_mount(
        &temp.path().join("remove"),
        "one",
        PlacementOverride::Remove {},
    )]);
    assert!(matches!(
        source.resolve("coast", &removed, &cache, limits(0), || true),
        Err(WorldError::ReadGrant { .. })
    ));
    let malformed_mod = Vfs::new(vec![layer(
        &temp.path().join("malformed"),
        &[(
            &key(&world.id, "coast", "one").unwrap(),
            b"invalid json".to_vec(),
        )],
    )]);
    assert!(
        source
            .resolve("coast", &malformed_mod, &cache, limits(1 << 20), || true)
            .is_err()
    );
    assert_eq!(
        packed(&directory).unwrap().read(&state).unwrap(),
        invalid_state
    );
    let calls = Cell::new(0);
    let stale = source.resolve("coast", &assets, &cache, limits(1 << 20), || {
        calls.set(calls.get() + 1);
        if calls.get() == 3 {
            let winner = source
                .resolve("coast", &removed, &cache, limits(1 << 20), || true)
                .unwrap();
            assert!(winner.reads.repaired && winner.reads.canonical_scene_bytes > 0);
            assert_eq!(winner.pages.placement_count(), 0);
        }
        true
    });
    assert!(
        matches!(stale, Err(WorldError::Io {source,..}) if source.kind() == io::ErrorKind::WouldBlock)
    );
    let now = packed(&directory).unwrap();
    assert_eq!(now.read(unrelated).unwrap(), vec![2]);
    assert_eq!(
        now.read(&obsolete).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    let restart = source
        .resolve("coast", &removed, &cache, limits(0), || true)
        .unwrap();
    assert_eq!(restart.pages.placement_count(), 0);
    assert!(restart.publication.is_none() && !restart.reads.repaired);
    assert_eq!(
        prior.pages.read_page(prior.pages.pages()[0].id).unwrap(),
        scene.placements
    );
}

#[test]
fn persistent_pages_private_repair_uses_catalog_checked_marker_absence() {
    let temp = tempfile::tempdir().unwrap();
    let (world, mut scene) = records();
    scene.placements = vec![row("one", 1.)];
    let assets = ordinary(&temp.path().join("authored"), &world, &scene);
    let source = load_test_world(&assets, 1 << 18).unwrap();
    let cache = temp.path().join("cache");
    let old = source
        .resolve("coast", &assets, &cache, limits(1 << 20), || true)
        .unwrap();
    let directory = fs::read_dir(&cache)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let orphan = format!("{}/orphan", space_prefix(&world.id, "coast"));
    let unrelated = "other-space/receipt";
    let staged = Vfs::new(vec![layer(
        &temp.path().join("obsolete"),
        &[(&orphan, vec![1]), (unrelated, vec![2])],
    )]);
    mundus_vfs::publish(&staged, &directory).unwrap();
    let repaired = source
        .resolve("coast", &assets, &cache, limits(1 << 20), || true)
        .unwrap();
    assert!(repaired.reads.repaired);
    assert_eq!(repaired.authority, old.authority);
    let restored = packed(&directory).unwrap();
    assert_eq!(
        restored.read(&orphan).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(restored.read(unrelated).unwrap(), vec![2]);
}

mod lookup;
