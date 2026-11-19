use std::{collections::HashMap, error::Error, fs, path::PathBuf, sync::Arc};

use crate::{Pilot, SceneIndex, stream::Stream};
use bevy::prelude::*;
use bevy_egui::{EguiContexts, egui};
use mundus_world::{
    PlacementMarker, Pose, TerrainBrush, TerrainEdit, USER_LAYER_KEY, WorldEditor, WorldError,
};

struct PlacementSelection {
    id: String,
    recorded_position: [f32; 3],
    position: [f32; 3],
}

#[derive(Resource)]
pub struct Editor {
    pub world: WorldEditor,
    directory: PathBuf,
    selections: HashMap<String, PlacementSelection>,
    portal: Option<String>,
    half_size: [f32; 2],
    brush_space: String,
    center: [f32; 2],
    radius: f32,
    delta: f32,
    strength: f32,
    material: u16,
    message: String,
}

impl Editor {
    pub fn new(world: WorldEditor, directory: PathBuf) -> Self {
        Self {
            world,
            directory,
            selections: HashMap::new(),
            portal: None,
            half_size: [0.; 2],
            brush_space: String::new(),
            center: [0.; 2],
            radius: 1.5,
            delta: 0.25,
            strength: 0.5,
            material: 2,
            message: String::new(),
        }
    }

    fn save(&self) -> Result<(), Box<dyn Error>> {
        let output = self.directory.join(USER_LAYER_KEY);
        let parent = output.parent().ok_or("missing edit layer directory")?;
        fs::create_dir_all(parent)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        self.world.write_user_layer(temp.as_file_mut())?;
        temp.as_file().sync_all()?;
        temp.persist(output)?;
        Ok(())
    }

    fn placement(&mut self, ui: &mut egui::Ui, space: &str) -> Result<bool, WorldError> {
        let Some(scene) = self.world.scene(space) else {
            return Ok(false);
        };
        let mut choice = self
            .selections
            .get(space)
            .map(|selection| selection.id.as_str());
        egui::ComboBox::from_label("Placement")
            .selected_text(choice.unwrap_or("Select object"))
            .show_ui(ui, |ui| {
                for p in &scene.placements {
                    ui.selectable_value(&mut choice, Some(p.id.as_str()), &p.id);
                }
            });
        let Some(p) = choice.and_then(|id| scene.placements.iter().find(|p| p.id == id)) else {
            return Ok(false);
        };
        let selection =
            self.selections
                .entry(space.to_owned())
                .or_insert_with(|| PlacementSelection {
                    id: p.id.clone(),
                    recorded_position: p.pose.translation,
                    position: p.pose.translation,
                });
        if selection.id != p.id || selection.recorded_position != p.pose.translation {
            selection.id.clone_from(&p.id);
            selection.recorded_position = p.pose.translation;
            selection.position = p.pose.translation;
        }
        ui.label(format!("Base {}", p.base));
        if let Some(PlacementMarker::Inspectable) = p.marker {
            ui.label("Marker Inspectable");
        }
        coordinates(ui, &mut selection.position, &["X", "Y", "Z"]);
        if ui.button("Apply position").clicked() {
            let id = p.id.clone();
            let pose = Pose {
                translation: selection.position,
                ..p.pose
            };
            return self.world.set_placement_pose(space, &id, pose);
        }
        Ok(false)
    }

    fn opening(&mut self, ui: &mut egui::Ui, space: &str) -> Result<bool, WorldError> {
        let portals = &self.world.index().portals;
        let list = || portals.iter().filter(|p| p.endpoints(space).is_some());
        let mut chosen = list()
            .find(|p| Some(&p.id) == self.portal.as_ref())
            .or_else(|| list().next())
            .map(|p| p.id.clone());
        egui::ComboBox::from_label("Portal")
            .selected_text(chosen.as_deref().unwrap_or("No portal"))
            .show_ui(ui, |ui| {
                for p in list() {
                    ui.selectable_value(&mut chosen, Some(p.id.clone()), &p.id);
                }
            });
        let Some(p) = list().find(|p| Some(&p.id) == chosen.as_ref()) else {
            return Ok(false);
        };
        if self.portal != chosen {
            self.half_size = p.half_size;
            self.portal = chosen;
        }
        coordinates(ui, &mut self.half_size, &["Half width", "Half height"]);
        if ui.button("Resize opening").clicked() {
            let id = p.id.clone();
            return self.world.set_portal_half_size(&id, self.half_size);
        }
        Ok(false)
    }

    fn terrain(&mut self, ui: &mut egui::Ui, space: &str) -> Result<bool, WorldError> {
        let Some(t) = self.world.scene(space).and_then(|s| s.terrain.as_ref()) else {
            return Ok(false);
        };
        if self.brush_space != space {
            self.brush_space = space.to_owned();
            self.center = std::array::from_fn(|i| {
                t.origin[i] + t.spacing * (t.dimensions[i] - 1) as f32 * 0.5
            });
        }
        ui.heading("Terrain brush");
        coordinates(ui, &mut self.center, &["X", "Z"]);
        ui.add(
            egui::DragValue::new(&mut self.radius)
                .speed(0.1)
                .prefix("Radius "),
        );
        let mut edit = None;
        ui.horizontal(|ui| {
            ui.add(
                egui::DragValue::new(&mut self.delta)
                    .speed(0.05)
                    .prefix("Delta "),
            );
            if ui.button("Height").clicked() {
                edit = Some(TerrainEdit::Height { delta: self.delta });
            }
        });
        ui.horizontal(|ui| {
            ui.add(
                egui::DragValue::new(&mut self.strength)
                    .range(0.0..=1.0)
                    .speed(0.05)
                    .prefix("Strength "),
            );
            if ui.button("Smooth").clicked() {
                edit = Some(TerrainEdit::Smooth {
                    strength: self.strength,
                });
            }
        });
        ui.horizontal(|ui| {
            ui.add(egui::DragValue::new(&mut self.material).prefix("Material "));
            if ui.button("Paint").clicked() {
                edit = Some(TerrainEdit::Paint {
                    material: self.material,
                });
            }
        });
        let Some(edit) = edit else { return Ok(false) };
        self.world.apply_terrain_brush(
            space,
            TerrainBrush {
                center: self.center,
                radius: self.radius,
                edit,
            },
        )
    }

    fn feedback(&mut self, result: Result<bool, WorldError>) -> bool {
        match result {
            Ok(changed) => {
                if changed {
                    self.message = "Unsaved changes".into();
                }
                changed
            }
            Err(err) => {
                self.message = err.to_string();
                false
            }
        }
    }
}

fn coordinates<const N: usize>(ui: &mut egui::Ui, values: &mut [f32; N], labels: &[&str; N]) {
    ui.horizontal_wrapped(|ui| {
        for (value, label) in values.iter_mut().zip(labels) {
            ui.add(
                egui::DragValue::new(value)
                    .speed(0.05)
                    .prefix(format!("{label} ")),
            );
        }
    });
}

pub fn panel(
    mut contexts: EguiContexts,
    mut editor: ResMut<Editor>,
    pilot: Res<Pilot>,
    mut index: ResMut<SceneIndex>,
    mut stream: ResMut<Stream>,
) -> Result {
    show_panel(
        contexts.ctx_mut()?,
        &mut editor,
        &pilot.space,
        &mut index,
        &mut stream,
    );
    Ok(())
}

fn show_panel(
    ctx: &egui::Context,
    editor: &mut Editor,
    space: &str,
    index: &mut SceneIndex,
    stream: &mut Stream,
) {
    egui::Window::new("World editor")
        .default_width(280.)
        .show(ctx, |ui| {
            ui.heading(space);
            ui.label("WASD move · Q/E lift · right drag look · O open/close");
            ui.separator();
            let result = editor.placement(ui, space);
            let mut scene_changed = editor.feedback(result);
            ui.separator();
            let result = editor.opening(ui, space);
            let mut index_changed = editor.feedback(result);
            ui.separator();
            let result = editor.terrain(ui, space);
            scene_changed |= editor.feedback(result);
            ui.separator();
            ui.horizontal(|ui| {
                let undo = ui.button("Undo").clicked();
                let redo = ui.button("Redo").clicked();
                if (undo && editor.world.undo()) || (redo && editor.world.redo()) {
                    scene_changed = true;
                    index_changed = true;
                    editor.portal = None;
                    editor.message = "Unsaved changes".into();
                }
                if ui.button("Save edits").clicked() {
                    editor.message = match editor.save() {
                        Ok(()) => format!("Saved {USER_LAYER_KEY}"),
                        Err(e) => format!("Save failed · {e}"),
                    };
                }
            });
            if scene_changed {
                stream.revision += 1;
            }
            if index_changed {
                *index = SceneIndex::new(Arc::new(editor.world.index().clone()));
            }
            if !editor.message.is_empty() {
                ui.label(&editor.message);
            }
        });
}

#[cfg(test)]
mod tests;
