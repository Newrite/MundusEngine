use std::{path::Path, time::Duration};

use super::*;
use crate::{Source, open_inputs};
use egui::{Event, Pos2, RawInput};

struct Panel {
    ctx: egui::Context,
    editor: Editor,
    index: SceneIndex,
    stream: Stream,
    space: &'static str,
    labels: Vec<(String, Pos2)>,
}

impl Panel {
    fn frame(&mut self, events: Vec<Event>) {
        self.stream.service_save(&mut self.editor).unwrap();
        let input = RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(960., 700.),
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
                egui::Shape::Text(t) => Some((
                    t.galley.text().to_owned(),
                    t.visual_bounding_rect().center(),
                )),
                _ => None,
            })
            .collect();
    }
    fn point(&self, prefix: &str) -> Pos2 {
        self.labels
            .iter()
            .find(|(text, _)| text.starts_with(prefix))
            .unwrap_or_else(|| panic!("missing {prefix:?} in {:?}", self.labels))
            .1
    }
    fn gesture(&mut self, label: &str, dx: f32) {
        let at = self.point(label);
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
        if !self.labels.iter().any(|(label, _)| label == placement) {
            let popup = self.labels.last().unwrap().1;
            self.frame(vec![
                Event::PointerMoved(popup),
                Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0., -1000.),
                    phase: egui::TouchPhase::Move,
                    modifiers: Default::default(),
                },
            ]);
            for _ in 0..20 {
                self.frame(vec![]);
            }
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
        let (vfs, editor) =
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
    let start_width = editor.world.index().portals[0].half_size[0];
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
    panel.click("Save edits");
    assert!(
        dir.path().join(USER_LAYER_KEY).is_file(),
        "{}",
        panel.editor.message
    );
    let reopened = open().1.world;
    assert_eq!(reopened.index(), panel.editor.world.index());
    assert_eq!(reopened.scene("courtyard"), Some(&expected));
    assert_eq!(reopened.scene("observatory"), Some(&observatory_before));
    if artifacts.is_some() {
        println!("editor widget user layer: {}", dir.keep().display());
    }
}
