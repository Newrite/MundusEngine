use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use bevy::{
    prelude::*,
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use bevy_egui::{EguiContexts, egui};
use mundus_cook::{
    records::installation::ModTarget,
    terrain_input::{
        TerrainEditorInput, TerrainField, TerrainOperation, TerrainSection, TerrainSectionField,
        TerrainWeight,
    },
};
use mundus_records::TerrainKey;
use mundus_world::{
    EditorChange, InstalledTerrain, NativeWorld, Terrain, TerrainEdit, TerrainEditBlockers,
    TerrainOverrides, TerrainTile, WorldEditor, WorldError,
};

use crate::{Pilot, stream::Stream, terrain::PackageTerrainRoom};

#[derive(Resource)]
pub(crate) struct PackageTerrainEditor {
    world: WorldEditor,
    rooms: BTreeMap<String, Arc<PackageTerrainRoom>>,
    target: Arc<ModTarget>,
    source: Arc<TerrainEditorInput>,
    changed: BTreeMap<String, BTreeSet<TerrainTile>>,
    pending: Option<Task<(u64, Result<TerrainEditorInput, String>)>>,
    saved: u64,
    finished: Option<Result<(), String>>,
    controls: BrushControls,
}

#[derive(Clone)]
pub(super) struct BrushIntent {
    pub(super) room: String,
    pub(super) radius: f32,
    pub(super) edit: super::mod_target::BrushEdit,
}

#[derive(Resource, Default)]
pub(crate) struct ViewportBrush {
    intent: Option<BrushIntent>,
    gesture_active: bool,
    applying: bool,
}

impl ViewportBrush {
    pub(super) fn intent(&self, space: &str) -> Option<&BrushIntent> {
        self.intent.as_ref().filter(|intent| intent.room == space)
    }

    pub(super) fn set_gesture_state(&mut self, active: bool, applying: bool) {
        self.gesture_active = active;
        self.applying = applying;
    }
}

#[derive(Clone, Copy, PartialEq)]
enum BrushTool {
    Height,
    Smooth,
    Paint,
}

pub(crate) struct BrushControls {
    room: String,
    center: [f32; 2],
    radius: f32,
    delta: f32,
    strength: f32,
    slot: Option<u16>,
    tool: Option<BrushTool>,
    error: Option<String>,
    result: Option<&'static str>,
    command: Option<TerrainCommand>,
}

enum TerrainCommand {
    Apply(BrushIntent, [f32; 2]),
    Undo,
    Redo,
    Save,
}

impl PackageTerrainEditor {
    pub(crate) fn new(
        world: &Arc<NativeWorld>,
        fields: Vec<InstalledTerrain>,
        rooms: BTreeMap<String, Arc<PackageTerrainRoom>>,
        target: Arc<ModTarget>,
        source: TerrainEditorInput,
    ) -> Result<Self, WorldError> {
        Ok(Self {
            world: WorldEditor::open_installed_terrain(Arc::clone(world), fields)?,
            rooms,
            target,
            source: Arc::new(source),
            changed: BTreeMap::new(),
            pending: None,
            saved: 0,
            finished: None,
            controls: BrushControls::new(),
        })
    }

    pub(super) fn dirty(&self) -> bool {
        self.world.history_revision() != self.saved
    }

    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn report(&mut self, result: Result<(), String>) {
        self.controls.error = result.err();
    }

    pub(crate) fn terrain(&self, space: &str) -> Option<&Terrain> {
        self.world.terrain(space)
    }

    pub(crate) fn needs_snapshot(&self, space: &str, tile: TerrainTile) -> bool {
        self.changed
            .get(space)
            .is_some_and(|tiles| tiles.contains(&tile))
    }

    pub(super) fn apply_intent(
        &mut self,
        space: &str,
        center: [f32; 2],
        radius: f32,
        edit: super::mod_target::BrushEdit,
        stream: &mut Stream,
    ) -> Result<(), String> {
        self.apply_stroke(space, &[center], radius, edit, stream)
            .map(|_| ())
    }

    pub(super) fn apply_stroke(
        &mut self,
        space: &str,
        centers: &[[f32; 2]],
        radius: f32,
        edit: super::mod_target::BrushEdit,
        stream: &mut Stream,
    ) -> Result<bool, String> {
        use super::mod_target::BrushEdit;
        let edit = match edit {
            BrushEdit::Height(delta) => TerrainEdit::Height { delta },
            BrushEdit::Smooth(strength) => TerrainEdit::Smooth { strength },
            BrushEdit::Paint(layer) => {
                let room = self
                    .rooms
                    .get(space)
                    .ok_or("Terrain is unavailable in this space.")?;
                let material = room
                    .palette
                    .iter()
                    .find_map(|(&slot, key)| (key == &layer).then_some(slot))
                    .ok_or_else(|| format!("Terrain layer {layer} is unavailable."))?;
                TerrainEdit::Paint { material }
            }
        };
        self.apply_terrain_stroke(space, centers, radius, edit, stream)
    }

    pub(crate) fn apply_brush(
        &mut self,
        space: &str,
        brush: mundus_world::TerrainBrush,
        stream: &mut Stream,
    ) -> Result<bool, String> {
        self.apply_terrain_stroke(space, &[brush.center], brush.radius, brush.edit, stream)
    }

    fn apply_terrain_stroke(
        &mut self,
        space: &str,
        centers: &[[f32; 2]],
        radius: f32,
        edit: TerrainEdit,
        stream: &mut Stream,
    ) -> Result<bool, String> {
        let changed = self
            .world
            .apply_terrain_stroke(space, centers, radius, edit)
            .map_err(|error| error.to_string())?;
        self.apply_change(stream);
        Ok(changed)
    }

    pub(super) fn report_stroke(&mut self, result: Result<bool, String>) {
        self.controls.result = result.as_ref().ok().map(|changed| {
            if *changed {
                "Stroke applied"
            } else {
                "No terrain samples changed. Try a larger radius or a different surface."
            }
        });
        self.controls.error = result.err();
        self.finished = None;
    }

    pub(super) fn apply_controls(&mut self, stroke_reserved: bool, stream: &mut Stream) {
        let Some(command) = self.controls.command.take().filter(|_| !stroke_reserved) else {
            return;
        };
        match command {
            TerrainCommand::Apply(brush, center) => {
                let result =
                    self.apply_stroke(&brush.room, &[center], brush.radius, brush.edit, stream);
                self.report_stroke(result);
            }
            TerrainCommand::Undo => {
                if self.undo(stream) {
                    self.report_stroke(Ok(true));
                    self.controls.result = Some("Stroke undone");
                }
            }
            TerrainCommand::Redo => {
                if self.redo(stream) {
                    self.report_stroke(Ok(true));
                    self.controls.result = Some("Stroke reapplied");
                }
            }
            TerrainCommand::Save => self.controls.error = self.save().err(),
        }
    }

    pub(crate) fn undo(&mut self, stream: &mut Stream) -> bool {
        let changed = self.world.undo();
        self.apply_change(stream);
        changed
    }

    pub(crate) fn redo(&mut self, stream: &mut Stream) -> bool {
        let changed = self.world.redo();
        self.apply_change(stream);
        changed
    }

    fn apply_change(&mut self, stream: &mut Stream) {
        let Some(EditorChange::Terrain {
            space,
            pages,
            samples,
        }) = self.world.take_last_change()
        else {
            return;
        };
        let depth = self.rooms[&space]
            .layout
            .overview_root()
            .map_or(0, |root| root.level);
        let changed = self.changed.entry(space.clone()).or_default();
        for &coord in &pages {
            for level in 0..=depth {
                changed.insert(TerrainTile {
                    level,
                    coord: coord.map(|axis| axis >> level),
                });
            }
        }
        stream.terrain_changed(space, pages, samples);
    }

    pub(crate) fn save(&mut self) -> Result<(), String> {
        if self.pending.is_some() {
            return Err("A terrain save is already in progress.".into());
        }
        let fields = self
            .changed
            .keys()
            .filter_map(|space| {
                let (_, values) = self.world.terrain_override(space)?;
                Some((self.rooms[space].clone(), values))
            })
            .collect::<Vec<_>>();
        self.finished = None;
        if fields.is_empty() {
            self.finished = Some(Ok(()));
            return Ok(());
        }
        let target = Arc::clone(&self.target);
        let source = Arc::clone(&self.source);
        let revision = self.world.history_revision();
        self.pending = Some(IoTaskPool::get().spawn(async move {
            let result = (|| {
                let mut section = source.owned.clone();
                for (room, values) in fields {
                    update_owned(
                        &mut section,
                        &room,
                        values,
                        source.blocked_heights.get(&room.key),
                        source.blocked_paint.get(&room.key),
                    )?;
                }
                target
                    .save_terrain(&section)
                    .map_err(|error| error.to_string())
            })();
            (revision, result)
        }));
        Ok(())
    }

    pub(crate) fn save_finished(&self) -> Option<&Result<(), String>> {
        self.finished.as_ref()
    }
}

pub(crate) fn poll_save(mut editor: ResMut<PackageTerrainEditor>) {
    let Some((revision, result)) = editor
        .pending
        .as_mut()
        .and_then(|task| block_on(poll_once(task)))
    else {
        return;
    };
    editor.pending = None;
    editor.finished = Some(result.map(|source| {
        editor.source = Arc::new(source);
        editor.saved = revision;
    }));
}

pub(crate) fn local_overrides(
    key: &TerrainKey,
    field: &TerrainField,
    section: &TerrainSection,
    blocked: &TerrainEditBlockers,
) -> Result<TerrainOverrides, String> {
    let mut local = TerrainOverrides::default();
    let Some(owned) = section.terrains.iter().find(|f| &f.terrain == key) else {
        return Ok(local);
    };
    let slots: BTreeMap<_, _> = field
        .palette
        .iter()
        .map(|(slot, layer)| (layer, *slot))
        .collect();
    for operation in &owned.operations {
        match operation {
            TerrainOperation::Height {
                coordinate,
                height: Some(height),
            } => {
                if let Some(sample) = field.local_coordinate(*coordinate)
                    && !blocked.heights.contains(&sample)
                {
                    local.heights.insert(sample, *height);
                }
            }
            TerrainOperation::Paint {
                coordinate,
                weights: Some(weights),
            } => {
                if let Some(sample) = field.local_coordinate(*coordinate)
                    && !blocked.paint.contains(&sample)
                {
                    let [weight] = weights.as_slice() else {
                        return Err(format!(
                            "Terrain {key} has unsupported writable paint weights"
                        ));
                    };
                    let slot = slots.get(&weight.layer).ok_or_else(|| {
                        format!(
                            "Terrain {key} has no writable palette slot for {}",
                            weight.layer
                        )
                    })?;
                    local.paint.insert(sample, *slot);
                }
            }
            _ => {}
        }
    }
    Ok(local)
}

fn update_owned(
    section: &mut TerrainSection,
    room: &PackageTerrainRoom,
    values: TerrainOverrides,
    blocked_heights: Option<&BTreeSet<[i64; 2]>>,
    blocked_paint: Option<&BTreeSet<[i64; 2]>>,
) -> Result<(), String> {
    let index = section
        .terrains
        .iter()
        .position(|field| field.terrain == room.key);
    if index.is_none() && values.heights.is_empty() && values.paint.is_empty() {
        return Ok(());
    }
    let index = index.unwrap_or_else(|| {
        let index = section.terrains.len();
        section.terrains.push(TerrainSectionField {
            terrain: room.key.clone(),
            grid: room.grid,
            operations: Vec::new(),
        });
        index
    });
    let field = &mut section.terrains[index];
    let inside = |coordinate: [i64; 2]| {
        (0..2).all(|axis| {
            coordinate[axis]
                .checked_sub(room.cell_origin[axis])
                .is_some_and(|local| (0..i64::from(room.layout.dimensions[axis])).contains(&local))
        })
    };
    let height_masked =
        |coordinate: [i64; 2]| blocked_heights.is_some_and(|set| set.contains(&coordinate));
    let paint_masked =
        |coordinate: [i64; 2]| blocked_paint.is_some_and(|set| set.contains(&coordinate));
    // Keep the writable package's exact wire operations for masked channels.
    // They can become active again when the higher provider is disabled.
    field.operations.retain(|operation| match operation {
        TerrainOperation::Height { coordinate, .. } => {
            !inside(*coordinate) || height_masked(*coordinate)
        }
        TerrainOperation::Paint { coordinate, .. } => {
            !inside(*coordinate) || paint_masked(*coordinate)
        }
        TerrainOperation::Cell { .. } => true,
    });
    let absolute = |coordinate: [u32; 2]| -> Result<[i64; 2], String> {
        Ok([
            room.cell_origin[0]
                .checked_add(i64::from(coordinate[0]))
                .ok_or("Terrain X coordinate overflow")?,
            room.cell_origin[1]
                .checked_add(i64::from(coordinate[1]))
                .ok_or("Terrain Z coordinate overflow")?,
        ])
    };
    for (coordinate, height) in values.heights {
        let coordinate = absolute(coordinate)?;
        if height_masked(coordinate) {
            return Err(format!(
                "Terrain {} cannot save masked height at {coordinate:?}",
                room.key
            ));
        }
        field.operations.push(TerrainOperation::Height {
            coordinate,
            height: Some(height),
        });
    }
    for (coordinate, slot) in values.paint {
        let coordinate = absolute(coordinate)?;
        if paint_masked(coordinate) {
            return Err(format!(
                "Terrain {} cannot save masked paint at {coordinate:?}",
                room.key
            ));
        }
        let layer = room
            .palette
            .get(&slot)
            .ok_or_else(|| format!("Terrain {} invalid paint slot {slot}", room.key))?;
        field.operations.push(TerrainOperation::Paint {
            coordinate,
            weights: Some(vec![TerrainWeight {
                layer: layer.clone(),
                weight: u16::MAX,
            }]),
        });
    }
    if field.operations.is_empty() {
        section.terrains.remove(index);
    }
    Ok(())
}

pub(super) fn dispatch_brush(
    editor: Option<&mut PackageTerrainEditor>,
    mode: &mut super::mod_target::Mode,
    stream: &mut Stream,
    space: &str,
    center: [f32; 2],
    radius: f32,
    edit: super::mod_target::BrushEdit,
) -> Result<(), String> {
    if let Some(editor) = editor {
        editor.apply_intent(space, center, radius, edit, stream)
    } else {
        mode.request(super::mod_target::PendingEdit::Brush {
            space: space.to_owned(),
            center,
            radius,
            edit,
        })
    }
}

impl BrushControls {
    fn new() -> Self {
        Self {
            room: String::new(),
            center: [0.; 2],
            radius: 2.,
            delta: 0.5,
            strength: 0.5,
            slot: None,
            tool: None,
            error: None,
            result: None,
            command: None,
        }
    }

    fn tools(
        &mut self,
        ui: &mut egui::Ui,
        pilot: &Pilot,
        room: &PackageTerrainRoom,
        snapshot: Option<&mundus_records::Snapshot>,
        can_paint: impl Fn(&mundus_records::TerrainLayerKey) -> bool,
    ) -> Option<super::mod_target::BrushEdit> {
        use super::mod_target::BrushEdit;
        let palette = room.palette.as_ref();
        if self.room != pilot.space {
            self.room.clone_from(&pilot.space);
            self.center = [pilot.pose.translation[0], pilot.pose.translation[2]];
            self.slot = None;
        }
        let previous_tool = self.tool;
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.tool, None, "Select");
            ui.selectable_value(&mut self.tool, Some(BrushTool::Height), "Raise / lower");
            ui.selectable_value(&mut self.tool, Some(BrushTool::Smooth), "Smooth");
            ui.selectable_value(&mut self.tool, Some(BrushTool::Paint), "Paint");
        });
        if self.tool != previous_tool {
            self.error = None;
            self.result = None;
        }
        let Some(tool) = self.tool else {
            ui.label("Choose a brush to edit the terrain.");
            return None;
        };
        ui.add(
            egui::DragValue::new(&mut self.radius)
                .prefix("Radius ")
                .suffix(" m")
                .range(0.01..=f32::MAX),
        );
        match tool {
            BrushTool::Height => {
                ui.add(
                    egui::DragValue::new(&mut self.delta)
                        .prefix("Height change ")
                        .suffix(" m"),
                );
                Some(BrushEdit::Height(self.delta))
            }
            BrushTool::Smooth => {
                ui.add(
                    egui::DragValue::new(&mut self.strength)
                        .prefix("Strength ")
                        .speed(0.01)
                        .range(0.0..=1.0),
                );
                Some(BrushEdit::Smooth(self.strength))
            }
            BrushTool::Paint => {
                if self
                    .slot
                    .and_then(|slot| palette.get(&slot))
                    .is_none_or(|layer| !can_paint(layer))
                {
                    self.slot = palette
                        .iter()
                        .find_map(|(&slot, layer)| can_paint(layer).then_some(slot));
                }
                let Some(slot) = self.slot else {
                    ui.label("No terrain layers available to this mod.");
                    return None;
                };
                egui::ComboBox::from_label("Terrain layer")
                    .selected_text(layer_name(snapshot, &palette[&slot], slot))
                    .show_ui(ui, |ui| {
                        for (&slot, layer) in palette {
                            if can_paint(layer) {
                                ui.selectable_value(
                                    &mut self.slot,
                                    Some(slot),
                                    layer_name(snapshot, layer, slot),
                                )
                                .on_hover_text(layer.to_string());
                            }
                        }
                    });
                let selected = self.slot.unwrap_or(slot);
                let layer = &palette[&selected];
                if let Some(&[r, g, b, _]) = room.appearance.linear_palette().get(&selected) {
                    let color = Color::linear_rgb(r, g, b).to_srgba();
                    let rgb = [color.red, color.green, color.blue]
                        .map(|component| (component * 255.).round() as u8);
                    let swatch = egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                    ui.horizontal(|ui| {
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(16., 12.), egui::Sense::hover());
                        ui.painter().rect_filled(rect, 2., swatch);
                        ui.label("Layer color");
                    });
                }
                ui.collapsing("Layer identity", |ui| {
                    super::copy_key(ui, "Terrain layer", layer)
                });
                Some(BrushEdit::Paint(layer.clone()))
            }
        }
    }
}

fn layer_name(
    snapshot: Option<&mundus_records::Snapshot>,
    layer: &mundus_records::TerrainLayerKey,
    slot: u16,
) -> String {
    if let Some(snapshot) = snapshot
        && let mundus_records::Lookup::Found(record) = snapshot.outcome(layer.as_record_key())
        && let Some(name) = record.editor_id.as_deref()
    {
        name.to_owned()
    } else {
        format!("Layer {slot}")
    }
}

fn terrain_window(context: &egui::Context) -> egui::Window<'static> {
    let viewport = context.viewport_rect();
    egui::Window::new("Terrain")
        .default_pos([viewport.left() + 24., viewport.top() + 65.])
        .default_width(295.)
        .default_open(viewport.width() >= 760.)
}

pub(crate) fn browse_tools(
    editor: Option<Res<PackageTerrainEditor>>,
    mut mode: ResMut<super::mod_target::Mode>,
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    mut contexts: EguiContexts,
    viewport: super::workbench::UiViewport,
    mut layout: ResMut<super::workbench::Layout>,
    tab: Res<super::workbench::Tab>,
) -> Result {
    if editor.is_some() || *tab != super::workbench::Tab::Terrain {
        return Ok(());
    }
    let context = contexts.ctx_mut()?;
    super::workbench::inspector(context, &viewport, &mut layout, *tab, |ui| {
        ui.heading(&pilot.space);
        if stream.package_terrain(&pilot.space).is_none() {
            ui.label("This space has no editable terrain. Navigate to a space with terrain.");
        } else {
            ui.label("Choose a writable active mod to use terrain brushes.");
            if ui
                .add_enabled(!mode.editing(), egui::Button::new("Choose active mod…"))
                .clicked()
                && let Err(error) = mode.open_picker(None)
            {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
        }
    });
    Ok(())
}

pub(crate) fn panel(
    mut editor: ResMut<PackageTerrainEditor>,
    mode: Option<Res<super::mod_target::Mode>>,
    workspace: Option<Res<super::records::Workspace>>,
    mut stream: ResMut<Stream>,
    pilot: Res<Pilot>,
    mut contexts: EguiContexts,
    viewport: super::workbench::UiViewport,
    layout: Option<ResMut<super::workbench::Layout>>,
    tab: Option<Res<super::workbench::Tab>>,
    mut brush: Option<ResMut<ViewportBrush>>,
) -> Result {
    if tab
        .as_deref()
        .is_some_and(|tab| *tab != super::workbench::Tab::Terrain)
    {
        return Ok(());
    }
    if tab.is_none() && !editor.rooms.contains_key(&pilot.space) {
        return Ok(());
    }
    let context = contexts.ctx_mut()?;
    let visible = workspace.as_deref().map(super::records::Workspace::visible);
    let show = |ui: &mut egui::Ui| {
        if let Some(brush) = &mut brush {
            brush.intent = None;
        }
        ui.heading(&pilot.space);
        let Some(room) = editor.rooms.get(&pilot.space).cloned() else {
            ui.label("This space has no editable terrain. Navigate to a space with terrain.");
            return;
        };
        ui.label(format!("Active mod · {}", editor.source.package));
        if mode.as_ref().is_some_and(|mode| mode.editing()) {
            ui.label("Changing active mod…");
            return;
        }
        if !room.editable {
            ui.label("Choose an active mod that loads after the terrain owner.");
            return;
        }
        ui.separator();
        let source = editor.source.clone();
        let snapshot = visible.as_ref().map(|store| store.snapshot());
        let edit = editor.controls.tools(ui, &pilot, &room, snapshot, |layer| {
            source.can_reference_layer(layer)
        });
        let gesture_active = brush.as_deref().is_some_and(|brush| brush.gesture_active);
        if let Some(edit) = edit {
            let intent = BrushIntent {
                room: pilot.space.clone(),
                radius: editor.controls.radius,
                edit,
            };
            if let Some(brush) = &mut brush {
                brush.intent = Some(intent.clone());
                ui.label("Click for a dab or drag across the terrain. Release to apply.");
            }
            ui.collapsing("Apply at coordinates", |ui| {
                ui.add_enabled_ui(!gesture_active, |ui| {
                    super::coordinates(ui, &mut editor.controls.center, &["X", "Z"]);
                    if ui.button("Apply brush").clicked() {
                        editor.controls.command =
                            Some(TerrainCommand::Apply(intent, editor.controls.center));
                    }
                });
            });
        }

        ui.separator();
        if brush.as_deref().is_some_and(|brush| brush.applying) {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Applying stroke…");
            });
        } else if let Some(error) = &editor.controls.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        } else if editor.pending.is_some() {
            ui.label("Saving terrain…");
        } else if let Some(result) = editor.save_finished() {
            ui.label(match result {
                Ok(()) => "Terrain saved",
                Err(error) => error,
            });
        } else if let Some(result) = editor.controls.result {
            ui.label(result);
        }
        let can_undo = editor.world.can_undo();
        let can_redo = editor.world.can_redo();
        if can_undo || can_redo || editor.dirty() {
            ui.add_enabled_ui(!gesture_active, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if can_undo && ui.button("Undo").clicked() {
                        editor.controls.command = Some(TerrainCommand::Undo);
                    }
                    if can_redo && ui.button("Redo").clicked() {
                        editor.controls.command = Some(TerrainCommand::Redo);
                    }
                    if editor.dirty()
                        && ui
                            .add_enabled(!editor.busy(), egui::Button::new("Save terrain"))
                            .clicked()
                    {
                        editor.controls.command = Some(TerrainCommand::Save);
                    }
                });
            });
        }
        if brush.is_none() {
            editor.apply_controls(false, &mut stream);
        }
    };
    if let (Some(tab), Some(mut layout)) = (tab, layout) {
        super::workbench::inspector(context, &viewport, &mut layout, *tab, show);
    } else {
        terrain_window(context).show(context, show);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_cook::terrain_input::TerrainGrid;
    use mundus_world::TerrainBrush;
    use mundus_world::{TerrainLayout, TerrainSample, WorldIndex};

    #[test]
    fn height_edit_roundtrips_masked_paint_and_height_tombstones() {
        let key: TerrainKey = "mundus.base:0xa6".parse().unwrap();
        let shown = "mundus.base:0xa7".parse().unwrap();
        let hidden = "other.mod:0x1".parse().unwrap();
        let grid = TerrainGrid {
            origin: [3., -1.],
            spacing: 1.,
            paint_steps_per_cell: 1,
        };
        let field = TerrainField {
            space: "mundus.base:0xa1".parse().unwrap(),
            grid,
            terrain: Terrain {
                origin: [-1., 2.],
                spacing: 1.,
                dimensions: [3, 3],
                samples: vec![
                    TerrainSample {
                        height: 0.,
                        material: 7
                    };
                    9
                ],
            },
            cell_origin: [-4, 3],
            palette: BTreeMap::from([(7, shown)]),
        };
        let masked = vec![
            TerrainOperation::Height {
                coordinate: [-4, 4],
                height: None,
            },
            TerrainOperation::Paint {
                coordinate: [-3, 4],
                weights: Some(vec![TerrainWeight {
                    layer: hidden,
                    weight: u16::MAX,
                }]),
            },
            TerrainOperation::Paint {
                coordinate: [-2, 4],
                weights: None,
            },
        ];
        let mut section = TerrainSection {
            terrains: vec![TerrainSectionField {
                terrain: key.clone(),
                grid,
                operations: masked.clone(),
            }],
            ..TerrainSection::default()
        };
        let local = |section: &TerrainSection| {
            local_overrides(
                &key,
                &field,
                section,
                &TerrainEditBlockers {
                    heights: BTreeSet::from([[0, 1]]),
                    paint: BTreeSet::from([[1, 1], [2, 1]]),
                },
            )
            .unwrap()
        };
        let initial = local(&section);
        assert!(initial.heights.is_empty() && initial.paint.is_empty());

        let header = Arc::new(
            WorldIndex::from_bytes(include_bytes!(
                "../../../../data/portal-lab/world/portal-lab/index.json"
            ))
            .unwrap(),
        );
        let mut world = WorldEditor::open_installed_terrain(
            crate::test_content::portal_world(header),
            [InstalledTerrain {
                space: "courtyard".into(),
                key: key.clone(),
                terrain: field.terrain.clone(),
                palette: BTreeSet::from([7]),
                local: initial,
                blocked: TerrainEditBlockers {
                    heights: BTreeSet::from([[0, 1]]),
                    paint: BTreeSet::from([[1, 1], [2, 1]]),
                },
            }],
        )
        .unwrap();
        assert!(
            world
                .apply_terrain_brush(
                    "courtyard",
                    TerrainBrush {
                        center: [0., 3.],
                        radius: 0.25,
                        edit: TerrainEdit::Height { delta: 0.5 },
                    }
                )
                .unwrap()
        );
        let (_, edited) = world.terrain_override("courtyard").unwrap();
        let room = PackageTerrainRoom {
            key: key.clone(),
            grid,
            layout: TerrainLayout::from(&field.terrain),
            cell_origin: field.cell_origin,
            palette: Arc::new(field.palette.clone()),
            appearance: Arc::default(),
            editable: true,
            inspect_samples: false,
        };
        update_owned(
            &mut section,
            &room,
            edited,
            Some(&BTreeSet::from([[-4, 4]])),
            Some(&BTreeSet::from([[-3, 4], [-2, 4]])),
        )
        .unwrap();

        let reopened: TerrainSection =
            serde_json::from_slice(&serde_json::to_vec(&section).unwrap()).unwrap();
        let mut expected = masked;
        expected.push(TerrainOperation::Height {
            coordinate: [-3, 4],
            height: Some(0.5),
        });
        assert_eq!(reopened.terrains[0].operations, expected);
        assert_eq!(local(&reopened).heights, BTreeMap::from([([1, 1], 0.5)]));
        assert!(local_overrides(&key, &field, &reopened, &TerrainEditBlockers::default()).is_err());
    }
}
