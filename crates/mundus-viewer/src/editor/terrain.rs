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
    EditorChange, InstalledTerrain, NativeWorld, Terrain, TerrainBrush, TerrainEdit,
    TerrainEditBlockers, TerrainOverrides, TerrainTile, WorldEditor, WorldError,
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
    revision: u64,
    saved: u64,
    finished: Option<Result<(), String>>,
    controls: BrushControls,
}

#[derive(Resource, Default)]
pub(crate) struct ViewportBrush {
    enabled: bool,
    dab: Option<(String, super::mod_target::BrushEdit)>,
    radius: f32,
}

impl ViewportBrush {
    pub(super) fn armed(&self, space: &str) -> bool {
        self.enabled && self.dab.as_ref().is_some_and(|(room, _)| room == space)
    }

    fn tools(&mut self, ui: &mut egui::Ui, space: &str) {
        if self.dab.as_ref().is_some_and(|(room, _)| room != space) {
            self.dab = None;
        }
        ui.checkbox(&mut self.enabled, "Brush in viewport")
            .on_hover_text("Choose an action below, then click the world to apply one dab.");
        if !self.enabled {
            self.dab = None;
        }
        if let Some((_, edit)) = &self.dab {
            let action = match edit {
                super::mod_target::BrushEdit::Height(_) => "Raise / lower",
                super::mod_target::BrushEdit::Smooth(_) => "Smooth",
                super::mod_target::BrushEdit::Paint(_) => "Paint",
            };
            ui.label(format!("{action} · click the viewport to apply"));
        }
    }

    fn take_intent(
        &mut self,
        space: &str,
        controls: &BrushControls,
        edit: Option<super::mod_target::BrushEdit>,
    ) -> Option<super::mod_target::BrushEdit> {
        use super::mod_target::BrushEdit;

        if !self.enabled {
            return edit;
        }
        if let Some(edit) = edit {
            self.dab = Some((space.to_owned(), edit));
        }
        self.radius = controls.radius;
        if let Some((_, edit)) = &mut self.dab {
            match edit {
                BrushEdit::Height(delta) => *delta = controls.delta,
                BrushEdit::Smooth(strength) => *strength = controls.strength,
                BrushEdit::Paint(_) => {}
            }
        }
        None
    }

    pub(super) fn intent(&self, space: &str) -> Option<(f32, super::mod_target::BrushEdit)> {
        let (room, edit) = self.dab.as_ref()?;
        (self.enabled && room == space).then(|| (self.radius, edit.clone()))
    }
}

pub(crate) struct BrushControls {
    room: String,
    center: [f32; 2],
    radius: f32,
    delta: f32,
    strength: f32,
    slot: Option<u16>,
    error: Option<String>,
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
            revision: 0,
            saved: 0,
            finished: None,
            controls: BrushControls::new(),
        })
    }

    pub(super) fn dirty(&self) -> bool {
        self.revision != self.saved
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
        use super::mod_target::BrushEdit;
        let edit = match edit {
            BrushEdit::Height(delta) => TerrainEdit::Height { delta },
            BrushEdit::Smooth(strength) => TerrainEdit::Smooth { strength },
            BrushEdit::Paint(layer) => {
                let room = self
                    .rooms
                    .get(space)
                    .ok_or("Terrain is unavailable in this Space")?;
                let material = room
                    .palette
                    .iter()
                    .find_map(|(&slot, key)| (key == &layer).then_some(slot))
                    .ok_or_else(|| format!("TerrainLayer {layer} is unavailable"))?;
                TerrainEdit::Paint { material }
            }
        };
        self.apply_brush(
            space,
            TerrainBrush {
                center,
                radius,
                edit,
            },
            stream,
        )
        .map(|_| ())
    }

    pub(crate) fn apply_brush(
        &mut self,
        space: &str,
        brush: TerrainBrush,
        stream: &mut Stream,
    ) -> Result<bool, String> {
        let changed = self
            .world
            .apply_terrain_brush(space, brush)
            .map_err(|error| error.to_string())?;
        self.apply_change(stream);
        Ok(changed)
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
        self.revision += 1;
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
        let revision = self.revision;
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
            error: None,
        }
    }

    fn tools(
        &mut self,
        ui: &mut egui::Ui,
        pilot: &Pilot,
        palette: &BTreeMap<u16, mundus_records::TerrainLayerKey>,
        can_paint: impl Fn(&mundus_records::TerrainLayerKey) -> bool,
    ) -> Option<super::mod_target::BrushEdit> {
        use super::mod_target::BrushEdit;
        if self.room != pilot.space {
            self.room.clone_from(&pilot.space);
            self.center = [pilot.pose.translation[0], pilot.pose.translation[2]];
            self.slot = palette
                .iter()
                .find_map(|(&slot, layer)| can_paint(layer).then_some(slot));
        }
        let mut edit = None;
        super::coordinates(ui, &mut self.center, &["X", "Z"]);
        ui.add(
            egui::DragValue::new(&mut self.radius)
                .prefix("Radius ")
                .range(0.01..=f32::MAX),
        );
        ui.horizontal(|ui| {
            ui.add(egui::DragValue::new(&mut self.delta).prefix("Height change "));
            if ui.button("Raise / lower").clicked() {
                edit = Some(BrushEdit::Height(self.delta));
            }
        });
        ui.horizontal(|ui| {
            ui.add(
                egui::DragValue::new(&mut self.strength)
                    .prefix("Strength ")
                    .range(0.0..=1.0),
            );
            if ui.button("Smooth").clicked() {
                edit = Some(BrushEdit::Smooth(self.strength));
            }
        });
        ui.horizontal(|ui| {
            egui::ComboBox::from_label("Terrain layer")
                .selected_text(self.slot.map_or_else(
                    || "No writable layers".to_owned(),
                    |slot| palette[&slot].to_string(),
                ))
                .show_ui(ui, |ui| {
                    for (&slot, layer) in palette {
                        if can_paint(layer) {
                            ui.selectable_value(&mut self.slot, Some(slot), layer.to_string());
                        }
                    }
                });
            if let Some(slot) = self.slot
                && ui.button("Paint").clicked()
            {
                edit = Some(BrushEdit::Paint(palette[&slot].clone()));
            }
        });
        edit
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
    mut stream: ResMut<Stream>,
    pilot: Res<Pilot>,
    mut controls: Local<Option<BrushControls>>,
    mut brush: ResMut<ViewportBrush>,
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
        let Some(room) = stream.package_terrain(&pilot.space).cloned() else {
            ui.label("This space has no terrain to edit.");
            return;
        };
        let controls = controls.get_or_insert_with(BrushControls::new);
        brush.tools(ui, &pilot.space);
        let edit = controls.tools(ui, &pilot, &room.palette, |_| true);
        if let Some(edit) = brush.take_intent(&pilot.space, controls, edit) {
            controls.error = dispatch_brush(
                None,
                &mut mode,
                &mut stream,
                &pilot.space,
                controls.center,
                controls.radius,
                edit,
            )
            .err();
        }
        if let Some(error) = &controls.error {
            ui.label(error);
        }
    });
    Ok(())
}

pub(crate) fn panel(
    mut editor: ResMut<PackageTerrainEditor>,
    mode: Option<Res<super::mod_target::Mode>>,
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
    let show = |ui: &mut egui::Ui| {
        let Some(room) = editor.rooms.get(&pilot.space).cloned() else {
            ui.label("This space has no terrain to edit.");
            return;
        };
        ui.label(format!("Active mod · {}", editor.source.package));
        if mode.as_ref().is_some_and(|mode| mode.editing()) {
            ui.label("Changing active mod…");
            return;
        }
        if !room.editable {
            ui.label("The active mod must load after this terrain's owner.");
            return;
        }
        let source = editor.source.clone();
        let controls = &mut editor.controls;
        if let Some(brush) = &mut brush {
            brush.tools(ui, &pilot.space);
        }
        let edit = controls.tools(ui, &pilot, &room.palette, |layer| {
            source.can_reference_layer(layer)
        });
        let edit = match &mut brush {
            Some(brush) => brush.take_intent(&pilot.space, controls, edit),
            None => edit,
        };
        if let Some(edit) = edit {
            let (center, radius) = (controls.center, controls.radius);
            let result = editor.apply_intent(&pilot.space, center, radius, edit, &mut stream);
            editor.report(result);
        }
        ui.horizontal(|ui| {
            if ui.button("Undo").clicked() {
                editor.undo(&mut stream);
            }
            if ui.button("Redo").clicked() {
                editor.redo(&mut stream);
            }
            if ui
                .add_enabled(
                    !editor.busy() && editor.dirty(),
                    egui::Button::new("Save terrain"),
                )
                .clicked()
            {
                editor.controls.error = editor.save().err();
            }
        });
        if let Some(error) = &editor.controls.error {
            ui.label(error);
        } else if editor.pending.is_some() {
            ui.label("Saving terrain…");
        } else if let Some(result) = editor.save_finished() {
            ui.label(match result {
                Ok(()) => "Terrain saved",
                Err(error) => error,
            });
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
