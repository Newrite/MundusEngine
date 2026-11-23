use std::cell::RefCell;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use bevy::tasks::TaskPool;
use mundus_cook::source_provenance::{AuthoringProvenance, KEY as PROVENANCE_KEY};
use mundus_vfs::Mount;
use mundus_world::{CookOptions, WORLD_INDEX_KEY, WorldIndex};
use serde_json::Value;

use super::*;
use crate::editor::{self, Editor};

#[derive(Resource, Default)]
struct Updates(usize);

#[test]
fn held_pack_lock_keeps_editor_updates_live_and_withdrawn_publish_cancels() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("derived");
    fs::create_dir(&output).unwrap();
    let SculptureFixture {
        raw, pages, recipe, ..
    } = sculpture_fixture(directory.path());
    let raw = Vfs::new(vec![Mount::loose(&raw).unwrap()]);
    let world = WorldEditor::open_index(|key| raw.read(key)).unwrap();
    let mut editor = Editor::new(world, directory.path().join("edits"));
    load_courtyard(&mut editor, &raw);
    editor.enable_hlod(recipe, output.clone()).unwrap();
    let first = offer(&mut editor, pages.clone());

    let lock_path = output.join("publish.lock");
    let locked = open_lock(&lock_path);
    locked.lock().unwrap();
    let (release, hold) = mpsc::channel();
    // A regression to synchronous I/O would otherwise hang the whole test.
    let holder = thread::spawn(move || {
        let _ = hold.recv_timeout(Duration::from_secs(30));
        drop(locked);
    });

    AsyncComputeTaskPool::get_or_init(TaskPool::default);
    IoTaskPool::get_or_init(TaskPool::default);
    let mut app = App::new();
    app.insert_resource(editor)
        .init_resource::<Updates>()
        .add_systems(
            Update,
            (editor::poll_hlod, |mut updates: ResMut<Updates>| {
                updates.0 += 1
            }),
        );
    wait_until(&mut app, |editor| {
        matches!(
            &editor.hlod.as_ref().unwrap().worker,
            Some((issued, Worker::Publish(_))) if *issued == first
        )
    });

    let before = app.world().resource::<Updates>().0;
    for _ in 0..3 {
        app.update();
    }
    assert_eq!(app.world().resource::<Updates>().0, before + 3);
    assert!(matches!(
        open_lock(&lock_path).try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    assert!(!output.join("active.idx").exists());
    assert!(app.world().resource::<Editor>().published_hlod().is_none());

    {
        let mut editor = app.world_mut().resource_mut::<Editor>();
        let revision = editor.world.scene_revision("courtyard");
        editor.hlod.as_mut().unwrap().invalidate(revision);
    }
    wait_until(&mut app, |editor| {
        editor.hlod.as_ref().unwrap().worker.is_none()
    });
    assert!(matches!(
        open_lock(&lock_path).try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    assert!(!output.join("active.idx").exists());
    assert!(app.world().resource::<Editor>().published_hlod().is_none());

    release.send(()).unwrap();
    holder.join().unwrap();
    let live = offer(&mut app.world_mut().resource_mut::<Editor>(), pages);
    assert!(live.sequence > first.sequence);
    wait_until(&mut app, |editor| {
        editor
            .published_hlod()
            .is_some_and(|published| published.index.request() == live)
    });
    assert!(output.join("active.idx").is_file());
    assert_eq!(
        app.world()
            .resource::<Editor>()
            .published_hlod()
            .unwrap()
            .built,
        1
    );
}

#[test]
fn undo_supersedes_source_backed_move_while_placement_catalog_is_locked() {
    const SPACE: &str = "courtyard";
    const ID: &str = "sculpture-west";
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("derived");
    let SculptureFixture {
        raw,
        cooked,
        recipe,
        ..
    } = sculpture_fixture(directory.path());
    let loose = Arc::new(Vfs::new(vec![Mount::loose(&raw).unwrap()]));
    let world = WorldEditor::open_index(|key| loose.read(key)).unwrap();
    let mut editor = Editor::new(world, directory.path().join("edits"));
    editor.enable_hlod(recipe, output.clone()).unwrap();
    editor
        .attach_hlod_base(&cooked, &raw, loose.clone())
        .unwrap();
    load_courtyard(&mut editor, &loose);
    let original = editor.world.scene(SPACE).unwrap().placements[0].pose;
    let mut moved = original;
    moved.translation[0] = 0.25;

    AsyncComputeTaskPool::get_or_init(TaskPool::default);
    IoTaskPool::get_or_init(TaskPool::default);
    let mut app = App::new();
    app.insert_resource(editor)
        .init_resource::<Updates>()
        .add_systems(
            Update,
            (editor::poll_hlod, |mut updates: ResMut<Updates>| {
                updates.0 += 1
            }),
        );
    wait_until(&mut app, |editor| editor.published_hlod().is_some());
    let previous = app
        .world()
        .resource::<Editor>()
        .published_hlod()
        .unwrap()
        .index
        .request();
    let caches = output.join("editor-placement-source");
    let mut caches = fs::read_dir(caches).unwrap();
    let cache = caches.next().unwrap().unwrap().path();
    assert!(caches.next().is_none());
    let active = cache.join("active.idx");
    let original_catalog = fs::read(&active).unwrap();
    let catalog_gate = cache.join("catalog.lock");
    let held = open_lock(&catalog_gate);
    held.lock_shared().unwrap();
    let publisher_gate = open_lock(&cache.join("publish.lock"));

    assert!(
        app.world_mut()
            .resource_mut::<Editor>()
            .world
            .set_placement_pose(SPACE, ID, moved)
            .unwrap()
    );
    let before = app.world().resource::<Updates>().0;
    // The shared catalog gate permits the warm read and prevents atomic
    // replacement. Observing the Move holding the separate publisher lock
    // proves it reached publication, past the old last cancellation check.
    wait_until(&mut app, |editor| {
        if !matches!(
            &editor.hlod.as_ref().unwrap().worker,
            Some((request, Worker::Source(_))) if request.sequence > previous.sequence
        ) {
            return false;
        }
        match publisher_gate.try_lock_shared() {
            Err(TryLockError::WouldBlock) => true,
            Ok(()) => {
                publisher_gate.unlock().unwrap();
                false
            }
            Err(error) => panic!("could not inspect placement publisher lock: {error}"),
        }
    });
    app.update();
    assert!(app.world().resource::<Updates>().0 > before + 1);
    let moved_request = app
        .world()
        .resource::<Editor>()
        .hlod
        .as_ref()
        .unwrap()
        .request();
    assert!(app.world().resource::<Editor>().published_hlod().is_none());
    assert!(app.world_mut().resource_mut::<Editor>().world.undo());

    // Undo needs no placement write because the private catalog must still
    // describe the original state. An obsolete Move must release the sole
    // worker slot without first obtaining permission to publish its catalog.
    wait_until(&mut app, |editor| {
        editor
            .published_hlod()
            .is_some_and(|published| published.index.request().sequence > moved_request.sequence)
    });
    assert!(matches!(
        open_lock(&catalog_gate).try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    assert_eq!(fs::read(&active).unwrap(), original_catalog);
    let editor = app.world().resource::<Editor>();
    assert_eq!(
        editor.world.scene(SPACE).unwrap().placements[0].pose,
        original
    );
    assert_eq!(editor.published_hlod().unwrap().reused, 1);
}

fn load_courtyard(editor: &mut Editor, source: &Vfs) {
    let scene = editor
        .world
        .begin_scene_load("courtyard")
        .unwrap()
        .load(|key| source.read(key))
        .unwrap();
    assert!(editor.world.install_scene(scene));
}

fn offer(editor: &mut Editor, pages: Arc<PlacementPages>) -> HlodRequest {
    let rebuild = editor.hlod.as_mut().unwrap();
    let request = rebuild.request.unwrap();
    assert!(rebuild.accept_source(request, pages, &editor.world));
    request
}

fn wait_until(app: &mut App, predicate: impl Fn(&Editor) -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        app.update();
        let editor = app.world().resource::<Editor>();
        if predicate(editor) {
            return;
        }
        assert!(
            Instant::now() < until,
            "{}",
            editor.hlod.as_ref().unwrap().status()
        );
        thread::sleep(Duration::from_millis(1));
    }
}

fn open_lock(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap()
}

// Use one supported mesh from the real Portal Lab authoring source. The
// surrounding primitives and terrain are outside this publication test.
struct SculptureFixture {
    raw: PathBuf,
    cooked: PathBuf,
    pages: Arc<PlacementPages>,
    recipe: HlodCookRecipe,
}

fn sculpture_fixture(root: &Path) -> SculptureFixture {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let source = Vfs::new(vec![Mount::loose(&fixture).unwrap()]);
    let index = WorldIndex::from_bytes(&source.read(WORLD_INDEX_KEY).unwrap()).unwrap();
    let room = "courtyard";
    let key = index.space(room).unwrap().scene.as_str();
    let mut scene: Value = serde_json::from_slice(&source.read(key).unwrap()).unwrap();
    scene["placements"]
        .as_array_mut()
        .unwrap()
        .retain(|row| row["id"] == "sculpture-west");
    let scene = scene.as_object_mut().unwrap();
    scene.remove("terrain");
    scene.insert("grass_patches".into(), Value::Array(Vec::new()));
    let scene = serde_json::to_vec(scene).unwrap();
    let read = |resource: &str| {
        if resource == key {
            Ok(scene.clone())
        } else {
            source.read(resource)
        }
    };
    let raw = root.join("raw-world");
    let stage = root.join("staged-world");
    let provenance = RefCell::new(AuthoringProvenance::new());
    let file = |root: &Path, resource: &str| {
        let path = root.join(resource);
        fs::create_dir_all(path.parent().unwrap())?;
        File::create(path)
    };
    use std::io::Write;
    CookOptions {
        placement_pages: true,
    }
    .cook_to(
        |resource| {
            let bytes = read(resource)?;
            file(&raw, resource)?.write_all(&bytes)?;
            provenance.borrow_mut().observe_record(resource, &bytes);
            Ok(bytes)
        },
        |resource, bytes| file(&stage, resource)?.write_all(bytes),
        |resource, len| {
            source.copy_exact_to(resource, len, &mut file(&raw, resource)?)?;
            source.copy_exact_to(resource, len, &mut file(&stage, resource)?)?;
            let fingerprint = source.resource_fingerprint(resource, len)?.fingerprint;
            provenance.borrow_mut().observe_asset(resource, fingerprint);
            Ok(())
        },
    )
    .unwrap();
    file(&stage, PROVENANCE_KEY)
        .unwrap()
        .write_all(&provenance.into_inner().to_bytes().unwrap())
        .unwrap();
    let staged = Vfs::new(vec![Mount::loose(&stage).unwrap()]);
    let cooked = root.join("cooked-world");
    mundus_vfs::publish(&staged, &cooked).unwrap();
    let packed = Vfs::new(vec![Mount::packed(&cooked).unwrap()]);
    let world = WorldIndex::from_bytes(&packed.read(WORLD_INDEX_KEY).unwrap()).unwrap();
    let pages = Arc::new(PlacementPages::read(&packed, Arc::new(world), room).unwrap());

    let recipe = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../mundus-cook/tests/fixtures/coastal-shore/hlod-recipe.json");
    let mut recipe: Value = serde_json::from_slice(&fs::read(recipe).unwrap()).unwrap();
    recipe["world"] = "portal-lab".into();
    recipe["space"] = room.into();
    recipe["scope"]["min_cell"] = serde_json::json!([-1, 0]);
    recipe["scope"]["max_cell"] = serde_json::json!([-1, 0]);
    recipe["terrain"] = Value::Null;
    recipe["limits"]["editor_source"] = serde_json::json!({
        "world_bytes": 1048576,
        "provenance_bytes": 1048576,
        "raw_input_bytes": 134217728,
        "asset_resources": 64,
        "placement_source_bytes": 134217728,
        "placement_metadata_bytes": 67108864,
        "placement_staged_bytes": 16777216,
        "placement_write_bytes": 16777216,
        "placements": 10000,
        "move_records": 4096
    });
    let recipes = root.join("recipes");
    fs::create_dir(&recipes).unwrap();
    fs::write(recipes.join("recipe.json"), recipe.to_string()).unwrap();
    let recipes = Vfs::new(vec![Mount::loose(&recipes).unwrap()]);
    let recipe = HlodCookRecipe::read(&recipes, "recipe.json").unwrap();
    SculptureFixture {
        raw,
        cooked,
        pages,
        recipe,
    }
}
