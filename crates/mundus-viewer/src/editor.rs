use std::{
    collections::HashMap,
    error::Error,
    fs,
    io::{self, BufWriter, Write},
    path::PathBuf,
    sync::Arc,
};

use crate::{Pilot, SceneIndex, stream::Stream, terrain::TerrainStream};
use bevy::prelude::*;
use bevy_egui::{EguiContexts, egui};
use mundus_world::{
    EditorChange, PlacementMarker, Pose, TerrainBrush, TerrainEdit, USER_LAYER_KEY, WorldEditor,
    WorldError,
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
    save: Save,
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

#[derive(Default)]
enum Save {
    #[default]
    Idle,
    Queued,
    Finished(Result<(), String>),
}

impl Editor {
    pub fn new(world: WorldEditor, directory: PathBuf) -> Self {
        Self {
            world,
            directory,
            save: Save::Idle,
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

    pub(crate) fn request_save(&mut self) {
        self.save = Save::Queued;
    }

    pub(crate) fn save_queued(&self) -> bool {
        matches!(self.save, Save::Queued)
    }

    /// The first call queues a save. Later calls consume its result once publication finishes.
    pub(crate) fn request_or_poll_save(&mut self) -> Result<bool, String> {
        if let Save::Finished(result) = std::mem::replace(&mut self.save, Save::Queued) {
            self.save = Save::Idle;
            return result.map(|()| true);
        }
        Ok(false)
    }

    pub(crate) fn finish_save(&mut self, read: impl FnMut(&str) -> io::Result<Vec<u8>>) -> bool {
        let result = self.write_layer(read).map_err(|error| error.to_string());
        self.message = match &result {
            Ok(()) => format!("Saved {USER_LAYER_KEY}"),
            Err(error) => format!("Save failed · {error}"),
        };
        let published = result.is_ok();
        self.save = Save::Finished(result);
        published
    }

    fn write_layer(
        &mut self,
        read: impl FnMut(&str) -> io::Result<Vec<u8>>,
    ) -> Result<(), Box<dyn Error>> {
        let output = self.directory.join(USER_LAYER_KEY);
        let parent = output.parent().ok_or("missing edit layer directory")?;
        self.world.publish_validated_user_layer(read, |layer| {
            fs::create_dir_all(parent)?;
            let mut temp = tempfile::NamedTempFile::new_in(parent)?;
            {
                let mut writer = BufWriter::new(temp.as_file_mut());
                layer.write(&mut writer)?;
                writer.flush()?;
            }
            temp.as_file().sync_all()?;
            temp.persist(&output)?;
            Ok(())
        })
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

    fn terrain(&mut self, ui: &mut egui::Ui, space: &str) -> Option<TerrainBrush> {
        let t = self.world.scene(space)?.terrain.as_ref()?;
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
        Some(TerrainBrush {
            center: self.center,
            radius: self.radius,
            edit: edit?,
        })
    }

    pub(crate) fn apply_terrain(
        &mut self,
        space: &str,
        brush: TerrainBrush,
        index: &mut SceneIndex,
        stream: &mut Stream,
    ) -> bool {
        let result = self.world.apply_terrain_brush(space, brush);
        self.feedback(result, index, stream)
    }

    pub(crate) fn undo(&mut self, index: &mut SceneIndex, stream: &mut Stream) -> bool {
        let changed = self.world.undo();
        self.feedback(Ok(changed), index, stream)
    }

    pub(crate) fn redo(&mut self, index: &mut SceneIndex, stream: &mut Stream) -> bool {
        let changed = self.world.redo();
        self.feedback(Ok(changed), index, stream)
    }

    fn feedback(
        &mut self,
        result: Result<bool, WorldError>,
        index: &mut SceneIndex,
        stream: &mut Stream,
    ) -> bool {
        match result {
            Ok(true) => {
                match self
                    .world
                    .take_last_change()
                    .expect("successful editor command")
                {
                    EditorChange::Portal => {
                        self.portal = None;
                        *index = SceneIndex::new(Arc::new(self.world.index().clone()));
                    }
                    EditorChange::Placement { space } => stream.placement_changed(&space),
                    EditorChange::Terrain {
                        space,
                        pages,
                        samples,
                    } => stream.terrain_changed(space, pages, samples),
                }
                self.message = "Unsaved changes".into();
                true
            }
            Ok(false) => false,
            Err(error) => {
                self.message = error.to_string();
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
    terrain: Res<TerrainStream>,
) -> Result {
    show_panel(
        contexts.ctx_mut()?,
        &mut editor,
        &pilot.space,
        &mut index,
        &mut stream,
        terrain
            .edit_status(&pilot.space)
            .and_then(|status| match status.phase {
                "held" => Some("Terrain preview is waiting for GPU budget"),
                "building" => Some("Updating terrain preview"),
                _ => None,
            }),
    );
    Ok(())
}

fn show_panel(
    ctx: &egui::Context,
    editor: &mut Editor,
    space: &str,
    index: &mut SceneIndex,
    stream: &mut Stream,
    terrain_status: Option<&str>,
) {
    egui::Window::new("World editor")
        .default_width(280.)
        .show(ctx, |ui| {
            ui.heading(space);
            if editor.world.scene(space).is_none() {
                ui.label("Loading authoring scene");
            }
            ui.label("WASD move · Q/E lift · right drag look · O open/close");
            ui.separator();
            let result = editor.placement(ui, space);
            editor.feedback(result, index, stream);
            ui.separator();
            let result = editor.opening(ui, space);
            editor.feedback(result, index, stream);
            ui.separator();
            if let Some(brush) = editor.terrain(ui, space) {
                editor.apply_terrain(space, brush, index, stream);
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Undo").clicked() {
                    editor.undo(index, stream);
                }
                if ui.button("Redo").clicked() {
                    editor.redo(index, stream);
                }
                if ui.button("Save edits").clicked() {
                    editor.request_save();
                }
            });
            if let Some(status) = terrain_status {
                ui.label(status);
            }
            if editor.save_queued() {
                ui.label("Save queued until the scene loader is idle");
            } else if !editor.message.is_empty() {
                ui.label(&editor.message);
            }
        });
}

#[cfg(test)]
mod tests;
