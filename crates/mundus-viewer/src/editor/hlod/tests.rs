use std::cell::RefCell;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use bevy::tasks::TaskPool;
use mundus_cook::source_provenance::{AuthoringProvenance, KEY as PROVENANCE_KEY};
use mundus_vfs::Mount;
use mundus_world::hlod::{HlodLevel, HlodNode};
use mundus_world::{CookOptions, WORLD_INDEX_KEY, WorldIndex};
use serde_json::Value;

use super::*;
use crate::editor::{self, Editor};

mod forest_upper;

#[derive(Resource, Default)]
struct Updates(usize);

#[test]
fn surface_preview_rebinds_only_affected_room_and_keeps_source_proof() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("derived");
    fs::create_dir(&output).unwrap();
    let SculptureFixture {
        raw,
        cooked,
        recipe,
        ..
    } = sculpture_fixture(directory.path());
    let loose = Arc::new(Vfs::new(vec![Mount::loose(&raw).unwrap()]));
    let world = WorldEditor::open_index_with_catalog(
        |key| loose.read(key),
        |header| {
            Ok(crate::test_content::world(&loose, header.clone())
                .catalog()
                .clone())
        },
    )
    .unwrap();
    let mut editor = Editor::new(world, directory.path().join("edits"));
    editor.enable_hlod(recipe, output.clone()).unwrap();
    editor
        .attach_hlod_base(&cooked, &raw, loose.clone())
        .unwrap();
    load_courtyard(&mut editor, &loose);

    let world = &editor.world;
    let rebuild = editor.hlod.as_mut().unwrap();
    let source = rebuild.source.clone().unwrap();
    let snapshot = || {
        world
            .placement_source("courtyard", source.max_moves())
            .unwrap()
            .unwrap()
    };
    let Ok((before, verified)) = source.resolve(
        None,
        &rebuild.target,
        &output,
        snapshot(),
        world.index(),
        || true,
    ) else {
        panic!("the ordinary cooked source must verify before the edit");
    };
    rebuild.pages = Some(before.pages.clone());
    rebuild.verified = Some(verified.clone());

    let mut document = crate::test_content::portal_document();
    let change_color = |document: &mut mundus_records::storage::PackageDocument, key: &str| {
        let key: mundus_records::RecordKey = key.parse().unwrap();
        let record = document
            .records
            .iter_mut()
            .find(|record| record.key == key)
            .unwrap();
        record.value.as_mut().unwrap()["color"] = serde_json::json!([0.11, 0.22, 0.33]);
    };
    let header = world.index().header();
    change_color(&mut document, "mundus.base:0x23");
    let unrelated = crate::test_content::from_document(&loose, header.clone(), &document);
    rebuild.set_world(&unrelated, world);
    assert!(Arc::ptr_eq(rebuild.pages.as_ref().unwrap(), &before.pages));

    change_color(&mut document, "mundus.base:0x1");
    let related = crate::test_content::from_document(&loose, header.clone(), &document);
    rebuild.set_world(&related, world);
    assert!(rebuild.pages.is_none());
    assert!(Arc::ptr_eq(rebuild.verified.as_ref().unwrap(), &verified));
    let Ok((after, proof)) = source.resolve(
        rebuild.verified.clone(),
        &rebuild.target,
        &output,
        snapshot(),
        &related,
        || true,
    ) else {
        panic!("the RGB change must rebind the verified spatial source");
    };
    assert!(Arc::ptr_eq(&proof, &verified));
    assert_eq!(before.authority, after.authority);
    let color = |pages: &PlacementPages| {
        let native = pages.source().1;
        native.render_bases()[native.base_slot("sculpture").unwrap()].color
    };
    assert_eq!(color(&before.pages), [0.8, 0.6, 0.4]);
    assert_eq!(color(&after.pages), [0.11, 0.22, 0.33]);
}

#[test]
fn held_pack_lock_keeps_editor_updates_live_and_withdrawn_publish_cancels() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("derived");
    fs::create_dir(&output).unwrap();
    let SculptureFixture {
        raw, pages, recipe, ..
    } = sculpture_fixture(directory.path());
    let raw = Vfs::new(vec![Mount::loose(&raw).unwrap()]);
    let world = WorldEditor::open_index_with_catalog(
        |key| raw.read(key),
        |header| {
            Ok(crate::test_content::world(&raw, header.clone())
                .catalog()
                .clone())
        },
    )
    .unwrap();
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
fn compact_editor_reopens_after_concurrent_manifest_publication() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("derived");
    let SculptureFixture {
        raw, pages, recipe, ..
    } = sculpture_fixture(directory.path());
    let raw = Vfs::new(vec![Mount::loose(&raw).unwrap()]);
    let world = WorldEditor::open_index_with_catalog(
        |key| raw.read(key),
        |header| {
            Ok(crate::test_content::world(&raw, header.clone())
                .catalog()
                .clone())
        },
    )
    .unwrap();
    let mut editor = Editor::new(world, directory.path().join("edits"));
    load_courtyard(&mut editor, &raw);
    let before = recipe.open_store(&output).unwrap();
    editor.enable_hlod(recipe, output.clone()).unwrap();
    let request = offer(&mut editor, pages.clone());
    let rebuild = editor.hlod.as_mut().unwrap();
    let recipe = rebuild.recipe.as_ref().unwrap();
    let editor_work = hlod::prepare_pages(&pages, recipe, &before, request, None).unwrap();
    let competing_work = hlod::prepare_pages(&pages, recipe, &before, request, None).unwrap();
    let published = competing_work.publish(request, None).unwrap().publication;
    assert_eq!(published.built, 1);
    let competing_catalogue = fs::read(output.join("active.idx")).unwrap();

    AsyncComputeTaskPool::get_or_init(TaskPool::default);
    IoTaskPool::get_or_init(TaskPool::default);
    // Deliver the editor's fully staged cook after the other writer has won.
    rebuild.issued = true;
    rebuild.start_publish(request, editor_work);
    let mut app = App::new();
    app.insert_resource(editor)
        .add_systems(Update, editor::poll_hlod);
    wait_until(&mut app, |editor| editor.published_hlod().is_some());

    let editor = app.world().resource::<Editor>();
    let recovered = editor.published_hlod().unwrap();
    assert_eq!(recovered.index.request(), request);
    assert_eq!(recovered.reused, 1);
    assert_eq!(
        fs::read(output.join("active.idx")).unwrap(),
        competing_catalogue
    );
}

#[test]
fn compact_editor_refuses_publication_when_source_changes_behind_catalogue_gate() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("derived");
    let SculptureFixture {
        raw,
        cooked,
        recipe,
        ..
    } = sculpture_fixture(directory.path());
    let loose = Arc::new(Vfs::new(vec![Mount::loose(&raw).unwrap()]));
    let configure_editor = |recipe| {
        let world = WorldEditor::open_index_with_catalog(
            |key| loose.read(key),
            |header| {
                Ok(crate::test_content::world(&loose, header.clone())
                    .catalog()
                    .clone())
            },
        )
        .unwrap();
        let mut editor = Editor::new(world, directory.path().join("edits"));
        editor.enable_hlod(recipe, output.clone()).unwrap();
        editor
            .attach_hlod_base(&cooked, &raw, loose.clone())
            .unwrap();
        load_courtyard(&mut editor, &loose);
        editor
    };
    fs::create_dir(&output).unwrap();
    let catalogue_gate = open_lock(&output.join("catalog.lock"));
    catalogue_gate.lock_shared().unwrap();
    let publisher_gate = open_lock(&output.join("publish.lock"));

    AsyncComputeTaskPool::get_or_init(TaskPool::default);
    IoTaskPool::get_or_init(TaskPool::default);
    let mut app = App::new();
    app.insert_resource(configure_editor(recipe))
        .add_systems(Update, editor::poll_hlod);
    wait_until(&mut app, |editor| {
        if !matches!(
            editor.hlod.as_ref().unwrap().worker,
            Some((_, Worker::Publish(_)))
        ) {
            return false;
        }
        match publisher_gate.try_lock_shared() {
            Err(TryLockError::WouldBlock) => true,
            Ok(()) => {
                publisher_gate.unlock().unwrap();
                false
            }
            Err(error) => panic!("could not inspect HLOD publisher lock: {error}"),
        }
    });
    let active = output.join("active.idx");
    assert!(!active.exists());
    let world_file = raw.join(WORLD_INDEX_KEY);
    let original = fs::read(&world_file).unwrap();
    let mut replacement = original.clone();
    replacement.push(b'\n');
    fs::write(&world_file, replacement).unwrap();
    catalogue_gate.unlock().unwrap();

    // Observe the worker directly. Main-thread proof polling cannot rescue a
    // disk commit when the external write lands between frames.
    let Some((_, Worker::Publish(task))) = app
        .world_mut()
        .resource_mut::<Editor>()
        .hlod
        .as_mut()
        .unwrap()
        .worker
        .take()
    else {
        panic!("current compact HLOD publication worker disappeared");
    };
    let completion = block_on(task);
    assert!(
        !active.exists(),
        "publisher committed after losing its source proof"
    );
    assert!(completion.is_err());
    wait_until(&mut app, |editor| {
        editor.hlod.as_ref().unwrap().source_invalidated
    });

    fs::write(&world_file, original).unwrap();
    let recipes = Vfs::new(vec![
        Mount::loose(&directory.path().join("recipes")).unwrap(),
    ]);
    app.insert_resource(configure_editor(
        HlodCookRecipe::read(&recipes, "recipe.json").unwrap(),
    ));
    wait_until(&mut app, |editor| editor.published_hlod().is_some());
    assert!(active.is_file());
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
    let world = WorldEditor::open_index_with_catalog(
        |key| loose.read(key),
        |header| {
            Ok(crate::test_content::world(&loose, header.clone())
                .catalog()
                .clone())
        },
    )
    .unwrap();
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

    let set_move = |app: &mut App| {
        assert!(
            app.world_mut()
                .resource_mut::<Editor>()
                .world
                .set_placement_pose(SPACE, ID, moved)
                .unwrap()
        );
    };
    set_move(&mut app);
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

    set_move(&mut app);
    wait_until(&mut app, |editor| {
        matches!(
            &editor.hlod.as_ref().unwrap().worker,
            Some((request, Worker::Source(_))) if request.sequence > moved_request.sequence
        ) && publisher_locked(&publisher_gate)
    });
    let world_file = raw.join(WORLD_INDEX_KEY);
    let mut replacement = fs::read(&world_file).unwrap();
    replacement.push(b'\n');
    fs::write(world_file, replacement).unwrap();
    held.unlock().unwrap();
    wait_for_publisher_idle(&publisher_gate);
    assert!(
        fs::read(&active).unwrap() == original_catalog,
        "placement source publisher committed after losing its source proof"
    );
    wait_until(&mut app, |editor| {
        editor.hlod.as_ref().unwrap().source_invalidated
    });
}

#[test]
fn forest_editor_reconciles_exact_move_undo_and_rejects_expired_publication() {
    forest_editor_reconcile_round_trip(true);
}

#[test]
fn seedless_forest_editor_reuses_game_demand_and_reconciles_only_edited_cells() {
    forest_editor_reconcile_round_trip(false);
}

fn forest_editor_reconcile_round_trip(startup_seeds: bool) {
    const SPACE: &str = "courtyard";
    const ID: &str = "sculpture-west";
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("derived");
    let SculptureFixture { raw, cooked, .. } =
        sculpture_fixture_with_rows(directory.path(), |rows| {
            rows[0].as_object_mut().unwrap().remove("marker");
            let mut control = rows[0].clone();
            control["id"] = "sculpture-control".into();
            control["pose"]["translation"][2] = serde_json::json!(-0.2);
            rows.push(control);
        });
    let policy_dir = directory.path().join("policy");
    let settings = policy_dir.join("settings");
    fs::create_dir_all(&settings).unwrap();
    let policy = serde_json::json!({
        "version": 1,
        "world": "portal-lab",
        "space": SPACE,
        "profile": "forest-editor-proof",
        "bases": ["sculpture"],
        "mesh_lod": 2,
        "startup_parents": if startup_seeds { serde_json::json!([[-1, 0], [-1, -1]]) } else { serde_json::json!([]) },
        "limits": {
            "metadata_bytes": 65536, "product_bytes": 262144,
            "staged_product_bytes": 1048576, "write_bytes": 2097152,
            "source_payload_bytes": 1048576, "working_bytes": 2097152,
            "max_rows_per_node": 4096, "jobs_per_window": 1,
            "editor_source": {
                "world_bytes": 1048576, "provenance_bytes": 1048576,
                "raw_input_bytes": 134217728, "asset_resources": 64,
                "placement_source_bytes": 134217728, "placement_metadata_bytes": 67108864,
                "placement_staged_bytes": 16777216, "placement_write_bytes": 16777216,
                "placements": 10000, "move_records": 4096
            }
        }
    });
    fs::write(
        settings.join("forest-node-packets.json"),
        policy.to_string(),
    )
    .unwrap();
    fs::write(
        settings.join("packed-placements.json"),
        br#"{"version":1,"budget":{"world_bytes":1048576,"source_bytes":4194304,
        "metadata_bytes":4194304,"staged_bytes":4194304,"published_bytes":4194304,
        "max_placements":1024,"max_override_ids":16,"max_rooms":2}}"#,
    )
    .unwrap();
    let policy_pack = directory.path().join("policy-pack");
    let staged = Vfs::new(vec![Mount::loose(&policy_dir).unwrap()]);
    mundus_vfs::publish(&staged, &policy_pack).unwrap();
    let game_vfs = Arc::new(Vfs::new(vec![
        Mount::packed(&cooked).unwrap(),
        Mount::packed(&policy_pack).unwrap(),
    ]));
    let game_policy = ForestPacketPolicy::read_optional(&game_vfs)
        .unwrap()
        .unwrap();
    let game = crate::placement_startup::Startup::prepare(
        game_vfs,
        &cooked,
        &[&cooked, &policy_pack],
        Some(&output),
        None,
        Some(("portal-lab", SPACE)),
    )
    .unwrap();
    let (game_pages, _) = game.cut.as_ref().unwrap().room(SPACE).unwrap();
    let derived = crate::placement_startup::forest_product_store(
        &output,
        &cooked,
        &[&raw, &cooked, &policy_dir],
    )
    .unwrap();
    assert_eq!(game.forest_products.as_deref(), Some(derived.as_path()));
    assert_ne!(
        crate::placement_startup::forest_product_store(
            &output,
            &policy_pack,
            &[&cooked, &policy_pack],
        )
        .unwrap(),
        derived,
    );
    assert!(
        crate::placement_startup::forest_product_store(&raw, &cooked, &[&raw, &cooked]).is_err()
    );
    let visible_parents =
        [[-1, -1], [-1, 0]].map(|cell| HlodNode::new(HlodLevel::Cell256, cell).unwrap());
    assert_eq!(
        game_policy.startup_parents(),
        if startup_seeds {
            &visible_parents[..]
        } else {
            &[]
        }
    );
    let reconcile_game = |sequence| {
        mundus_cook::hlod::forest_packets::reconcile(
            game_pages,
            &game_policy,
            &visible_parents,
            &derived,
            HlodRequest {
                source_generation: 1,
                sequence,
            },
            || true,
            || true,
        )
        .unwrap()
    };
    let cold_game = reconcile_game(1);
    assert_eq!(cold_game.hits, 0);
    assert_eq!(cold_game.nodes.len(), 2);
    assert!(cold_game.publication.is_some());
    let active = derived.join("active.idx");
    let game_catalog = fs::read(&active).unwrap();

    let loose = Arc::new(Vfs::new(vec![Mount::loose(&raw).unwrap()]));
    assert!(
        ForestPacketPolicy::read_editor_optional(&loose, None)
            .unwrap()
            .is_none()
    );
    let configure_editor = || {
        let world = WorldEditor::open_index_with_catalog(
            |key| loose.read(key),
            |header| {
                Ok(crate::test_content::world(&loose, header.clone())
                    .catalog()
                    .clone())
            },
        )
        .unwrap();
        let mut editor = Editor::new(world, directory.path().join("edits"));
        let forest = ForestPacketPolicy::read_editor_optional(&loose, Some(&policy_dir))
            .unwrap()
            .unwrap();
        editor
            .enable_hlod_products(None, Some((forest, derived.clone())), output.clone())
            .unwrap();
        editor
            .attach_hlod_base(&cooked, &raw, loose.clone())
            .unwrap();
        load_courtyard(&mut editor, &loose);
        editor
    };
    let editor = configure_editor();
    let mut moved = editor.world.scene(SPACE).unwrap().placements[0].pose;
    moved.translation[0] = 0.25;
    let set_move = |app: &mut App| {
        assert!(
            app.world_mut()
                .resource_mut::<Editor>()
                .world
                .set_placement_pose(SPACE, ID, moved)
                .unwrap()
        );
    };
    let undo = |app: &mut App| {
        assert!(app.world_mut().resource_mut::<Editor>().world.undo());
    };
    AsyncComputeTaskPool::get_or_init(TaskPool::default);
    IoTaskPool::get_or_init(TaskPool::default);
    let mut app = App::new();
    app.insert_resource(editor)
        .add_systems(Update, editor::poll_hlod);
    wait_until(&mut app, |editor| {
        if startup_seeds {
            forest_publication(editor).is_some()
        } else {
            editor.hlod.as_ref().unwrap().status() == "No forest packets requested"
        }
    });
    let editor = app.world().resource::<Editor>();
    let first = editor.hlod.as_ref().unwrap().request();
    if startup_seeds {
        let report = forest_publication(editor).unwrap();
        assert_eq!(report.nodes, cold_game.nodes);
        assert_eq!(report.hits, 2);
        assert_eq!(report.placement_payload_bytes, 0);
        assert!(report.publication.is_none());
    } else {
        assert!(forest_publication(editor).is_none());
    }
    assert_eq!(fs::read(&active).unwrap(), game_catalog);
    let control = "hlod/portal-lab/courtyard/forest-editor-proof/node-packets/256/-1/-1";
    let control_fingerprints = || {
        let vfs = Vfs::new(vec![Mount::packed(&derived).unwrap()]);
        ["packet.bin", "receipt.json"].map(|name| {
            vfs.resource_fingerprint(&format!("{control}/{name}"), 0)
                .unwrap()
                .fingerprint
        })
    };
    let original_control = control_fingerprints();
    let report_rows = |report: &mundus_cook::hlod::forest_packets::ForestPacketReport| {
        report
            .nodes
            .iter()
            .map(|node| (node.parent.xz(), node.rows))
            .collect::<Vec<_>>()
    };
    let expected_rows = |west_rows, east_rows| {
        startup_seeds
            .then_some(([-1, -1], 1))
            .into_iter()
            .chain([([-1, 0], west_rows), ([0, 0], east_rows)])
            .collect::<Vec<_>>()
    };
    set_move(&mut app);
    wait_until(&mut app, |editor| {
        forest_publication(editor).is_some_and(|report| report.request.sequence > first.sequence)
    });
    let report = forest_publication(app.world().resource::<Editor>()).unwrap();
    assert_eq!(report_rows(report), expected_rows(0, 1));
    assert_eq!(report.hits, usize::from(startup_seeds));
    assert_eq!(
        report.publication.as_ref().unwrap().entries.written_entries,
        5
    );
    assert_eq!(control_fingerprints(), original_control);
    let moved_request = report.request;
    undo(&mut app);
    wait_until(&mut app, |editor| {
        forest_publication(editor)
            .is_some_and(|report| report.request.sequence > moved_request.sequence)
    });
    let report = forest_publication(app.world().resource::<Editor>()).unwrap();
    assert_eq!(report_rows(report), expected_rows(1, 0));
    assert_eq!(report.hits, usize::from(startup_seeds));
    assert_eq!(control_fingerprints(), original_control);
    let warm_game = reconcile_game(2);
    assert_eq!(warm_game.nodes, cold_game.nodes);
    assert_eq!(warm_game.hits, 2);
    assert_eq!(warm_game.placement_payload_bytes, 0);
    assert!(warm_game.publication.is_none());

    let restored = report.request;
    let stable_catalog = fs::read(&active).unwrap();
    let catalog_gate = open_lock(&derived.join("catalog.lock"));
    catalog_gate.lock_shared().unwrap();
    let publisher = open_lock(&derived.join("publish.lock"));
    let wait_for_publish = |app: &mut App| {
        wait_until(app, |editor| {
            assert!(forest_publication(editor).is_none());
            match publisher.try_lock_shared() {
                Err(TryLockError::WouldBlock) => true,
                Ok(()) => {
                    publisher.unlock().unwrap();
                    false
                }
                Err(error) => panic!("could not inspect forest publisher lock: {error}"),
            }
        });
    };
    set_move(&mut app);
    wait_for_publish(&mut app);
    let withdrawn = app
        .world()
        .resource::<Editor>()
        .hlod
        .as_ref()
        .unwrap()
        .request();
    assert!(withdrawn.sequence > restored.sequence);
    undo(&mut app);
    wait_until(&mut app, |editor| {
        forest_publication(editor)
            .is_some_and(|report| report.request.sequence > withdrawn.sequence)
    });
    let report = forest_publication(app.world().resource::<Editor>()).unwrap();
    assert_eq!(report.hits, 2 + usize::from(startup_seeds));
    assert!(report.publication.is_none());
    assert_eq!(fs::read(&active).unwrap(), stable_catalog);
    catalog_gate.unlock().unwrap();

    // The watched source can change after the forest worker enters disk
    // publication, even while the main thread is between updates.
    catalog_gate.lock_shared().unwrap();
    set_move(&mut app);
    wait_for_publish(&mut app);
    let scene = raw.join("world/portal-lab/spaces/courtyard.json");
    let original_scene = fs::read(&scene).unwrap();
    let mut replacement = original_scene.clone();
    replacement.push(b'\n');
    fs::write(&scene, replacement).unwrap();
    catalog_gate.unlock().unwrap();
    wait_for_publisher_idle(&publisher);
    assert!(
        fs::read(&active).unwrap() == stable_catalog,
        "forest publisher committed after losing its source proof"
    );
    wait_until(&mut app, |editor| {
        editor.hlod.as_ref().unwrap().source_invalidated
    });
    assert!(forest_publication(app.world().resource::<Editor>()).is_none());

    fs::write(&scene, original_scene).unwrap();
    app.insert_resource(configure_editor());
    wait_until(&mut app, |editor| {
        editor.hlod.as_ref().unwrap().pages.is_some()
    });
    set_move(&mut app);
    wait_until(&mut app, |editor| {
        forest_publication(editor).is_some_and(|report| report_rows(report) == expected_rows(0, 1))
    });
    assert_eq!(control_fingerprints(), original_control);
}

fn forest_publication(
    editor: &Editor,
) -> Option<&mundus_cook::hlod::forest_packets::ForestPacketReport> {
    editor.hlod.as_ref()?.forest.as_ref()?.published()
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

fn publisher_locked(gate: &File) -> bool {
    match gate.try_lock_shared() {
        Err(TryLockError::WouldBlock) => true,
        Ok(()) => {
            gate.unlock().unwrap();
            false
        }
        Err(error) => panic!("could not inspect publisher lock: {error}"),
    }
}

fn wait_for_publisher_idle(gate: &File) {
    let until = Instant::now() + Duration::from_secs(10);
    while publisher_locked(gate) {
        assert!(Instant::now() < until, "worker still holds publisher lock");
        thread::sleep(Duration::from_millis(1));
    }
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
    sculpture_fixture_with_rows(root, |_| {})
}

fn sculpture_fixture_with_rows(
    root: &Path,
    edit_rows: impl FnOnce(&mut Vec<Value>),
) -> SculptureFixture {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let source = Vfs::new(vec![Mount::loose(&fixture).unwrap()]);
    let index = WorldIndex::from_bytes(&source.read(WORLD_INDEX_KEY).unwrap()).unwrap();
    let index_bytes = serde_json::to_vec(&index).unwrap();
    let room = "courtyard";
    let key = index.space(room).unwrap().scene.as_str();
    let mut scene: Value = serde_json::from_slice(&source.read(key).unwrap()).unwrap();
    let rows = scene["placements"].as_array_mut().unwrap();
    rows.retain(|row| row["id"] == "sculpture-west");
    edit_rows(rows);
    let scene = scene.as_object_mut().unwrap();
    scene.remove("terrain");
    scene.insert("grass_patches".into(), Value::Array(Vec::new()));
    let scene = serde_json::to_vec(scene).unwrap();
    let read = |resource: &str| {
        if resource == key {
            Ok(scene.clone())
        } else if resource == WORLD_INDEX_KEY {
            Ok(index_bytes.clone())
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
    .cook_to_with_catalog(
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
        |header| {
            Ok(crate::test_content::world(&source, header.clone())
                .catalog()
                .clone())
        },
    )
    .unwrap();
    use mundus_records::storage::{AUTHORING_KEY, RecordStore};
    file(&raw, AUTHORING_KEY)
        .unwrap()
        .write_all(&source.read(AUTHORING_KEY).unwrap())
        .unwrap();
    let registry = mundus_game::registry().unwrap();
    let store = RecordStore::open_for_cooking(&source, &registry)
        .unwrap()
        .unwrap();
    store.stage(&registry, &stage).unwrap();
    file(&stage, PROVENANCE_KEY)
        .unwrap()
        .write_all(&provenance.into_inner().to_bytes().unwrap())
        .unwrap();
    let staged = Vfs::new(vec![Mount::loose(&stage).unwrap()]);
    let cooked = root.join("cooked-world");
    mundus_vfs::publish(&staged, &cooked).unwrap();
    let packed = Vfs::new(vec![Mount::packed(&cooked).unwrap()]);
    let world = WorldIndex::from_bytes(&packed.read(WORLD_INDEX_KEY).unwrap()).unwrap();
    let native = crate::test_content::world(&packed, Arc::new(world));
    let pages = Arc::new(PlacementPages::read(&packed, native, room).unwrap());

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
