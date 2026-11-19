use super::super::*;
use crate::{Source, open_inputs};
use std::{fs, path::Path, time::Instant};

#[test]
fn failed_and_abandoned_portal_reads_leave_main_intact_and_retry_on_new_demand() {
    IoTaskPool::get_or_init(|| bevy::tasks::TaskPoolBuilder::new().num_threads(2).build());
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let base = tempfile::tempdir().unwrap();
    let layer = tempfile::tempdir().unwrap();
    let index = mundus_world::WorldIndex::from_bytes(
        &fs::read(fixture.join(mundus_world::WORLD_INDEX_KEY)).unwrap(),
    )
    .unwrap();
    let main = &index.spawn.space;
    let (entry, target) = index.portals[0].endpoints(main).unwrap();
    let dest = &target.space;
    let key = &index.space(dest).unwrap().scene;
    for key in [
        mundus_world::WORLD_INDEX_KEY,
        index.space(main).unwrap().scene.as_str(),
    ] {
        let path = base.path().join(key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::copy(fixture.join(key), path).unwrap();
    }
    fs::write(base.path().join(key), b"invalid-scene").unwrap();
    let (vfs, editor) =
        open_inputs(&[Source::Loose(base.path().to_owned())], Some(layer.path())).unwrap();
    let editor = editor.unwrap();
    assert_eq!(editor.world.resident_scene_count(), 0);
    let mut stream = Stream::new(vfs.clone(), Duration::from_millis(12));
    stream.trace_authoring(layer.path(), &editor).unwrap();
    let textures =
        TextureStream::new(vfs, &index.textures, default(), Duration::ZERO, None).unwrap();
    let mut app = App::new();
    app.insert_resource(Pilot {
        space: main.clone(),
        pose: entry.pose,
        open: false,
        crossings: 0,
        blocked: 0,
    })
    .insert_resource(SceneIndex::new(Arc::new(index.clone())))
    .insert_resource(editor)
    .insert_resource(stream)
    .insert_resource(textures)
    .insert_resource(WaterNormals(default()))
    .init_resource::<Assets<Mesh>>()
    .init_resource::<Assets<StandardMaterial>>()
    .add_systems(Update, stream_spaces);
    app.world_mut().spawn((Window::default(), PrimaryWindow));
    let until = |app: &mut App, condition: &dyn Fn(&Stream) -> bool| {
        let start = Instant::now();
        loop {
            app.update();
            assert!(app.should_exit().is_none());
            if condition(app.world().resource::<Stream>()) {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::yield_now();
        }
    };
    until(&mut app, &|s| s.resident.contains_key(main));
    let root = app.world().resource::<Stream>().resident[main].root;
    app.world_mut().resource_mut::<Pilot>().open = true;
    until(&mut app, &|s| s.failed.contains_key(dest));
    assert_eq!(app.world().resource::<Stream>().requested, 2);
    for _ in 0..4 {
        app.update();
    }
    assert_eq!(app.world().resource::<Stream>().requested, 2);
    assert_eq!(app.world().resource::<Stream>().resident[main].root, root);
    assert!(app.world().resource::<Editor>().world.scene(dest).is_none());

    fs::copy(fixture.join(key), base.path().join(key)).unwrap();
    app.world_mut().resource_mut::<Pilot>().open = false;
    app.update();
    app.world_mut().resource_mut::<Pilot>().open = true;
    app.update();
    assert_eq!(
        app.world().resource::<Stream>().loading(),
        Some(dest.as_str())
    );
    app.world_mut().resource_mut::<Pilot>().open = false;
    app.update();
    app.world_mut().resource_mut::<Pilot>().open = true;
    until(&mut app, &|s| s.resident.contains_key(dest));
    let stream = app.world().resource::<Stream>();
    assert_eq!((stream.requested, stream.discarded), (4, 1));
    assert_eq!(stream.resident[main].root, root);
    assert_eq!(
        app.world()
            .resource::<Editor>()
            .world
            .resident_scene_count(),
        2
    );
    app.world_mut().resource_mut::<Pilot>().open = false;
    app.update();
    assert_eq!(
        app.world()
            .resource::<Editor>()
            .world
            .resident_scene_count(),
        1
    );
    let trace = fs::read_to_string(layer.path().join("authoring_residency.csv")).unwrap();
    assert!(
        trace
            .lines()
            .any(|l| l.starts_with(&format!("failure,2,{dest},0,authoring,13,")))
    );
    assert!(
        trace
            .lines()
            .any(|l| l.starts_with(&format!("discard,3,{dest},0,authoring,")))
    );

    // A pose-only metadata refresh must keep the room root that owns staged GPU terrain work.
    let draw = app.world_mut().spawn_empty().id();
    {
        let mut stream = app.world_mut().resource_mut::<Stream>();
        stream.bind_coarse(main, draw, AssetId::default(), AssetId::default());
        stream.set_coverage(main, true);
    }
    let (entity, id, changed) = {
        let mut query = app.world_mut().query::<(Entity, &PlacementIdentity)>();
        let (entity, identity) = query
            .iter(app.world())
            .find(|(_, p)| p.space.as_ref() == main && p.record.id == "sculpture-west")
            .unwrap();
        let mut pose = identity.record.pose;
        pose.translation[0] += 0.0625;
        (entity, identity.record.id.clone(), pose)
    };
    assert!(
        app.world_mut()
            .resource_mut::<Editor>()
            .world
            .set_placement_pose(main, &id, changed)
            .unwrap()
    );
    app.world_mut()
        .resource_mut::<Stream>()
        .placement_changed(main);
    until(&mut app, &|s| {
        s.resident[main].revision == s.room_revision(main)
    });
    let r = &app.world().resource::<Stream>().resident[main];
    assert_eq!(r.root, root);
    assert!(r.coverage_ready && r.terrain_draws.contains_key(&draw));
    assert_eq!(
        app.world()
            .get::<PlacementIdentity>(entity)
            .unwrap()
            .record
            .pose,
        changed
    );
    assert_eq!(
        r.placements
            .iter()
            .find(|p| p.record.id == id)
            .unwrap()
            .record
            .pose,
        changed
    );
    assert_eq!(
        app.world()
            .get::<Transform>(entity)
            .unwrap()
            .translation
            .to_array(),
        changed.translation
    );
    let trace = fs::read_to_string(layer.path().join("authoring_residency.csv")).unwrap();
    assert!(
        trace
            .lines()
            .any(|l| l.starts_with(&format!("refresh,5,{main},")) && l.contains(",resident,0,0,"))
    );
}
