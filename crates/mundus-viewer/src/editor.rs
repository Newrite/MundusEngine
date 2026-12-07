use std::{
    collections::HashMap,
    error::Error,
    fs,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{Pilot, SceneIndex, stream::Stream, terrain::TerrainStream};
use bevy::prelude::*;
use bevy_egui::{EguiContexts, egui};
use mundus_vfs::Vfs;
use mundus_world::{
    EditorChange, Placement, PlacementMarker, Portal, PortalEndpoint, Pose, Space, Sun,
    TerrainBrush, TerrainEdit, USER_LAYER_KEY, WorldEditor, WorldError,
};

mod hlod;
pub(crate) use hlod::RegionalCanopySource;
pub(crate) mod lighting;
pub(super) mod mod_target;
pub(super) mod profiles;
pub(crate) mod records;
pub(crate) mod selection_outline;
pub(crate) mod terrain;
pub(crate) mod texture_retention;
pub(crate) mod viewport_pick;
pub(crate) mod workbench;

struct PlacementSelection {
    id: String,
    ordinal: usize,
    recorded_position: [f32; 3],
    position: [f32; 3],
}

impl PlacementSelection {
    fn resolve(&mut self, placements: &[Placement]) -> Option<usize> {
        if placements.get(self.ordinal).is_none_or(|p| p.id != self.id) {
            self.ordinal = placements.iter().position(|p| p.id == self.id)?;
        }
        Some(self.ordinal)
    }
}

fn set_placement_selection(
    selections: &mut HashMap<String, PlacementSelection>,
    space: &str,
    placement: &Placement,
    ordinal: usize,
) {
    if let Some(selection) = selections.get_mut(space)
        && selection.id == placement.id
    {
        selection.ordinal = ordinal;
        return;
    }
    selections.insert(
        space.to_owned(),
        PlacementSelection {
            id: placement.id.clone(),
            ordinal,
            recorded_position: placement.pose.translation,
            position: placement.pose.translation,
        },
    );
}

struct PortalDraft {
    half_size: [f32; 2],
    sides: [EndpointDraft; 2],
}

impl From<&Portal> for PortalDraft {
    fn from(portal: &Portal) -> Self {
        Self {
            half_size: portal.half_size,
            sides: [&portal.a, &portal.b].map(EndpointDraft::from),
        }
    }
}

struct EndpointDraft {
    space: String,
    position: [f32; 3],
    angles: [f32; 3],
    original_angles: [f32; 3],
    original_rotation: [f32; 4],
}

impl From<&PortalEndpoint> for EndpointDraft {
    fn from(endpoint: &PortalEndpoint) -> Self {
        let rotation = Quat::from_array(endpoint.pose.rotation).normalize();
        let (yaw, pitch, roll) = rotation.to_euler(EulerRot::YXZ);
        let angles = [yaw, pitch, roll].map(f32::to_degrees);
        Self {
            space: endpoint.space.clone(),
            position: endpoint.pose.translation,
            angles,
            original_angles: angles,
            original_rotation: endpoint.pose.rotation,
        }
    }
}

impl EndpointDraft {
    fn endpoint(&self) -> PortalEndpoint {
        let rotation = if self.angles == self.original_angles {
            self.original_rotation
        } else {
            let [yaw, pitch, roll] = self.angles.map(f32::to_radians);
            Quat::from_euler(EulerRot::YXZ, yaw, pitch, roll).to_array()
        };
        PortalEndpoint {
            space: self.space.clone(),
            pose: Pose {
                translation: self.position,
                rotation,
            },
        }
    }

    fn show(&mut self, ui: &mut egui::Ui, heading: &str, spaces: &[Space]) {
        ui.push_id(heading, |ui| {
            ui.label(heading);
            let mut chosen = self.space.as_str();
            egui::ComboBox::from_label("Space")
                .selected_text(chosen)
                .show_ui(ui, |ui| {
                    for space in spaces {
                        ui.selectable_value(&mut chosen, space.id.as_str(), &space.id);
                    }
                });
            if chosen != self.space {
                self.space = chosen.to_owned();
            }
            coordinates(ui, &mut self.position, &["X", "Y", "Z"]);
            ui.horizontal_wrapped(|ui| {
                for (angle, label) in self.angles.iter_mut().zip(["Yaw", "Pitch", "Roll"]) {
                    ui.add(
                        egui::DragValue::new(angle)
                            .speed(0.25)
                            .prefix(format!("{label} "))
                            .suffix("°"),
                    );
                }
            });
        });
    }
}

struct SunDraft {
    space: String,
    source: Sun,
    direction: [f32; 3],
    illuminance: f32,
}

#[derive(Resource)]
pub struct Editor {
    pub world: WorldEditor,
    hlod: Option<hlod::Rebuild>,
    directory: PathBuf,
    save: Save,
    selections: HashMap<String, PlacementSelection>,
    #[cfg(test)]
    placement_rows_submitted: usize,
    portal: Option<String>,
    portal_revision: u64,
    portal_draft: Option<PortalDraft>,
    sun_draft: Option<SunDraft>,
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
    pub(crate) fn current_canopy(&self) -> Option<RegionalCanopySource<'_>> {
        self.hlod.as_ref()?.current_canopy(&self.world)
    }

    pub(crate) fn request_visual_forest_roots(
        &mut self,
        roots: impl IntoIterator<Item = mundus_world::hlod::HlodNode>,
    ) {
        if let Some(rebuild) = &mut self.hlod {
            rebuild.request_visual_forest_roots(roots);
        }
    }

    pub(crate) fn configure_forest_source(&self, stream: &mut Stream) {
        if let Some(rebuild) = &self.hlod {
            rebuild.configure_forest_source(stream);
        }
    }

    pub(crate) fn with_current_visual_forest<T>(
        &self,
        room: Entity,
        visit: impl FnOnce(
            &[mundus_world::hlod::HlodNode],
            crate::forest_tier_startup::CurrentForestTiers<'_>,
            &Arc<std::sync::atomic::AtomicU64>,
        ) -> T,
    ) -> Option<T> {
        self.hlod
            .as_ref()?
            .with_current_visual_forest(&self.world, room, visit)
    }

    pub fn new(world: WorldEditor, directory: PathBuf) -> Self {
        Self {
            world,
            hlod: None,
            directory,
            save: Save::Idle,
            selections: HashMap::new(),
            #[cfg(test)]
            placement_rows_submitted: 0,
            portal: None,
            portal_revision: 0,
            portal_draft: None,
            sun_draft: None,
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

    #[cfg(test)]
    pub(crate) fn enable_hlod(
        &mut self,
        recipe: mundus_cook::hlod::HlodCookRecipe,
        output: PathBuf,
    ) -> Result<(), WorldError> {
        self.enable_hlod_products(Some(recipe), None, output)
    }

    pub(crate) fn enable_hlod_products(
        &mut self,
        recipe: Option<mundus_cook::hlod::HlodCookRecipe>,
        forest: Option<(
            mundus_cook::hlod::forest_packets::ForestPacketPolicy,
            PathBuf,
        )>,
        output: PathBuf,
    ) -> Result<(), WorldError> {
        if self.hlod.is_some() {
            return Err(WorldError::Invalid(
                "editor HLOD source is already configured".into(),
            ));
        }
        let target = recipe
            .as_ref()
            .map(|recipe| recipe.target())
            .transpose()?
            .or_else(|| forest.as_ref().map(|(policy, _)| policy.target().clone()))
            .ok_or_else(|| WorldError::Invalid("editor requires an HLOD product policy".into()))?;
        if self.world.index().id != target.world
            || self.world.index().space(&target.space).is_none()
        {
            return Err(WorldError::Invalid(
                "editor HLOD recipe targets a different world or space".into(),
            ));
        }
        if forest.as_ref().is_some_and(|(policy, _)| {
            policy.target().world != target.world || policy.target().space != target.space
        }) {
            return Err(WorldError::Invalid(
                "editor HLOD products must share their verified world and room".into(),
            ));
        }
        let revision = self.world.scene_revision(&target.space);
        self.hlod = Some(hlod::Rebuild::new(recipe, forest, target, output, revision));
        Ok(())
    }

    pub(crate) fn attach_hlod_base(
        &mut self,
        pack: &Path,
        root: &Path,
        loose: Arc<Vfs>,
    ) -> Result<(), String> {
        let hlod = self
            .hlod
            .as_mut()
            .ok_or("--hlod-editor-base requires an enabled editor HLOD recipe")?;
        if self.world.scene(hlod.space()).is_some() {
            return Err("attach the editor HLOD baseline before loading its source scene".into());
        }
        let scene_key = &self
            .world
            .index()
            .space(hlod.space())
            .ok_or("editor HLOD scene is unavailable")?
            .scene;
        hlod.attach_base(pack, root, loose, scene_key)
    }

    #[cfg(test)]
    fn published_hlod(&self) -> Option<&mundus_world::hlod::service::HlodPublished> {
        self.hlod.as_ref()?.published(&self.world)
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
        self.world.publish_validated_user_layer(read, |layer| {
            publish_record(&output, |writer| Ok(layer.write(writer)?))
        })
    }

    fn select_placement(&mut self, space: &str, ordinal: usize) -> Option<&str> {
        let placement = self.world.scene(space)?.placements.get(ordinal)?;
        set_placement_selection(&mut self.selections, space, placement, ordinal);
        Some(&placement.id)
    }

    fn selected_base(&self, space: &str) -> Option<&str> {
        let selection = self.selections.get(space)?;
        let placements = &self.world.scene(space)?.placements;
        placements
            .get(selection.ordinal)
            .filter(|placement| placement.id == selection.id)
            .map(|placement| placement.base.as_str())
    }

    fn placement(&mut self, ui: &mut egui::Ui, space: &str) -> Result<bool, WorldError> {
        #[cfg(test)]
        {
            self.placement_rows_submitted = 0;
        }
        let Some(scene) = self.world.scene(space) else {
            return Ok(false);
        };
        let placements = &scene.placements;
        let selected = self
            .selections
            .get_mut(space)
            .and_then(|selection| selection.resolve(placements));
        let mut choice = None;
        egui::ComboBox::from_label("Placement")
            .selected_text(
                selected.map_or("Select object", |ordinal| placements[ordinal].id.as_str()),
            )
            .show_ui(ui, |ui| {
                // ComboBox already opens a vertical ScrollArea. Use its content origin and clip
                // rectangle with the same row layout and auto-ID pattern as ScrollArea::show_rows.
                let row_height = placement_row_height(ui);
                let spacing = ui.spacing().item_spacing.y;
                let stride = row_height + spacing;
                let top = ui.max_rect().top();
                let clip = ui.clip_rect();
                let first = (((clip.top() - top) / stride).floor() as usize).saturating_sub(1);
                let end = (((clip.bottom() - top) / stride).ceil() as usize)
                    .saturating_add(1)
                    .min(placements.len());
                ui.set_min_height((placements.len() as f32 * stride - spacing).max(0.0));
                if first >= end {
                    return;
                }
                let rect = egui::Rect::from_x_y_ranges(
                    ui.max_rect().x_range(),
                    (top + first as f32 * stride)..=(top + end as f32 * stride),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                    ui.skip_ahead_auto_ids(first);
                    for (ordinal, placement) in (first..end).zip(&placements[first..end]) {
                        let button =
                            egui::Button::selectable(selected == Some(ordinal), &placement.id)
                                .min_size(egui::vec2(0.0, row_height));
                        if ui.add(button).clicked() {
                            choice = Some(ordinal);
                        }
                        #[cfg(test)]
                        {
                            self.placement_rows_submitted += 1;
                        }
                    }
                });
            });
        let Some(ordinal) = choice.or(selected) else {
            self.selections.remove(space);
            return Ok(false);
        };
        let p = &placements[ordinal];
        if choice.is_some() {
            set_placement_selection(&mut self.selections, space, p, ordinal);
        }
        let selection = self.selections.get_mut(space).expect("selected placement");
        if selection.recorded_position != p.pose.translation {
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
        let index = self.world.index();
        let selected = self.portal.as_deref();
        let mut chosen = index
            .portals
            .iter()
            .find(|portal| Some(portal.id.as_str()) == selected)
            .or_else(|| {
                index
                    .portals
                    .iter()
                    .find(|portal| portal.endpoints(space).is_some())
            })
            .map(|portal| portal.id.as_str());
        egui::ComboBox::from_label("Portal")
            .selected_text(chosen.unwrap_or("No portal"))
            .show_ui(ui, |ui| {
                for portal in &index.portals {
                    let id = Some(portal.id.as_str());
                    if id == selected || portal.endpoints(space).is_some() {
                        ui.selectable_value(&mut chosen, id, &portal.id);
                    }
                }
            });
        let Some(portal) = index
            .portals
            .iter()
            .find(|portal| Some(portal.id.as_str()) == chosen)
        else {
            return Ok(false);
        };
        if selected != chosen {
            self.portal = Some(portal.id.clone());
            self.portal_draft = None;
        }
        let draft = self
            .portal_draft
            .get_or_insert_with(|| PortalDraft::from(portal));
        coordinates(ui, &mut draft.half_size, &["Half width", "Half height"]);
        let resize = ui.button("Resize opening").clicked();
        let apply_link = egui::CollapsingHeader::new("Link sides")
            .show(ui, |ui| {
                let [a, b] = &mut draft.sides;
                a.show(ui, "Side A", &index.spaces);
                b.show(ui, "Side B", &index.spaces);
                ui.button("Apply link").clicked()
            })
            .body_returned
            .unwrap_or(false);
        if apply_link {
            let id = portal.id.clone();
            let [a, b] = draft.sides.each_ref().map(EndpointDraft::endpoint);
            return self.world.set_portal(&id, a, b, draft.half_size);
        }
        if resize {
            let id = portal.id.clone();
            return self.world.set_portal_half_size(&id, draft.half_size);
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

    fn sun(&mut self, ui: &mut egui::Ui, space: &str) -> Result<bool, WorldError> {
        let Some(source) = self.world.scene(space).and_then(|scene| scene.sun) else {
            self.sun_draft = None;
            return Ok(false);
        };
        if self
            .sun_draft
            .as_ref()
            .is_none_or(|draft| draft.space != space || draft.source != source)
        {
            self.sun_draft = Some(SunDraft {
                space: space.to_owned(),
                source,
                direction: source.direction,
                illuminance: source.illuminance,
            });
        }
        let draft = self.sun_draft.as_mut().expect("sun draft");
        let applied = ui.collapsing("Authored sun", |ui| {
            ui.label("Direction light travels");
            coordinates(ui, &mut draft.direction, &["X ", "Y ", "Z "]);
            ui.horizontal(|ui| {
                ui.label("Illuminance");
                ui.add(
                    egui::DragValue::new(&mut draft.illuminance)
                        .speed(25.)
                        .suffix(" lx"),
                );
            });
            let changed =
                draft.direction != source.direction || draft.illuminance != source.illuminance;
            ui.add_enabled(changed, egui::Button::new("Apply sun"))
                .clicked()
        });
        if applied.body_returned == Some(true) {
            self.world
                .set_sun(space, draft.direction, draft.illuminance)
        } else {
            Ok(false)
        }
    }

    pub(crate) fn undo(&mut self, index: &mut SceneIndex, stream: &mut Stream) -> bool {
        let changed = self.world.undo();
        if changed {
            self.portal_draft = None;
            self.sun_draft = None;
        }
        self.feedback(Ok(changed), index, stream)
    }

    pub(crate) fn redo(&mut self, index: &mut SceneIndex, stream: &mut Stream) -> bool {
        let changed = self.world.redo();
        if changed {
            self.portal_draft = None;
            self.sun_draft = None;
        }
        self.feedback(Ok(changed), index, stream)
    }

    pub(crate) fn feedback(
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
                        self.portal_revision = self.portal_revision.wrapping_add(1);
                        self.portal_draft = None;
                        let source = self.world.index();
                        let updated = index
                            .0
                            .with_headers(source.header().clone(), source.source_header().clone())
                            .expect("only the portal changed");
                        *index = SceneIndex::new(Arc::new(updated));
                    }
                    EditorChange::Placement { space, ordinal } => {
                        if let Some(hlod) = self.hlod.as_mut().filter(|hlod| hlod.space() == space)
                        {
                            hlod.invalidate(self.world.scene_revision(&space));
                        }
                        stream.placement_changed_at(&space, ordinal);
                    }
                    EditorChange::Sun { space, sun } => {
                        if let Some(hlod) = self.hlod.as_mut().filter(|hlod| hlod.space() == space)
                        {
                            hlod.invalidate(self.world.scene_revision(&space));
                        }
                        stream.sun_changed(&space, sun);
                    }
                    EditorChange::Terrain {
                        space,
                        pages,
                        samples,
                    } => {
                        if let Some(hlod) = self.hlod.as_mut().filter(|hlod| hlod.space() == space)
                        {
                            hlod.invalidate(self.world.scene_revision(&space));
                        }
                        stream.terrain_changed(space, pages, samples);
                    }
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

pub(crate) fn poll_hlod(mut editor: ResMut<Editor>, index: Option<Res<SceneIndex>>) {
    let editor = &mut *editor;
    if let Some(hlod) = &mut editor.hlod {
        // Headless authoring and standalone HLOD fixtures already own their
        // canonical source. The viewer can additionally supply record surfaces.
        if let Some(index) = index {
            hlod.set_world(&index.0, &editor.world);
        }
        hlod.poll(&editor.world);
    }
}

fn placement_row_height(ui: &egui::Ui) -> f32 {
    use egui::widget_style::{Classes, WidgetState};

    let style = ui.style();
    let classes = Classes::default();
    let inactive = style.button_style(&classes, WidgetState::Inactive);
    let label_height = ui.fonts_mut(|fonts| fonts.row_height(&inactive.text_style.font_id));
    // Inactive, unselected buttons keep only their inner margin. The other states
    // use the full frame margin, including the stroke.
    let padding = [
        WidgetState::Inactive,
        WidgetState::Hovered,
        WidgetState::Active,
        WidgetState::Noninteractive,
    ]
    .into_iter()
    .map(|state| {
        style
            .button_style(&classes, state)
            .frame
            .total_margin()
            .sum()
            .y
    })
    .fold(inactive.frame.inner_margin.sum().y, f32::max);
    (label_height + padding).max(ui.spacing().interact_size.y)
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

/// Replace one validated editor record only after the complete new file is durable.
fn publish_record(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<&mut fs::File>) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let parent = path.parent().ok_or("editor record has no parent")?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut writer = BufWriter::new(temp.as_file_mut());
        write(&mut writer)?;
        writer.flush()?;
    }
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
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
        .default_height(500.)
        .vscroll(true)
        .show(ctx, |ui| {
            ui.heading(space);
            if editor.world.scene(space).is_none() {
                ui.label("Loading authoring scene");
            }
            ui.label("WASD move · Q/E lift · right drag look · O open/close");
            ui.label("Alt + left click selects a visible placement.");
            ui.separator();
            let result = editor.placement(ui, space);
            editor.feedback(result, index, stream);
            ui.separator();
            let result = editor.opening(ui, space);
            editor.feedback(result, index, stream);
            ui.separator();
            let result = editor.sun(ui, space);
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
            if let Some(hlod) = &editor.hlod {
                ui.label(hlod.status());
                if let Some(status) = hlod.forest_status() {
                    ui.label(status);
                }
            }
        });
}

#[cfg(test)]
mod tests;

fn copy_key(ui: &mut egui::Ui, label: &str, key: impl std::fmt::Display) {
    let value = key.to_string();
    ui.horizontal_wrapped(|ui| {
        ui.label(label);
        ui.monospace(&value);
        if ui
            .button("Copy")
            .on_hover_text(format!("Copy {label} key"))
            .clicked()
        {
            ui.ctx().copy_text(value);
        }
    });
}
