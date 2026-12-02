use std::{path::Path, time::Duration};

use super::*;
use crate::launch::{Source, open_inputs};
use egui::{Event, Pos2, RawInput};
use mundus_world::USER_LAYER_FORMAT_VERSION;

#[test]
fn editor_hlod_coalesces_committed_moves_and_waits_for_effective_pages() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layer = temp.path().join("edits");
    let (source, editor, _) = open_inputs(&[Source::Loose(fixture)], Some(&layer)).unwrap();
    let mut editor = editor.unwrap();
    let space = "courtyard";
    let scene = editor
        .world
        .begin_scene_load(space)
        .unwrap()
        .load(|key| source.read(key))
        .unwrap();
    assert!(editor.world.install_scene(scene));
    let baseline = editor.world.placement_source(space, 0).unwrap().unwrap();
    let recipe_root = temp.path().join("recipes");
    fs::create_dir(&recipe_root).unwrap();
    let recipe_file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../mundus-cook/tests/fixtures/coastal-shore/hlod-recipe.json");
    let mut recipe: serde_json::Value =
        serde_json::from_slice(&fs::read(recipe_file).unwrap()).unwrap();
    recipe["world"] = "portal-lab".into();
    recipe["space"] = space.into();
    recipe["scope"]["min_cell"] = serde_json::json!([-1, 0]);
    recipe["scope"]["max_cell"] = serde_json::json!([0, 0]);
    recipe["terrain"] = serde_json::Value::Null;
    fs::write(recipe_root.join("recipe.json"), recipe.to_string()).unwrap();
    let recipes = mundus_vfs::Vfs::new(vec![mundus_vfs::Mount::loose(&recipe_root).unwrap()]);
    let recipe = mundus_cook::hlod::HlodCookRecipe::read(&recipes, "recipe.json").unwrap();
    let output = temp.path().join("derived");
    editor.enable_hlod(recipe, output.clone()).unwrap();
    let initial = editor.hlod.as_ref().unwrap().request();
    let mut index = SceneIndex::new(Arc::new(editor.world.index().clone()));
    let mut stream = Stream::new(source, Duration::ZERO);
    let id = "portal-jamb-west";
    let original = editor
        .world
        .scene(space)
        .unwrap()
        .placements
        .iter()
        .find(|placement| placement.id == id)
        .unwrap()
        .clone();
    for x in [0.4, 1.2] {
        let mut moved = original.pose;
        moved.translation[0] = x;
        let outcome = editor.world.set_placement_pose(space, id, moved);
        assert!(editor.feedback(outcome, &mut index, &mut stream));
    }
    let pending = editor.hlod.as_ref().unwrap();
    assert_eq!(pending.space(), space);
    let moved_request = pending.request();
    assert!(moved_request.sequence > initial.sequence);
    assert_eq!(
        moved_request.source_generation,
        editor.world.scene_revision(space)
    );
    assert!(editor.world.placement_source(space, 0).is_err());
    let moved_source = editor.world.placement_source(space, 1).unwrap().unwrap();
    assert_eq!(moved_source.world, baseline.world);
    assert_eq!(moved_source.scene, baseline.scene);
    assert_eq!(moved_source.revision, moved_request.source_generation);
    let [moved] = moved_source.moves.as_slice() else {
        panic!("repeated moves coalesce into one authored row");
    };
    assert_eq!(moved.id, original.id);
    assert_eq!(moved.pose.translation[0], 1.2);
    use mundus_world::hlod::HlodGroupCell;
    assert_eq!(
        HlodGroupCell::for_placement(&original),
        HlodGroupCell::Cell([-1, 0])
    );
    assert_eq!(
        HlodGroupCell::for_placement(moved),
        HlodGroupCell::Cell([0, 0])
    );

    let invalid = editor
        .world
        .set_placement_pose(space, "no-such-placement", original.pose);
    assert!(!editor.feedback(invalid, &mut index, &mut stream));
    assert_eq!(editor.hlod.as_ref().unwrap().request(), moved_request);
    {
        let Editor { world, hlod, .. } = &mut editor;
        hlod.as_mut().unwrap().poll(world);
    }
    assert!(editor.published_hlod().is_none());
    assert!(!output.exists());

    assert!(editor.undo(&mut index, &mut stream));
    assert!(editor.undo(&mut index, &mut stream));
    let restored = editor.world.placement_source(space, 0).unwrap().unwrap();
    assert!(restored.moves.is_empty());
    assert_eq!(restored.world, baseline.world);
    assert_eq!(restored.scene, baseline.scene);
    let current = editor.hlod.as_ref().unwrap().request();
    editor.hlod.as_mut().unwrap().invalidate(restored.revision);
    let newer = editor.hlod.as_ref().unwrap().request();
    assert!(newer.sequence > current.sequence);
    assert_eq!(newer.source_generation, current.source_generation);
    assert!(!output.exists());
}

#[derive(Debug)]
struct Label {
    text: String,
    center: Pos2,
    clip: egui::Rect,
}

struct Panel {
    ctx: egui::Context,
    editor: Editor,
    index: SceneIndex,
    stream: Stream,
    space: &'static str,
    labels: Vec<Label>,
}

impl Panel {
    fn frame(&mut self, events: Vec<Event>) {
        self.stream.service_save(&mut self.editor).unwrap();
        let input = RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(960., 600.),
            )),
            ..Default::default()
        };
        let mut output = self.ctx.run_ui(input, |ui| {
            show_panel(
                ui.ctx(),
                &mut self.editor,
                self.space,
                &mut self.index,
                &mut self.stream,
                None,
            )
        });
        output.textures_delta.clear();
        self.labels = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(Label {
                    text: t.galley.text().to_owned(),
                    center: t.visual_bounding_rect().center(),
                    clip: s.clip_rect,
                }),
                _ => None,
            })
            .collect();
    }
    fn label(&self, prefix: &str) -> &Label {
        self.labels
            .iter()
            .find(|label| label.text.starts_with(prefix))
            .unwrap_or_else(|| panic!("missing {prefix:?} in {:?}", self.labels))
    }

    fn point(&self, prefix: &str) -> Pos2 {
        self.label(prefix).center
    }

    fn gesture(&mut self, label: &str, dx: f32) {
        let target = self.label(label);
        if !target.clip.contains(target.center) {
            // Egui can paint a partially visible button even when its label's
            // center is outside the scroll clip and cannot receive the click.
            let inset = 8.0_f32.min(target.clip.height() / 2.0);
            let visible_y = target
                .center
                .y
                .clamp(target.clip.top() + inset, target.clip.bottom() - inset);
            self.scroll_at(target.clip.center(), visible_y - target.center.y);
        }
        let target = self.label(label);
        assert!(
            target.clip.contains(target.center),
            "clipped control {target:?}"
        );
        self.gesture_at(target.center, dx);
    }
    fn gesture_at(&mut self, at: Pos2, dx: f32) {
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        self.frame(vec![Event::PointerMoved(at)]);
        self.frame(vec![button(at, true)]);
        let end = at + egui::vec2(dx, 0.);
        if dx != 0. {
            self.frame(vec![Event::PointerMoved(end)]);
        }
        self.frame(vec![button(end, false)]);
        self.frame(vec![]);
    }
    fn click(&mut self, label: &str) {
        self.gesture(label, 0.);
    }
    fn scroll_down_at(&mut self, at: Pos2) {
        self.scroll_at(at, -1000.);
    }
    fn scroll_at(&mut self, at: Pos2, delta: f32) {
        self.frame(vec![
            Event::PointerMoved(at),
            Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0., delta),
                phase: egui::TouchPhase::Move,
                modifiers: Default::default(),
            },
        ]);
        for _ in 0..20 {
            self.frame(vec![]);
        }
    }
    fn expect_seam_change(&mut self, epoch: u64) {
        assert_eq!(
            self.stream
                .terrain_changes
                .remove(self.space)
                .map(|(epoch, pages, _)| (epoch, pages)),
            Some((epoch, [[1, 0], [1, 1]].into()))
        );
    }

    fn select_mesh(&mut self, current: &str, placement: &str) {
        self.click(current);
        if !self.labels.iter().any(|label| label.text == placement) {
            self.scroll_down_at(self.labels.last().unwrap().center);
        }
        self.click(placement);
    }
}

/// Drives the same egui panel used by the Bevy editor. Set MUNDUS_EDITOR_EVIDENCE
/// to a directory to retain its unique user-layer directory for external cooking.
#[test]
fn editor_widgets_save_reopen() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let artifacts = std::env::var_os("MUNDUS_EDITOR_EVIDENCE");
    let dir = match &artifacts {
        Some(root) => {
            fs::create_dir_all(root).unwrap();
            tempfile::Builder::new()
                .prefix("widget-layer-")
                .tempdir_in(root)
                .unwrap()
        }
        None => tempfile::tempdir().unwrap(),
    };
    let open = || {
        let (vfs, editor, _) =
            open_inputs(&[Source::Loose(fixture.clone())], Some(dir.path())).unwrap();
        let mut editor = editor.unwrap();
        assert_eq!(editor.world.resident_scene_count(), 0);
        for space in ["courtyard", "observatory"] {
            let scene = editor
                .world
                .begin_scene_load(space)
                .unwrap()
                .load(|key| vfs.read(key))
                .unwrap();
            assert!(editor.world.install_scene(scene));
        }
        (vfs, editor)
    };
    let (vfs, editor) = open();
    let start_scene = editor.world.scene("courtyard").unwrap().clone();
    let original_portal = editor.world.index().portals[0].clone();
    let start_width = original_portal.half_size[0];
    let index = SceneIndex::new(Arc::new(editor.world.index().clone()));
    let mut panel = Panel {
        ctx: egui::Context::default(),
        editor,
        index,
        stream: Stream::new(Arc::clone(&vfs), Duration::ZERO),
        space: "courtyard",
        labels: vec![],
    };
    for _ in 0..12 {
        panel.frame(vec![]);
    }
    panel.click("Select object");
    panel.click("portal-jamb-west");
    panel.gesture("X ", 10.);
    panel.click("Apply position");
    let placement = |scene: &mundus_world::SpaceScene| {
        scene
            .placements
            .iter()
            .find(|p| p.id == "portal-jamb-west")
            .unwrap()
            .pose
    };
    let changed = placement(panel.editor.world.scene("courtyard").unwrap());
    assert_ne!(changed, placement(&start_scene));
    panel.space = "observatory";
    panel.frame(vec![]);
    panel.click("Select object");
    panel.click("floor");
    panel.space = "courtyard";
    panel.frame(vec![]);
    panel.point("portal-jamb-west");
    panel.click("Undo");
    assert_eq!(
        placement(panel.editor.world.scene("courtyard").unwrap()),
        placement(&start_scene)
    );
    panel.click("Redo");
    assert_eq!(
        placement(panel.editor.world.scene("courtyard").unwrap()),
        changed
    );
    panel.gesture("Half width ", -8.);
    let revision = panel.stream.revision;
    panel.click("Resize opening");
    assert_eq!(panel.stream.revision, revision);
    let resized_width = panel.index.0.portals[0].half_size[0];
    assert!(resized_width < start_width);
    panel.click("Undo");
    assert_eq!(panel.index.0.portals[0].half_size[0], start_width);
    panel.click("Redo");
    assert_eq!(panel.index.0.portals[0].half_size[0], resized_width);
    assert_eq!(panel.stream.revision, revision);
    // The center is [6, 5], on the seam between pages [1, 0] and [1, 1].
    // The smaller radius keeps both outer page columns and their normal halos reusable.
    assert_eq!(panel.editor.center, [6.0, 5.0]);
    panel.gesture("Radius ", -7.);
    assert!(
        (0.125..0.875).contains(&panel.editor.radius),
        "unexpected radius: {}",
        panel.editor.radius
    );
    let baseline = start_scene.terrain.as_ref().unwrap();
    panel.click("Height");
    panel.expect_seam_change(1);
    assert_eq!(panel.stream.revision, revision);
    let raised = panel
        .editor
        .world
        .scene("courtyard")
        .unwrap()
        .terrain
        .as_ref()
        .unwrap();
    for z in [15, 16, 17] {
        assert!(raised.sample([24, z]).unwrap().height > baseline.sample([24, z]).unwrap().height);
    }
    panel.click("Smooth");
    panel.expect_seam_change(2);
    panel.gesture("Material ", 10.);
    panel.click("Paint");
    panel.expect_seam_change(3);
    let courtyard_before = panel.editor.world.scene("courtyard").unwrap().clone();
    panel.click("Undo");
    panel.expect_seam_change(4);
    assert_ne!(
        panel.editor.world.scene("courtyard"),
        Some(&courtyard_before)
    );
    panel.click("Redo");
    panel.expect_seam_change(5);
    assert_eq!(
        panel.editor.world.scene("courtyard"),
        Some(&courtyard_before)
    );
    assert_eq!(panel.stream.revision, revision);
    let edited = courtyard_before.terrain.as_ref().unwrap();
    for z in [15, 16, 17] {
        assert_ne!(edited.sample([24, z]), baseline.sample([24, z]));
    }
    for z in 0..baseline.dimensions[1] {
        for x in (0..=17).chain(31..baseline.dimensions[0]) {
            assert_eq!(edited.sample([x, z]), baseline.sample([x, z]));
        }
    }
    let observatory_before = panel.editor.world.scene("observatory").unwrap().clone();
    let mut expected = courtyard_before.clone();
    let west = expected
        .placements
        .iter()
        .position(|p| p.id == "sculpture-west")
        .unwrap();
    let east = expected
        .placements
        .iter()
        .position(|p| p.id == "sculpture-east")
        .unwrap();
    assert_eq!(
        expected.placements[west].base,
        expected.placements[east].base
    );
    assert_eq!(
        expected.placements[west].marker,
        Some(PlacementMarker::Inspectable)
    );
    assert_eq!(expected.placements[east].marker, None);

    panel.select_mesh("portal-jamb-west", "sculpture-west");
    panel.point("Base sculpture");
    panel.point("Marker Inspectable");
    panel.space = "observatory";
    panel.frame(vec![]);
    panel.select_mesh("floor", "sculpture");
    panel.gesture("X ", -10.);
    panel.space = "courtyard";
    panel.frame(vec![]);
    panel.point("sculpture-west");
    panel.gesture("X ", 10.);
    panel.click("Apply position");

    let courtyard = panel.editor.world.scene("courtyard").unwrap();
    let moved = courtyard.placements[west].pose;
    let before = expected.placements[west].pose;
    assert!(moved.translation[0] > before.translation[0]);
    assert_eq!(
        moved,
        Pose {
            translation: [
                moved.translation[0],
                before.translation[1],
                before.translation[2]
            ],
            ..before
        }
    );
    expected.placements[west].pose = moved;
    assert_eq!(courtyard, &expected);
    assert_eq!(
        panel.editor.world.scene("observatory"),
        Some(&observatory_before)
    );

    // Move the Observatory plane along its normal within the existing frame depth.
    let mut expected_portal = original_portal.clone();
    expected_portal.half_size[0] = resized_width;
    expected_portal.b.pose.translation[0] += 0.125;
    panel.click("Link sides");
    for _ in 0..12 {
        panel.frame(vec![]);
    }
    panel.scroll_down_at(panel.point("Link sides"));
    let side_b = panel.point("Side B");
    let side_b_x = panel
        .labels
        .iter()
        .find(|label| label.center.y > side_b.y && label.text.starts_with("X "))
        .expect("observatory endpoint X control")
        .center;
    panel.gesture_at(side_b_x, 0.);
    panel.frame(vec![Event::Text(
        expected_portal.b.pose.translation[0].to_string(),
    )]);
    panel.click("Apply link");

    let check_portal = |portal: &Portal| {
        assert_eq!(portal, &expected_portal);
        for (applied, original) in [
            (&portal.a, &original_portal.a),
            (&portal.b, &original_portal.b),
        ] {
            assert_eq!(
                applied.pose.rotation.map(f32::to_bits),
                original.pose.rotation.map(f32::to_bits)
            );
        }
    };
    check_portal(&panel.index.0.portals[0]);
    check_portal(&panel.editor.world.index().portals[0]);
    assert_eq!(panel.stream.revision, revision);

    panel.click("Save edits");
    let layer_path = dir.path().join(USER_LAYER_KEY);
    assert!(layer_path.is_file(), "{}", panel.editor.message);
    let layer: serde_json::Value = serde_json::from_slice(&fs::read(layer_path).unwrap()).unwrap();
    assert_eq!(layer["version"], USER_LAYER_FORMAT_VERSION);
    assert_eq!(layer["suns"], serde_json::json!([]));
    let portals = layer["portals"].as_array().unwrap();
    assert_eq!(portals.len(), 1);
    assert_eq!(portals[0]["id"], expected_portal.id);
    assert!(portals[0].get("a").is_none());
    let saved_b: PortalEndpoint = serde_json::from_value(portals[0]["b"].clone()).unwrap();
    assert_eq!(saved_b, expected_portal.b);
    let saved_size: [f32; 2] = serde_json::from_value(portals[0]["half_size"].clone()).unwrap();
    assert_eq!(saved_size, expected_portal.half_size);

    let reopened = open().1.world;
    assert_eq!(reopened.index(), panel.editor.world.index());
    check_portal(&reopened.index().portals[0]);
    assert_eq!(reopened.scene("courtyard"), Some(&expected));
    assert_eq!(reopened.scene("observatory"), Some(&observatory_before));
    if artifacts.is_some() {
        println!("editor widget user layer: {}", dir.keep().display());
    }
}

#[test]
fn editor_widgets_apply_portal_sides_and_opening_as_one_edit() {
    use mundus_world::{WORLD_INDEX_KEY, WorldIndex};

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let mut authored =
        WorldIndex::from_bytes(&fs::read(fixture.join(WORLD_INDEX_KEY)).unwrap()).unwrap();
    let mut annex = authored.space("courtyard").unwrap().clone();
    annex.id = "annex".into();
    annex.scene = "world/portal-lab/spaces/annex.json".into();
    authored.spaces.push(annex);
    // Valid source coefficients need not match the normalized Euler round trip.
    let original_b = &mut authored.portals[0].b.pose.rotation;
    *original_b = original_b.map(|component| component * 0.99998);
    original_b[0] = -0.0;
    let original = authored.portals[0].clone();
    let source = tempfile::tempdir().unwrap();
    let index_path = source.path().join(WORLD_INDEX_KEY);
    fs::create_dir_all(index_path.parent().unwrap()).unwrap();
    fs::write(index_path, serde_json::to_vec(&authored).unwrap()).unwrap();
    let layer = tempfile::tempdir().unwrap();
    let open = || {
        let (vfs, editor, _) = open_inputs(
            &[Source::Loose(source.path().to_owned())],
            Some(layer.path()),
        )
        .unwrap();
        (vfs, editor.unwrap())
    };
    let (vfs, editor) = open();
    let mut panel = Panel {
        ctx: egui::Context::default(),
        index: SceneIndex::new(Arc::new(editor.world.index().clone())),
        editor,
        stream: Stream::new(vfs, Duration::ZERO),
        space: "courtyard",
        labels: vec![],
    };
    for _ in 0..12 {
        panel.frame(vec![]);
    }
    let control = |panel: &Panel, heading: &str, label: &str| {
        let top = panel.point(heading).y;
        panel
            .labels
            .iter()
            .filter(|control| control.center.y > top && control.text.starts_with(label))
            .min_by(|a, b| a.center.y.total_cmp(&b.center.y))
            .unwrap_or_else(|| panic!("missing {label:?} below {heading:?} in {:?}", panel.labels))
            .center
    };
    panel.click("Link sides");
    for _ in 0..12 {
        panel.frame(vec![]);
    }
    panel.gesture_at(control(&panel, "Side A", "courtyard"), 0.);
    panel.click("annex");
    panel.gesture_at(control(&panel, "Side A", "Y "), 8.);
    panel.gesture_at(control(&panel, "Side A", "Yaw "), 12.);
    panel.gesture_at(control(&panel, "Side A", "Pitch "), 8.);
    panel.gesture_at(control(&panel, "Side A", "Roll "), -8.);
    panel.gesture_at(control(&panel, "Side B", "X "), 8.);
    panel.gesture("Half width ", -8.);
    assert_eq!(panel.index.0.portals[0], original);
    let angles = panel.editor.portal_draft.as_ref().unwrap().sides[0].angles;
    assert!(angles[0] > 0.0 && angles[1] > 0.0 && angles[2] < 0.0);
    let [yaw, pitch, roll] = angles.map(f32::to_radians);
    let revision = panel.stream.revision;
    panel.click("Apply link");

    let applied = panel.index.0.portals[0].clone();
    assert_eq!(applied.id, original.id);
    assert_eq!(applied.frame_half_size, original.frame_half_size);
    assert!(applied.half_size[0] < original.half_size[0]);
    assert_eq!(applied.a.space, "annex");
    assert!(applied.a.pose.translation[1] > original.a.pose.translation[1]);
    assert_eq!(
        applied.a.pose.rotation,
        Quat::from_euler(EulerRot::YXZ, yaw, pitch, roll).to_array()
    );
    assert_eq!(applied.b.space, original.b.space);
    assert!(applied.b.pose.translation[0] > original.b.pose.translation[0]);
    assert_eq!(
        applied.b.pose.rotation.map(f32::to_bits),
        original.b.pose.rotation.map(f32::to_bits)
    );
    assert_eq!(panel.index.portals("courtyard").count(), 0);
    assert_eq!(panel.index.portals("annex").next(), Some(&applied));
    panel.point(&original.id);
    panel.point("Apply link");

    panel.gesture_at(control(&panel, "Side A", "Y "), 8.);
    panel.click("Undo");
    assert_eq!(panel.index.0.portals[0], original);
    let restored = panel.editor.portal_draft.as_ref().unwrap();
    assert_eq!(restored.sides[0].endpoint(), original.a);
    assert_eq!(restored.half_size, original.half_size);
    panel.gesture_at(control(&panel, "Side B", "X "), -8.);
    panel.click("Redo");
    assert_eq!(panel.index.0.portals[0], applied);
    let restored = panel.editor.portal_draft.as_ref().unwrap();
    assert_eq!(restored.sides[1].endpoint(), applied.b);
    assert_eq!(restored.half_size, applied.half_size);
    assert_eq!(panel.editor.portal.as_deref(), Some(original.id.as_str()));
    assert_eq!(panel.stream.revision, revision);
    assert!(panel.stream.terrain_changes.is_empty());
    assert_eq!(panel.editor.world.resident_scene_count(), 0);

    panel.click("Save edits");
    let saved = fs::read(layer.path().join(USER_LAYER_KEY)).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(saved["version"], USER_LAYER_FORMAT_VERSION);
    assert_eq!(saved["suns"], serde_json::json!([]));
    assert_eq!(saved["portals"].as_array().unwrap().len(), 1);
    let saved = &saved["portals"][0];
    assert_eq!(saved["id"], original.id);
    let saved_a: PortalEndpoint = serde_json::from_value(saved["a"].clone()).unwrap();
    let saved_b: PortalEndpoint = serde_json::from_value(saved["b"].clone()).unwrap();
    let saved_size: [f32; 2] = serde_json::from_value(saved["half_size"].clone()).unwrap();
    assert_eq!(saved_a, applied.a);
    assert_eq!(saved_b, applied.b);
    assert_eq!(saved_size, applied.half_size);
    let reopened = open().1.world;
    assert_eq!(reopened.index().portals[0], applied);
    assert_eq!(
        reopened.index().portals[0]
            .b
            .pose
            .rotation
            .map(f32::to_bits),
        original.b.pose.rotation.map(f32::to_bits)
    );
    assert_eq!(reopened.resident_scene_count(), 0);
}

#[test]
fn editor_widgets_virtualize_dense_placement_picker() {
    const ROWS: usize = 200_000;
    const FIRST: &str = "sculpture-west";
    const LAST: &str = "sculpture-east";

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layer = tempfile::tempdir().unwrap();
    let (vfs, editor, _) = open_inputs(&[Source::Loose(fixture)], Some(layer.path())).unwrap();
    let editor = editor.unwrap();
    let space = "courtyard";
    let scene_key = &editor.world.index().space(space).unwrap().scene;
    let mut authored = mundus_world::SpaceScene::from_bytes(&vfs.read(scene_key).unwrap()).unwrap();
    let original = |id| {
        authored
            .placements
            .iter()
            .find(|p| p.id == id)
            .unwrap()
            .clone()
    };
    let first = original(FIRST);
    let last = original(LAST);
    assert_eq!(first.base, last.base);
    assert_ne!(first.pose.translation, last.pose.translation);
    authored.placements.clear();
    authored.placements.push(first.clone());
    authored
        .placements
        .extend((1..ROWS - 1).map(|ordinal| Placement {
            id: format!("placement-{ordinal:06}"),
            origin: None,
            marker: None,
            ..first.clone()
        }));
    authored.placements.push(last.clone());

    let install = |editor: &mut Editor, scene: &mundus_world::SpaceScene| {
        let scene = editor
            .world
            .begin_scene_load(space)
            .unwrap()
            .load(|_| Ok(serde_json::to_vec(scene).unwrap()))
            .unwrap();
        assert!(editor.world.install_scene(scene));
    };
    let mut panel = Panel {
        ctx: egui::Context::default(),
        index: SceneIndex::new(Arc::new(editor.world.index().clone())),
        editor,
        stream: Stream::new(vfs, Duration::ZERO),
        space,
        labels: vec![],
    };
    // Exercise rows taller than egui's minimum interactive height.
    panel.ctx.all_styles_mut(|style| {
        style.override_font_id = Some(egui::FontId::proportional(22.));
    });
    install(&mut panel.editor, &authored);
    for _ in 0..12 {
        panel.frame(vec![]);
    }

    let submitted = |panel: &Panel| {
        let rows = panel.editor.placement_rows_submitted;
        assert!((1..=16).contains(&rows), "submitted {rows} placement rows");
        rows
    };
    assert_eq!(panel.editor.placement_rows_submitted, 0);
    panel.click("Select object");
    let top_rows = submitted(&panel);
    assert!(panel.point(FIRST).y < panel.point("placement-000001").y);
    panel.click(FIRST);
    assert_eq!(panel.editor.selections[space].id, FIRST);
    assert_eq!(panel.editor.selections[space].ordinal, 0);
    assert_eq!(panel.editor.placement_rows_submitted, 0);

    panel.click(FIRST);
    panel.scroll_at(panel.point("placement-000001"), -10_000_000.);
    let bottom_rows = submitted(&panel);
    assert!(panel.point("placement-199998").y < panel.point(LAST).y);
    panel.click(LAST);
    let selection = &panel.editor.selections[space];
    assert_eq!(selection.id, LAST);
    assert_eq!(selection.ordinal, ROWS - 1);
    assert_eq!(selection.position, last.pose.translation);

    panel.gesture("X ", 10.);
    let draft = panel.editor.selections[space].position;
    assert_ne!(draft, last.pose.translation);
    panel.editor.world.evict_scene(space);
    panel.frame(vec![]);
    assert_eq!(panel.editor.selections[space].position, draft);
    authored.placements.swap(0, ROWS - 1);
    install(&mut panel.editor, &authored);
    panel.frame(vec![]);
    panel.point(LAST);
    let selection = &panel.editor.selections[space];
    assert_eq!(selection.id, LAST);
    assert_eq!(selection.ordinal, 0);
    assert_eq!(selection.position, draft);

    authored.placements = vec![first];
    install(&mut panel.editor, &authored);
    panel.frame(vec![]);
    assert!(!panel.editor.selections.contains_key(space));
    panel.point("Select object");
    println!(
        "placement picker submitted {top_rows} rows at the top and {bottom_rows} at the bottom of {ROWS}"
    );
}

#[test]
fn viewport_selection_shares_combo_identity_and_preserves_the_draft() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
    let layer = tempfile::tempdir().unwrap();
    let (vfs, editor, _) = open_inputs(&[Source::Loose(fixture)], Some(layer.path())).unwrap();
    let mut editor = editor.unwrap();
    let space = "courtyard";
    let scene = editor
        .world
        .begin_scene_load(space)
        .unwrap()
        .load(|key| vfs.read(key))
        .unwrap();
    assert!(editor.world.install_scene(scene));
    let ordinal = |id| {
        editor
            .world
            .scene(space)
            .unwrap()
            .placements
            .iter()
            .position(|p| p.id == id)
            .unwrap()
    };
    let east = ordinal("portal-jamb-east");
    let west = ordinal("portal-jamb-west");
    let mut panel = Panel {
        ctx: egui::Context::default(),
        index: SceneIndex::new(Arc::new(editor.world.index().clone())),
        editor,
        stream: Stream::new(vfs, Duration::ZERO),
        space,
        labels: vec![],
    };
    for _ in 0..12 {
        panel.frame(vec![]);
    }

    panel.click("Select object");
    panel.click("portal-jamb-east");
    panel.gesture("X ", 10.);
    let draft = panel.editor.selections[space].position;
    assert_ne!(draft, panel.editor.selections[space].recorded_position);

    assert_eq!(
        panel.editor.select_placement(space, east),
        Some("portal-jamb-east")
    );
    assert_eq!(panel.editor.select_placement(space, usize::MAX), None);
    assert_eq!(panel.editor.select_placement("missing space", west), None);
    assert_eq!(panel.editor.selections.len(), 1);
    assert_eq!(panel.editor.selections[space].id, "portal-jamb-east");
    assert_eq!(panel.editor.selections[space].ordinal, east);
    assert_eq!(panel.editor.selections[space].position, draft);

    assert_eq!(
        panel.editor.select_placement(space, west),
        Some("portal-jamb-west")
    );
    panel.frame(vec![]);
    panel.point("portal-jamb-west");
    let selection = &panel.editor.selections[space];
    assert_eq!(selection.id, "portal-jamb-west");
    assert_eq!(selection.ordinal, west);
    assert_eq!(selection.position, selection.recorded_position);
}
