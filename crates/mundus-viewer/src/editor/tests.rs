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
    let open = || open_inputs(&[Source::Loose(fixture.clone())], Some(dir.path())).unwrap();
    let (vfs, editor) = open();
    let editor = editor.unwrap();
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
    panel.click("Resize opening");
    assert!(panel.index.0.portals[0].half_size[0] < start_width);
    panel.click("Height");
    panel.click("Smooth");
    panel.gesture("Material ", 10.);
    panel.click("Paint");
    assert_ne!(
        panel.editor.world.scene("courtyard").unwrap().terrain,
        start_scene.terrain
    );
    panel.click("Save edits");
    assert!(
        dir.path().join(USER_LAYER_KEY).is_file(),
        "{}",
        panel.editor.message
    );
    let reopened = open().1.unwrap().world;
    assert_eq!(reopened.index(), panel.editor.world.index());
    assert_eq!(
        reopened.scene("courtyard"),
        panel.editor.world.scene("courtyard")
    );
    if artifacts.is_some() {
        println!("editor widget user layer: {}", dir.keep().display());
    }
}
