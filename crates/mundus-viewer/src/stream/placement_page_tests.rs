use super::*;
use bevy::{ecs::system::RunSystemOnce, tasks::TaskPool};
use mundus_vfs::Mount;
use mundus_world::{CookOptions, Pose, WORLD_INDEX_KEY, WorldIndex};
use std::{fs, path::Path};

fn cooked_viewer(template_id: &str) -> (tempfile::TempDir, App, String) {
    cooked_viewer_material(template_id, None)
}

#[test]
fn startup_placement_cut_publishes_exact_room_arc_and_winner() {
    use mundus_world::{
        PlacementLookupOutcome, PlacementResolveBudget,
        placement_overrides::{self, PlacementOverride},
    };
    let (fixture, mut app, space) = cooked_viewer("basin-orb");
    let loose = Vfs::new(vec![Mount::loose(fixture.path()).unwrap()]);
    let world = app.world().resource::<SceneIndex>().0.clone();
    let canonical = write_canonical_scene(fixture.path(), &loose, world.clone(), &space);
    let key = placement_overrides::key(&world.id, &space, "near-west-orb").unwrap();
    let file = fixture.path().join(key);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(
        file,
        PlacementOverride::Remove {}
            .into_bytes(&world.id, &space, "near-west-orb")
            .unwrap(),
    )
    .unwrap();
    let private = tempfile::tempdir().unwrap();
    let pack = private.path().join("world");
    mundus_vfs::publish(&loose, &pack).unwrap();
    let vfs = Arc::new(Vfs::new(vec![Mount::packed(&pack).unwrap()]));
    let budget = PlacementResolveBudget {
        source_bytes: 1 << 22,
        metadata_bytes: 1 << 22,
        staged_bytes: 1 << 22,
        published_bytes: 1 << 22,
        max_placements: 64,
        max_override_ids: 4,
    };
    let resolve = || {
        StartupPlacementCut::resolve_scoped(
            vfs.clone(),
            Some(Arc::new((*world).clone())),
            &private.path().join("derived"),
            1 << 22,
            budget,
            |_, _, changed_geometry| {
                assert!(changed_geometry.is_empty());
                Ok([(space.clone(), BTreeSet::new())].into())
            },
            || true,
        )
        .unwrap()
    };
    let cut = resolve();
    let world = cut.world().clone();
    let (pages, authority) = cut.room(&space).unwrap();
    let pages = pages.clone();
    assert_eq!(pages.placement_count(), 3);
    assert!(cut.room("observatory").is_none());
    let mut stream = Stream::new(vfs.clone(), Duration::ZERO);
    assert!(
        stream
            .install_effective_placements(&world, resolve())
            .is_err()
    );
    stream.install_effective_placements(&world, cut).unwrap();
    assert!(
        stream
            .install_effective_placements(&world, resolve())
            .is_err()
    );
    app.insert_resource(SceneIndex::new(Arc::clone(&world)))
        .insert_resource(stream);
    crate::memory::install(&mut app, crate::memory::Settings::default());
    let lookup = |app: &App, id: &str| {
        let stream = app.world().resource::<Stream>();
        let memory = app.world().resource::<crate::memory::Memory>();
        let mut ticket = stream
            .request_placement_lookup(memory, &world.id, &space, id, u64::MAX)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(result) = ticket.poll(stream) {
                let reply = result.unwrap();
                assert_eq!(reply.authority, authority);
                break reply.result.outcome;
            }
            assert!(Instant::now() < deadline, "placement lookup did not finish");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let expected = PlacementLookupOutcome::Found(
        canonical
            .placements
            .iter()
            .find(|row| row.id == "near-orb")
            .unwrap()
            .clone(),
    );
    assert_eq!(lookup(&app, "near-orb"), expected);
    assert_eq!(
        lookup(&app, "near-west-orb"),
        PlacementLookupOutcome::Removed
    );
    assert!(
        app.world()
            .resource::<Stream>()
            .resident_names()
            .next()
            .is_none()
    );
    assert_eq!(app.world().resource::<Stream>().requested, 0);

    until(&mut app, |w| {
        w.resource::<Stream>()
            .placement_page_source(&space)
            .is_some()
    });
    until(&mut app, |w| {
        placement_ids(w).iter().any(|id| id == "near-orb")
    });
    assert_eq!(lookup(&app, "near-orb"), expected);
    let stream = app.world().resource::<Stream>();
    let (generation, source) = stream.placement_page_source(&space).unwrap();
    assert!(Arc::ptr_eq(source, &pages));
    assert_eq!(stream.mounted_placement_authority(&space), Some(authority));
    assert!(!stream.accepts_legacy_placement_index(&space, &pages));
    let ordinary = Arc::new(PlacementPages::read(&vfs, world.clone(), "observatory").unwrap());
    assert!(stream.accepts_legacy_placement_index("observatory", &ordinary));
    app.world_mut().resource_mut::<Pilot>().space = "observatory".into();
    until(&mut app, |w| w.get_entity(generation).is_err());
    assert!(
        app.world()
            .resource::<Stream>()
            .placement_page_source(&space)
            .is_none()
    );
    assert_eq!(lookup(&app, "near-orb"), expected);
}

#[test]
fn checked_geometry_replaces_lookup_authority_and_survives_room_eviction() {
    use crate::stream::placement_lookup::PlacementLookupError;
    use mundus_world::{BaseGeometry, Bounds, PlacementLookupOutcome, PlacementResolveBudget};

    let (fixture, mut app, space) = cooked_viewer("sculpture-west");
    let before = app.world().resource::<SceneIndex>().0.clone();
    let loose = Vfs::new(vec![Mount::loose(fixture.path()).unwrap()]);
    let scene = write_canonical_scene(fixture.path(), &loose, before.clone(), &space);
    let control = scene
        .placements
        .iter()
        .find(|row| row.id == "near-orb")
        .unwrap();
    let private = tempfile::tempdir().unwrap();
    let pack = private.path().join("world");
    mundus_vfs::publish(&loose, &pack).unwrap();
    let vfs = Arc::new(Vfs::new(vec![Mount::packed(&pack).unwrap()]));
    let budget = PlacementResolveBudget {
        source_bytes: 1 << 22,
        metadata_bytes: 1 << 22,
        staged_bytes: 1 << 22,
        published_bytes: 1 << 22,
        max_placements: 128,
        max_override_ids: 4,
    };
    let resolve = |world: Arc<WorldIndex>, initial| {
        StartupPlacementCut::resolve_scoped(
            vfs.clone(),
            Some(world),
            &private.path().join("derived"),
            1 << 22,
            budget,
            |_, _, changed_geometry| {
                let selected = if initial {
                    assert!(changed_geometry.is_empty());
                    BTreeSet::from([space.clone()])
                } else {
                    assert!(changed_geometry.contains(&space));
                    changed_geometry
                };
                Ok(selected
                    .into_iter()
                    .map(|space| (space, BTreeSet::new()))
                    .collect())
            },
            || true,
        )
        .unwrap()
    };
    let initial = resolve(before.clone(), true);
    let initial_authority = initial.room(&space).unwrap().1;
    let mut stream = Stream::new(vfs.clone(), Duration::ZERO);
    stream
        .install_effective_placements(&before, initial)
        .unwrap();
    app.insert_resource(stream);
    crate::memory::install(&mut app, crate::memory::Settings::default());
    let request = |app: &App| {
        app.world()
            .resource::<Stream>()
            .request_placement_lookup(
                app.world().resource::<crate::memory::Memory>(),
                &before.id,
                &space,
                &control.id,
                u64::MAX,
            )
            .unwrap()
    };
    let mut old = request(&app);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !old.is_finished() {
        assert!(
            Instant::now() < deadline,
            "old placement lookup did not finish"
        );
        std::thread::sleep(Duration::from_millis(1));
    }

    let mut after = (*before).clone();
    after
        .base_objects
        .iter_mut()
        .find(|base| base.id == control.base)
        .unwrap()
        .geometry = BaseGeometry::Mesh {
        mesh: "obelisk".into(),
    };
    let after = Arc::new(after);
    let next = resolve(after.clone(), false);
    let authority = next.room(&space).unwrap().1;
    assert_ne!(authority, initial_authority);
    let mut stream = Stream::new(vfs, Duration::ZERO);
    stream.install_effective_placements(&after, next).unwrap();
    assert!(matches!(
        old.poll(&stream),
        Some(Err(PlacementLookupError::StaleSnapshot))
    ));
    app.insert_resource(SceneIndex::new(after))
        .insert_resource(stream);

    let bounds = Bounds {
        min: [-0.24, 1.0 - 0.65, 3.0 - 0.24],
        max: [0.24, 1.0 + 0.65, 3.0 + 0.24],
    };
    let assert_lookup = |app: &App| {
        let mut ticket = request(app);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(result) = ticket.poll(app.world().resource::<Stream>()) {
                let reply = result.unwrap();
                assert_eq!(reply.authority, authority);
                assert_eq!(
                    reply.result.outcome,
                    PlacementLookupOutcome::Found(control.clone())
                );
                assert_eq!(reply.result.bounds, Some(bounds));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "new placement lookup did not finish"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    assert_eq!(app.world().resource::<Stream>().requested, 0);
    assert_lookup(&app);
    until(&mut app, |world| {
        world
            .resource::<Stream>()
            .placement_page_source(&space)
            .is_some()
    });
    let (room, _) = app
        .world()
        .resource::<Stream>()
        .placement_page_source(&space)
        .unwrap();
    app.world_mut().resource_mut::<Pilot>().space = "observatory".into();
    until(&mut app, |world| world.get_entity(room).is_err());
    assert!(
        app.world()
            .resource::<Stream>()
            .placement_page_source(&space)
            .is_none()
    );
    assert_lookup(&app);
}

fn write_canonical_scene(
    root: &Path,
    loose: &Vfs,
    world: Arc<WorldIndex>,
    space: &str,
) -> SpaceScene {
    let base = PlacementPages::read(loose, world.clone(), space).unwrap();
    let mut scene = base.read_metadata().unwrap();
    for page in base.pages() {
        scene.placements.extend(base.read_page(page.id).unwrap());
    }
    let path = root.join(&world.space(space).unwrap().scene);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(&scene).unwrap()).unwrap();
    scene
}

pub(super) fn cooked_viewer_material(
    template_id: &str,
    texture: Option<&str>,
) -> (tempfile::TempDir, App, String) {
    cooked_viewer_placements(template_id, texture, |_, template| {
        [
            ("near-orb", 0.0),
            ("near-west-orb", -2.0),
            ("far-orb", 5000.0),
            ("abandoned-orb", 10000.0),
        ]
        .map(|(id, x)| Placement {
            id: id.into(),
            pose: Pose {
                translation: [x, 1.0, 3.0],
                ..Pose::IDENTITY
            },
            ..template.clone()
        })
        .into()
    })
}

pub(super) fn cooked_viewer_placements(
    template_id: &str,
    texture: Option<&str>,
    rows: impl FnOnce(&SpaceScene, &Placement) -> Vec<Placement>,
) -> (tempfile::TempDir, App, String) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let scratch = tempfile::tempdir().unwrap();
    let source = Vfs::new(vec![Mount::loose(&fixture).unwrap()]);
    let mut index = WorldIndex::from_bytes(&source.read(WORLD_INDEX_KEY).unwrap()).unwrap();
    let space = index.spawn.space.clone();
    let scene_key = index.space(&space).unwrap().scene.clone();
    index
        .spaces
        .iter_mut()
        .find(|s| s.id == space)
        .unwrap()
        .bounds
        .max[0] = 11000.0;
    let mut scene = SpaceScene::from_bytes(&source.read(&scene_key).unwrap()).unwrap();
    let template = scene
        .placements
        .iter()
        .find(|p| p.id == template_id)
        .unwrap();
    if let Some(texture) = texture
        && index
            .record_bases
            .iter()
            .any(|base| base.id == template.base)
    {
        let header = Arc::new(index.clone());
        let surfaces = crate::test_content::portal_surfaces(&header);
        let projected = surfaces.project_world(&header);
        assert_eq!(
            projected
                .base_objects
                .iter()
                .find(|base| base.id == template.base)
                .unwrap()
                .base_color_texture
                .as_deref(),
            Some(texture)
        );
    } else if let Some(texture) = texture {
        index
            .base_objects
            .iter_mut()
            .find(|b| b.id == template.base)
            .unwrap()
            .base_color_texture = Some(texture.into());
    }
    scene.placements = rows(&scene, template);
    scene.sun = None;
    scene.terrain = None;
    scene.water_surfaces.clear();
    scene.grass_patches.clear();
    let write = |key: &str, bytes: &[u8]| -> std::io::Result<()> {
        if key != scene_key {
            let path = scratch.path().join(key);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, bytes)?;
        }
        Ok(())
    };
    CookOptions {
        placement_pages: true,
    }
    .cook_to_with_projection(
        |key| match key {
            WORLD_INDEX_KEY => Ok(serde_json::to_vec(&index).unwrap()),
            key if key == scene_key => Ok(serde_json::to_vec(&scene).unwrap()),
            key => source.read(key),
        },
        &write,
        |key, len| {
            let payload = source.read_range_exact_measured(key, 0..len, len)?;
            write(key, &payload.bytes)
        },
        |header| Ok(crate::test_content::portal_surfaces(header).project_world(header)),
    )
    .unwrap();
    let vfs = Arc::new(Vfs::new(vec![Mount::loose(scratch.path()).unwrap()]));
    assert!(vfs.read(&scene_key).is_err());
    let index = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    IoTaskPool::get_or_init(TaskPool::new);
    let mut app = App::new();
    app.insert_resource(SceneIndex::new(index.clone()))
        .insert_resource(Pilot {
            space: space.clone(),
            pose: index.spawn.pose,
            open: false,
            crossings: 0,
            blocked: 0,
        })
        .insert_resource(Stream::new(vfs, Duration::ZERO))
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>()
        .init_resource::<Assets<StandardWaterMaterial>>();
    app.world_mut().spawn((Window::default(), PrimaryWindow));
    (scratch, app, space)
}

#[test]
fn cooked_viewer_publishes_near_placements_without_the_legacy_scene() {
    let (_scratch, mut app, space) = cooked_viewer("basin-orb");
    until(&mut app, |world| {
        world.resource::<Stream>().resident.contains_key(&space)
    });
    app.world_mut().run_system_once(stream_spaces).unwrap();
    assert_eq!(app.world().resource::<Stream>().page_work.active_reads(), 2);
    until(&mut app, |world| placement_ids(world).len() >= 2);
    assert_eq!(
        placement_ids(app.world_mut()),
        ["near-orb", "near-west-orb"]
    );
    let generation = app.world().resource::<Stream>().resident[&space].root;
    {
        let mut stream = app.world_mut().resource_mut::<Stream>();
        stream.mark_test_view_ready(&space);
        assert!(
            !stream.ready(&space),
            "publishing draws alone is insufficient"
        );
        let room = stream.resident.get_mut(&space).unwrap();
        let pages = room.pages.as_mut().unwrap();
        assert_eq!(pages.resident.len(), 2);
        for page in pages.resident.values_mut() {
            page.preparation = room.preparation;
        }
        assert!(stream.ready(&space));
        stream.request_placement_step(
            (
                &space,
                Pose {
                    translation: [5000.0, 1.0, 3.0],
                    ..Pose::IDENTITY
                },
            ),
            None,
        );
    }

    until(&mut app, |world| {
        placement_ids(world).iter().any(|id| id == "far-orb")
    });
    assert_eq!(
        placement_ids(app.world_mut()),
        ["far-orb", "near-orb", "near-west-orb"]
    );
    {
        let mut stream = app.world_mut().resource_mut::<Stream>();
        assert_eq!(stream.resident[&space].root, generation);
        stream.request_placement_step(
            (
                &space,
                Pose {
                    translation: [10000.0, 1.0, 3.0],
                    ..Pose::IDENTITY
                },
            ),
            None,
        );
    }
    app.world_mut().run_system_once(stream_spaces).unwrap();
    assert!(
        app.world()
            .resource::<Stream>()
            .page_work
            .reading(generation)
    );
    app.world_mut().resource_mut::<Pilot>().space = "observatory".into();
    until(&mut app, |world| world.resource::<Stream>().discarded == 1);
    assert!(app.world().get_entity(generation).is_err());
    assert!(
        !placement_ids(app.world_mut())
            .iter()
            .any(|id| id.ends_with("-orb"))
    );
}

#[test]
fn rotating_the_camera_only_admits_the_new_cut_after_its_draws_are_prepared() {
    let (_scratch, mut app, space) = cooked_viewer("basin-orb");
    app.insert_resource(ExteriorView {
        camera_far_meters: Some(18_000.),
        ..default()
    });
    until(&mut app, |world| placement_ids(world).len() == 2);
    let current = app.world().resource::<Pilot>().pose;
    let turned = Pose {
        rotation: Quat::from_rotation_y(-std::f32::consts::FRAC_PI_2).to_array(),
        ..current
    };
    {
        let mut stream = app.world_mut().resource_mut::<Stream>();
        stream.mark_test_view_ready(&space);
        let room = stream.resident.get_mut(&space).unwrap();
        for page in room.pages.as_mut().unwrap().resident.values_mut() {
            page.preparation = room.preparation;
        }
        assert!(stream.ready(&space));
        assert!(!stream.placements_cover_motion_pose(&space, turned));
        stream.request_placement_step((&space, turned), None);
    }
    until(&mut app, |world| placement_ids(world).len() == 4);
    let mut stream = app.world_mut().resource_mut::<Stream>();
    assert!(stream.ready(&space));
    assert!(!stream.placements_cover_motion_pose(&space, turned));
    let room = stream.resident.get_mut(&space).unwrap();
    for page in room.pages.as_mut().unwrap().resident.values_mut() {
        page.preparation = room.preparation;
    }
    assert!(stream.placements_cover_motion_pose(&space, turned));
}

pub(crate) fn cooked_ray_pages() -> (tempfile::TempDir, App, String) {
    let (scratch, mut app, space) = cooked_viewer("basin-orb");
    until(&mut app, |w| placement_ids(w).len() == 2);
    app.world_mut()
        .resource_mut::<Stream>()
        .request_placement_step(
            (
                &space,
                Pose {
                    translation: [5000., 1., 3.],
                    ..Pose::IDENTITY
                },
            ),
            None,
        );
    until(&mut app, |w| placement_ids(w).len() == 3);
    let mut stream = app.world_mut().resource_mut::<Stream>();
    stream.mark_test_view_ready(&space);
    let room = stream.resident.get_mut(&space).unwrap();
    for page in room.pages.as_mut().unwrap().resident.values_mut() {
        page.preparation = room.preparation;
        if let Preparation::Ready(view) = room.preparation {
            page.draws.ray_watch.confirm(view);
        }
    }
    (scratch, app, space)
}

pub(crate) fn reprepare(stream: &mut Stream, space: &str, id: PlacementPageId) {
    let room = stream.resident.get_mut(space).unwrap();
    let Preparation::Ready(view) = room.preparation else {
        panic!("test view unprepared")
    };
    let p = room.pages.as_mut().unwrap().resident.get_mut(&id).unwrap();
    assert!(p.assign(view, true));
}

pub(crate) fn clear_ray_acknowledgement(stream: &mut Stream, space: &str, id: PlacementPageId) {
    let room = stream.resident.get_mut(space).unwrap();
    let page = room.pages.as_mut().unwrap().resident.get_mut(&id).unwrap();
    // Ordinary raster remains prepared at exactly this view and lifetime.
    page.draws.ray_watch.invalidate();
}

pub(crate) fn acknowledge(stream: &mut Stream, space: &str, id: PlacementPageId) {
    let room = stream.resident.get_mut(space).unwrap();
    let page = room.pages.as_mut().unwrap().resident.get_mut(&id).unwrap();
    page.preparation = room.preparation;
    if let Preparation::Ready(view) = room.preparation {
        page.draws.ray_watch.confirm(view);
    }
}

pub(crate) fn retire(stream: &mut Stream, space: &str, id: PlacementPageId) {
    stream
        .resident
        .get_mut(space)
        .unwrap()
        .pages
        .as_mut()
        .unwrap()
        .resident
        .remove(&id)
        .unwrap();
}

#[test]
fn rebinding_an_admitted_cooked_draw_revokes_the_ray_set_before_queued_commands_apply() {
    use bevy::ecs::world::CommandQueue;
    let (_scratch, mut app, space) = cooked_viewer("sculpture-west");
    until(&mut app, |w| placement_ids(w).len() == 2);
    let world = app.world_mut();
    let index = world.resource::<SceneIndex>();
    let slot = index.2.meshes["sculpture"];
    let mut geometry = MeshStream::new(
        Arc::new(Vfs::new(Vec::new())),
        index.0.clone(),
        default(),
        Duration::ZERO,
        None,
    )
    .unwrap();
    let mut bind = |world: &mut World, level| {
        geometry.publish_test_lod(&mut world.resource_mut::<Assets<Mesh>>(), slot, level);
        let mut commands = CommandQueue::default();
        world.resource_scope(|w, mut s: Mut<Stream>| {
            s.bind_geometry(
                &mut geometry,
                &PlacementDemand::default(),
                None,
                &mut Commands::new(&mut commands, w),
            )
            .unwrap();
        });
        commands
    };
    bind(world, 2).apply(world);
    let (id, root, view, draw, coarse, set) = {
        let mut stream = world.resource_mut::<Stream>();
        stream.mark_test_view_ready(&space);
        let room = stream.resident.get_mut(&space).unwrap();
        let (id, page) = room
            .pages
            .as_mut()
            .unwrap()
            .resident
            .iter_mut()
            .next()
            .unwrap();
        let id = *id;
        page.preparation = room.preparation;
        let Preparation::Ready(view) = page.preparation else {
            unreachable!()
        };
        let (entity, Some(coarse), _) = page.draws.assets[0] else {
            panic!("coarse mesh unbound")
        };
        let root = room.root;
        let set = RayPageSet::default();
        assert!(page.confirm_ray(view, |_| Some(coarse)));
        assert!(
            stream
                .watch_ray_page(&space, root, id, &set, None)
                .is_some()
        );
        (id, root, view, entity, coarse, set)
    };
    assert_eq!(world.get::<Mesh3d>(draw).unwrap().id(), coarse);
    let mut commands = bind(world, 0);
    assert!(!set.current());
    assert_eq!(world.get::<Mesh3d>(draw).unwrap().id(), coarse);
    let pending = RayPageSet::default();
    {
        let mut stream = world.resource_mut::<Stream>();
        assert!(
            stream
                .watch_ray_page(&space, root, id, &pending, None)
                .is_none()
        );
        let page = stream
            .resident
            .get_mut(&space)
            .unwrap()
            .pages
            .as_mut()
            .unwrap()
            .resident
            .get_mut(&id)
            .unwrap();
        assert!(page.preparation.ready());
        assert!(page.draws.ray_watch.check().is_none()); // one extraction must pass
        assert_eq!(page.draws.ray_watch.check(), Some(view));
        assert!(!page.confirm_ray(view, |_| Some(coarse)));
        assert!(
            stream
                .watch_ray_page(&space, root, id, &pending, None)
                .is_none()
        );
    }
    commands.apply(world);
    assert_ne!(world.get::<Mesh3d>(draw).unwrap().id(), coarse);
    world.resource_scope(|w, mut stream: Mut<Stream>| {
        let page = stream
            .resident
            .get_mut(&space)
            .unwrap()
            .pages
            .as_mut()
            .unwrap()
            .resident
            .get_mut(&id)
            .unwrap();
        assert!(page.confirm_ray(view, |entity| w.get::<Mesh3d>(entity).map(|m| m.id())));
        assert!(
            stream
                .watch_ray_page(&space, root, id, &pending, None)
                .is_some()
        );
        assert!(!set.current());
    });
}

pub(super) fn until(app: &mut App, mut complete: impl FnMut(&mut World) -> bool) {
    let start = Instant::now();
    loop {
        app.world_mut().run_system_once(stream_spaces).unwrap();
        if complete(app.world_mut()) {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "viewer admission failed to converge"
        );
        std::thread::yield_now();
    }
}

fn placement_ids(world: &mut World) -> Vec<String> {
    let mut ids: Vec<_> = world
        .query::<&PlacementIdentity>()
        .iter(world)
        .map(|p| p.record.id.clone())
        .collect();
    ids.sort();
    ids
}
