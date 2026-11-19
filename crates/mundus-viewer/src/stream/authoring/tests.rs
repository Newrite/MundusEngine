use super::super::*;
use crate::{Source, open_inputs};
use std::{fs, path::Path, time::Instant};

fn test_app(base: &Path, layer: &Path, index: &mundus_world::WorldIndex) -> App {
    IoTaskPool::get_or_init(|| bevy::tasks::TaskPoolBuilder::new().num_threads(2).build());
    let (vfs, editor) = open_inputs(&[Source::Loose(base.to_owned())], Some(layer)).unwrap();
    let editor = editor.unwrap();
    assert_eq!(editor.world.resident_scene_count(), 0);
    let mut stream = Stream::new(vfs.clone(), Duration::from_millis(12));
    stream.trace_authoring(layer, &editor).unwrap();
    let textures =
        TextureStream::new(vfs, &index.textures, default(), Duration::ZERO, None).unwrap();
    let mut app = App::new();
    app.insert_resource(Pilot {
        space: index.spawn.space.clone(),
        pose: index.portals[0]
            .endpoints(&index.spawn.space)
            .unwrap()
            .0
            .pose,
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
    app
}

fn until(app: &mut App, condition: &dyn Fn(&Stream) -> bool) {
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
}

#[test]
fn save_waits_for_delayed_admission_and_validates_before_the_next_request() {
    use mundus_world::{SpaceScene, USER_LAYER_KEY, WORLD_INDEX_KEY, WorldIndex};
    use serde_json::{Value, json};
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layer = tempfile::tempdir().unwrap();
    let index = WorldIndex::from_bytes(&fs::read(fixture.join(WORLD_INDEX_KEY)).unwrap()).unwrap();
    let target = index.space("observatory").unwrap();
    let raw = fs::read(fixture.join(&target.scene)).unwrap();
    let p = SpaceScene::from_bytes(&raw).unwrap().placements.remove(0);
    let record = json!({
        "version": index.version, "world": index.id, "portals": [],
        "placements": [{"space": target.id, "id": p.id, "pose": p.pose}],
        "terrain_samples": [{"space": "courtyard", "coordinate": [1,1], "sample": {"height": 0., "material": 17}}]
    });
    let path = layer.path().join(USER_LAYER_KEY);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = serde_json::to_vec(&record).unwrap();
    fs::write(&path, &original).unwrap();
    let mut app = test_app(&fixture, layer.path(), &index);
    app.update();
    assert_eq!(
        app.world().resource::<Stream>().loading(),
        Some("courtyard")
    );
    app.world_mut().resource_mut::<Pilot>().open = true;
    app.world_mut()
        .resource_scope(|world, mut stream: Mut<Stream>| {
            let mut editor = world.resource_mut::<Editor>();
            editor.request_save();
            stream.service_save(&mut editor).unwrap();
            assert!(editor.save_queued());
        });
    assert_eq!(fs::read(&path).unwrap(), original);
    until(&mut app, &|s| s.requested == 2);
    assert!(
        app.world_mut()
            .resource_mut::<Editor>()
            .poll_save()
            .unwrap()
    );
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["terrain_samples"], record["terrain_samples"]);
    assert_eq!(saved["placements"], json!([]));
    let log = fs::read_to_string(layer.path().join("authoring_save.csv")).unwrap();
    assert_eq!(
        log.lines().skip(1).collect::<Vec<_>>(),
        [
            "1,begin,1,\"\",",
            &format!("1,read,1,\"{}\",{}", target.scene, raw.len()),
            "1,published,1,\"\","
        ]
    );
}

#[test]
fn failed_and_abandoned_portal_reads_leave_main_intact_and_retry_on_new_demand() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let base = tempfile::tempdir().unwrap();
    let layer = tempfile::tempdir().unwrap();
    let index = mundus_world::WorldIndex::from_bytes(
        &fs::read(fixture.join(mundus_world::WORLD_INDEX_KEY)).unwrap(),
    )
    .unwrap();
    let main = &index.spawn.space;
    let (_, target) = index.portals[0].endpoints(main).unwrap();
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
    let mut app = test_app(base.path(), layer.path(), &index);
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
