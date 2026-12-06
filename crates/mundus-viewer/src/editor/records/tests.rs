use super::*;
use crate::{records_host, residency::Budgets};
use bevy::tasks::{IoTaskPool, TaskPool};
use mundus_vfs::Mount;
use mundus_world::{NativeWorld, WORLD_INDEX_KEY, WorldIndex};
use serde_json::json;
use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};

fn poll_transaction(app: &mut App) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.world().resource::<Workspace>().transaction.is_some() {
        assert!(Instant::now() < deadline, "Records preview did not finish");
        app.update();
        thread::sleep(Duration::from_millis(1));
    }
}

fn preview(app: &mut App, key: &RecordKey, pointer: &str, value: Value) {
    app.world_mut()
        .resource_scope(|world, mut workspace: Mut<Workspace>| {
            let mut candidate = workspace.visible.view(key).unwrap().to_document();
            *candidate.pointer_mut(pointer).unwrap() = value;
            workspace
                .preview_value(world.resource::<SceneIndex>(), key.clone(), candidate)
                .unwrap();
        });
    poll_transaction(app);
}

fn sculpture_color(app: &App) -> [f32; 3] {
    let index = app.world().resource::<SceneIndex>();
    let slot = index.2.bases["sculpture"];
    index.0.render_bases()[slot].color
}

#[test]
fn invalid_native_preview_keeps_the_accepted_workspace() {
    IoTaskPool::get_or_init(TaskPool::new);
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let mount = Mount::loose(&source).unwrap();
    let assets = Arc::new(Vfs::new(vec![mount.clone()]));
    let header = Arc::new(WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap());
    let writable = tempfile::tempdir().unwrap();
    let mut prepared = records_host::open(
        records_host::Inputs {
            installed_records: None,
            installed_owners: None,
            mod_target: None,
            authoring_targets: None,
            carry: None,
            browse: false,
            placements: Default::default(),
            terrain_roots: Default::default(),
            portable_cache: None,
            assets: &assets,
            base_mounts: &[mount],
            overlay_paths: &[],
            header: &header,
            authoring: true,
            writable: Some(writable.path()),
            weapon_queries: &[],
            input_paths: &[source.as_path()],
            cache_override: None,
            memory: Default::default(),
        },
        || true,
    )
    .unwrap()
    .unwrap();
    let scene = SceneIndex::new(Arc::new(
        NativeWorld::new(header, prepared.catalog.clone()).unwrap(),
    ));
    let textures = TextureStream::new(
        assets.clone(),
        scene.0.textures(),
        Budgets::default(),
        false,
        Duration::ZERO,
        None,
    )
    .unwrap();
    let meshes = MeshStream::for_scene(
        assets.clone(),
        &scene,
        Budgets::default(),
        Duration::ZERO,
        None,
    )
    .unwrap();
    let mut app = App::new();
    prepared.install_records(&mut app);
    app.insert_resource(prepared.editor.take().unwrap())
        .insert_resource(scene)
        .insert_resource(Stream::new(assets, Duration::ZERO))
        .insert_resource(textures)
        .insert_resource(meshes)
        .add_systems(Update, poll);

    let sculpture = "mundus.base:0x10".parse().unwrap();
    let material = "mundus.base:0x1".parse().unwrap();
    preview(&mut app, &material, "/color", json!([0.11, 0.22, 0.33]));
    preview(&mut app, &material, "/color", json!([0.21, 0.32, 0.43]));
    app.world_mut()
        .resource_scope(|world, mut workspace: Mut<Workspace>| {
            workspace
                .prepare(world.resource::<SceneIndex>(), Action::Undo)
                .unwrap();
        });
    poll_transaction(&mut app);
    assert_eq!(sculpture_color(&app), [0.11, 0.22, 0.33]);

    let accepted = app.world().resource::<SessionRecords>().current();
    let catalog = app.world().resource::<SceneIndex>().0.catalog().clone();
    let workspace = app.world().resource::<Workspace>();
    assert!(Arc::ptr_eq(&accepted, &workspace.visible));
    assert!(workspace.dirty);
    let document = workspace.document().unwrap().clone();
    let generation = workspace.generation;
    let [undo] = workspace.undo.as_slice() else {
        panic!("one accepted material edit expected in Undo");
    };
    let [redo] = workspace.redo.as_slice() else {
        panic!("one material edit expected in Redo");
    };
    let undo = undo.after.clone();
    let redo = redo.after.clone();

    let missing_mesh = "world/portal-lab/meshes/missing.mesh";
    preview(
        &mut app,
        &sculpture,
        "/visual/geometry/mesh",
        json!(missing_mesh),
    );
    let workspace = app.world().resource::<Workspace>();
    assert!(
        workspace.status.contains("no mesh descriptor"),
        "{}",
        workspace.status
    );
    assert!(workspace.status.contains(missing_mesh));
    assert!(Arc::ptr_eq(&accepted, &workspace.visible));
    assert!(Arc::ptr_eq(
        &accepted,
        &app.world().resource::<SessionRecords>().current()
    ));
    assert!(Arc::ptr_eq(
        &catalog,
        app.world().resource::<SceneIndex>().0.catalog()
    ));
    assert!(Arc::ptr_eq(&document, workspace.document().unwrap()));
    assert_eq!(workspace.generation, generation);
    assert!(workspace.dirty);
    assert_eq!(workspace.undo.len(), 1);
    assert_eq!(workspace.redo.len(), 1);
    assert_eq!(workspace.undo[0].after, undo);
    assert_eq!(workspace.redo[0].after, redo);
    assert_eq!(sculpture_color(&app), [0.11, 0.22, 0.33]);

    preview(&mut app, &material, "/color", json!([0.31, 0.42, 0.53]));
    let workspace = app.world().resource::<Workspace>();
    let current = app.world().resource::<SessionRecords>().current();
    assert!(!Arc::ptr_eq(&accepted, &current));
    assert!(Arc::ptr_eq(&current, &workspace.visible));
    assert!(!Arc::ptr_eq(
        &catalog,
        app.world().resource::<SceneIndex>().0.catalog()
    ));
    assert_eq!(workspace.generation, generation + 1);
    assert!(workspace.dirty);
    assert_eq!(workspace.undo.len(), 2);
    assert!(workspace.redo.is_empty());
    assert_eq!(sculpture_color(&app), [0.31, 0.42, 0.53]);
}

#[test]
fn deferred_field_edit_keeps_other_fields_from_the_newly_opened_winner() {
    let original = serde_json::json!({"damage": 10, "massGrams": 800});
    let edited = serde_json::json!({"damage": 19, "massGrams": 800});
    let mut new_winner = serde_json::json!({"damage": 12, "massGrams": 900, "label": "Custom"});
    super::apply_field_changes(&mut new_winner, &original, edited);
    assert_eq!(
        new_winner,
        serde_json::json!({"damage": 19, "massGrams": 900, "label": "Custom"})
    );
}

fn egui_key_press(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

fn run_egui_pass(
    context: &egui::Context,
    focused: bool,
    events: Vec<egui::Event>,
    draw: impl FnMut(&mut egui::Ui),
) {
    let input = egui::RawInput {
        focused,
        events,
        ..default()
    };
    let mut output = context.run_ui(input, draw);
    output.textures_delta.clear();
}

#[test]
fn tab_focused_button_keeps_records_undo() {
    let context = egui::Context::default();
    let button = |ui: &mut egui::Ui| ui.button("Ordinary button");
    run_egui_pass(&context, true, vec![], |root| {
        egui::CentralPanel::default().show(root, button);
    });
    let tab = egui_key_press(egui::Key::Tab, egui::Modifiers::NONE);
    run_egui_pass(&context, true, vec![tab], |root| {
        let response = egui::CentralPanel::default().show(root, button).inner;
        assert!(response.has_focus());
    });
    let undo = egui_key_press(egui::Key::Z, egui::Modifiers::COMMAND);
    run_egui_pass(&context, true, vec![undo], |root| {
        let response = egui::CentralPanel::default().show(root, button).inner;
        assert!(response.has_focus());
        assert!(matches!(
            records_shortcut(&context, false, true, false),
            Some(UiAction::Undo)
        ));
        assert!(records_shortcut(&context, false, true, false).is_none());
    });
}

#[test]
fn text_edit_keeps_its_undo_when_focus_stays_or_is_released() {
    use egui::{Event, Key, Modifiers};
    for enter in [false, true] {
        let context = egui::Context::default();
        let mut text = String::from("81");
        run_egui_pass(&context, true, vec![], |root| {
            egui::CentralPanel::default().show(root, |ui| {
                ui.text_edit_singleline(&mut text).request_focus();
            });
        });
        run_egui_pass(&context, true, vec![Event::Text("5".into())], |root| {
            egui::CentralPanel::default().show(root, |ui| {
                ui.text_edit_singleline(&mut text);
            });
        });
        assert_eq!(text, "815");

        let mut events = vec![egui_key_press(Key::Z, Modifiers::COMMAND)];
        if enter {
            events.push(egui_key_press(Key::Enter, Modifiers::NONE));
        }
        run_egui_pass(&context, true, events, |root| {
            let text_focused_at_start = context.text_edit_focused();
            assert!(text_focused_at_start);
            egui::CentralPanel::default().show(root, |ui| {
                ui.text_edit_singleline(&mut text);
            });
            assert_eq!(context.text_edit_focused(), !enter);
            assert!(context.input(|input| input.key_pressed(Key::Z)));
            assert!(records_shortcut(&context, text_focused_at_start, true, false).is_none());
            if !enter {
                assert!(records_shortcut(&context, false, true, false).is_none());
            }
        });
        assert_eq!(text, "81");
    }
}

#[test]
fn unavailable_redo_cannot_undo() {
    use egui::{Key, Modifiers};
    let context = egui::Context::default();
    let redo = egui_key_press(Key::Z, Modifiers::COMMAND | Modifiers::SHIFT);
    run_egui_pass(&context, true, vec![redo.clone()], |_| {
        assert!(records_shortcut(&context, false, true, false).is_none());
        assert!(context.input(|input| input.key_pressed(Key::Z)));
    });
    run_egui_pass(&context, true, vec![redo], |_| {
        assert!(matches!(
            records_shortcut(&context, false, true, true),
            Some(UiAction::Redo)
        ));
    });
    let redo_alias = egui_key_press(Key::Y, Modifiers::COMMAND);
    run_egui_pass(&context, true, vec![redo_alias], |_| {
        assert!(matches!(
            records_shortcut(&context, false, false, true),
            Some(UiAction::Redo)
        ));
    });
    let alt_undo = egui_key_press(Key::Z, Modifiers::COMMAND | Modifiers::ALT);
    run_egui_pass(&context, true, vec![alt_undo], |_| {
        assert!(records_shortcut(&context, false, true, false).is_none());
    });
    let undo = egui_key_press(Key::Z, Modifiers::COMMAND);
    run_egui_pass(&context, false, vec![undo], |_| {
        assert!(records_shortcut(&context, false, true, false).is_none());
    });
}
