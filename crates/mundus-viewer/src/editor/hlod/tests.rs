use std::fs::{self, File, OpenOptions, TryLockError};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use bevy::tasks::TaskPool;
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
    let (world, pages, recipe) = sculpture_fixture(directory.path());
    let mut editor = Editor::new(world, directory.path().join("edits"));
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
fn sculpture_fixture(root: &Path) -> (WorldEditor, Arc<PlacementPages>, HlodCookRecipe) {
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
    let editor = WorldEditor::open(&read).unwrap();

    let stage = root.join("staged-world");
    let file = |resource: &str| {
        let path = stage.join(resource);
        fs::create_dir_all(path.parent().unwrap())?;
        File::create(path)
    };
    use std::io::Write;
    CookOptions {
        placement_pages: true,
    }
    .cook_to(
        read,
        |resource, bytes| file(resource)?.write_all(bytes),
        |resource, len| source.copy_exact_to(resource, len, &mut file(resource)?),
    )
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
    let recipes = root.join("recipes");
    fs::create_dir(&recipes).unwrap();
    fs::write(recipes.join("recipe.json"), recipe.to_string()).unwrap();
    let recipes = Vfs::new(vec![Mount::loose(&recipes).unwrap()]);
    let recipe = HlodCookRecipe::read(&recipes, "recipe.json").unwrap();
    (editor, pages, recipe)
}
