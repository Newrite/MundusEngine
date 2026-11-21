use super::*;
use bevy::{ecs::system::RunSystemOnce, tasks::TaskPool};
use mundus_vfs::Mount;
use mundus_world::{CookOptions, Pose, WORLD_INDEX_KEY, WorldIndex};
use std::{fs, path::Path};

#[test]
fn cooked_viewer_publishes_near_placements_without_the_legacy_scene() {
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
        .find(|p| p.id == "basin-orb")
        .unwrap();
    let placement = |id: &str, x: f32| Placement {
        id: id.into(),
        pose: Pose {
            translation: [x, 1.0, 3.0],
            ..Pose::IDENTITY
        },
        ..template.clone()
    };
    scene.placements = vec![
        placement("near-orb", 0.0),
        placement("near-west-orb", -5.0),
        placement("far-orb", 5000.0),
        placement("abandoned-orb", 10000.0),
    ];
    scene.sun = None;
    scene.terrain = None;
    scene.water_surfaces.clear();
    scene.grass_patches.clear();
    CookOptions {
        placement_pages: true,
    }
    .cook_to(
        |key| match key {
            WORLD_INDEX_KEY => Ok(serde_json::to_vec(&index).unwrap()),
            key if key == scene_key => Ok(serde_json::to_vec(&scene).unwrap()),
            key => source.read(key),
        },
        |key, bytes| {
            if key != scene_key {
                let path = scratch.path().join(key);
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(path, bytes)?;
            }
            Ok(())
        },
        |_, _| Ok(()),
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
        stream.request_placement_step((&space, Vec3::new(5000.0, 1.0, 3.0)), None);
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
        stream.request_placement_step((&space, Vec3::new(10000.0, 1.0, 3.0)), None);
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

fn until(app: &mut App, mut complete: impl FnMut(&mut World) -> bool) {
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
