//! Session-local authoring state for one stable placement at a time.
use crate::editor::mod_target::proof::{Widget, Widgets};
use std::sync::Arc;

use bevy::prelude::*;
use bevy::tasks::{IoTaskPool, Task, block_on, poll_once};
use bevy_egui::egui;
use mundus_cook::placement_input::{PlacementOperation, PlacementPut};
use mundus_cook::records::installation::{ModTarget, PlacementSave};
use mundus_records::{PackageId, PlacementKey, Snapshot, SpaceKey};
use mundus_world::{KeyedPlacementLookupOutcome, NativeWorld, Placement, Pose};
use serde::{Deserialize, Serialize};

use super::{Action, Browser, Lookup, poll_lookup, space_label};
use crate::{
    Pilot, SceneIndex,
    memory::Memory,
    pose,
    stream::{PlacementExclusion, Stream},
};

pub(in crate::editor::records) mod pointer;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(in crate::editor) struct Carry {
    drafts: Vec<Draft>,
    view: Option<View>,
    pub(super) rebase: bool,
}

impl Carry {
    pub(in crate::editor) fn close_view(&mut self) -> Option<(String, Pose, bool)> {
        let saved = self.view.take()?.previous;
        Some((saved.space, saved.pose, saved.open))
    }

    pub(in crate::editor) fn rebase(&self) -> bool {
        self.rebase
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Draft {
    target: PackageId,
    key: PlacementKey,
    baseline: Option<PlacementOperation>,
    current: Option<PlacementOperation>,
    source: Option<PackageId>,
    undo: Vec<Option<PlacementOperation>>,
    redo: Vec<Option<PlacementOperation>>,
    blocked: bool,
}

impl Draft {
    fn changed(&self) -> bool {
        self.baseline != self.current
    }

    fn set(&mut self, next: Option<PlacementOperation>) {
        if next != self.current {
            self.undo.push(std::mem::replace(&mut self.current, next));
            self.redo.clear();
        }
    }

    fn undo(&mut self) {
        if self.blocked {
            self.current = self.undo.pop().unwrap_or_else(|| self.baseline.clone());
            self.blocked = false;
        } else if let Some(previous) = self.undo.pop() {
            self.redo
                .push(std::mem::replace(&mut self.current, previous));
        }
    }

    fn redo(&mut self) {
        if !self.blocked
            && let Some(next) = self.redo.pop()
        {
            self.undo.push(std::mem::replace(&mut self.current, next));
        }
    }

    fn rebase(
        &mut self,
        baseline: Option<PlacementOperation>,
        source: Option<&PlacementOperation>,
    ) {
        let template = baseline.as_ref().or(source);
        let rebase = |operation: &mut Option<PlacementOperation>| {
            if *operation == self.baseline {
                operation.clone_from(&baseline);
            } else if let Some(PlacementOperation::Put { put, .. }) = operation {
                let Some(PlacementOperation::Put { space, put: base }) = template else {
                    return false;
                };
                let pose = put.pose;
                *operation = Some(PlacementOperation::Put {
                    space: space.clone(),
                    put: PlacementPut {
                        pose,
                        ..base.clone()
                    },
                });
            }
            true
        };
        self.blocked = !rebase(&mut self.current);
        self.undo.retain_mut(rebase);
        self.redo.retain_mut(rebase);
        self.baseline = baseline;
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Navigation {
    space: String,
    pose: Pose,
    open: bool,
}

impl Navigation {
    fn capture(pilot: &Pilot) -> Self {
        Self {
            space: pilot.space.clone(),
            pose: pilot.pose,
            open: pilot.open,
        }
    }

    fn restore(&self, pilot: &mut Pilot) {
        pilot.space.clone_from(&self.space);
        pilot.pose = self.pose;
        pilot.open = self.open;
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct View {
    target: PackageId,
    key: PlacementKey,
    source: PackageId,
    previous: Navigation,
}

#[derive(Clone)]
pub(in crate::editor) enum Command {
    Open(PackageId),
    Profile,
    ApplyPose(Pose),
    Remove,
    Drop,
    Undo,
    Redo,
    Save,
    Reload,
}

#[derive(Default)]
pub(in crate::editor::records) struct Edit {
    pub(in crate::editor::records) carry: Carry,
    drag: Option<pointer::Drag>,
    // The preview retains the active exclusion lookup when inspection changes.
    // While both inspect the same key they use the same lookup.
    preview_lookup: Option<Lookup>,
    pub(super) number_pose: Option<Pose>,
    pub(in crate::editor::records) status: Option<String>,
    save: Option<Saving>,
    pub(in crate::editor::records) refresh: bool,
    exit: Option<Navigation>,
}

struct Saving {
    target: PackageId,
    key: PlacementKey,
    task: Task<Result<PlacementSave, String>>,
}

pub(in crate::editor::records) struct Preview {
    pub(in crate::editor::records) key: PlacementKey,
    pub(in crate::editor::records) target: PackageId,
    pub(in crate::editor::records) source: PackageId,
    pub(in crate::editor::records) room: String,
    pub(in crate::editor::records) space: SpaceKey,
    pub(in crate::editor::records) record: Placement,
    pub(in crate::editor::records) exclusion: Option<PlacementExclusion>,
}

impl Browser {
    fn published(&self, key: &PlacementKey, provider: &PackageId) -> Option<&PlacementOperation> {
        self.history
            .entry(key)?
            .versions
            .iter()
            .find(|version| &version.provider == provider)
            .map(|version| &version.operation)
    }

    fn draft(&self, target: &PackageId) -> Option<&Draft> {
        self.draft_for(self.state.key.as_ref()?, target)
    }

    fn draft_for(&self, key: &PlacementKey, target: &PackageId) -> Option<&Draft> {
        self.edit
            .carry
            .drafts
            .iter()
            .find(|draft| &draft.key == key && &draft.target == target)
    }

    pub(in crate::editor::records) fn has_placement_changes(&self) -> bool {
        self.edit
            .carry
            .drafts
            .iter()
            .any(|draft| draft.changed() || draft.blocked)
    }

    pub(in crate::editor::records) fn has_placement_drafts(&self) -> bool {
        !self.edit.carry.drafts.is_empty()
    }

    pub(in crate::editor::records) fn placement_drafts_for(&self, target: &PackageId) -> bool {
        self.edit
            .carry
            .drafts
            .iter()
            .any(|draft| &draft.target == target)
    }

    pub(in crate::editor::records) fn edited(&self, target: &PackageId) -> bool {
        self.draft(target).is_some_and(Draft::changed)
    }

    fn operation(&self, target: &PackageId) -> Option<&PlacementOperation> {
        self.operation_for(self.state.key.as_ref()?, target)
    }

    fn operation_for(&self, key: &PlacementKey, target: &PackageId) -> Option<&PlacementOperation> {
        match self.draft_for(key, target) {
            Some(draft) => draft.current.as_ref(),
            None => self.published(key, target),
        }
    }

    fn change(
        &mut self,
        target: &PackageId,
        change: Option<PlacementOperation>,
        source: Option<PackageId>,
    ) -> Result<(), String> {
        let key = self
            .state
            .key
            .clone()
            .ok_or("Select a placement key first.")?;
        let baseline = self.published(&key, target).cloned();
        let drafts = &mut self.edit.carry.drafts;
        let draft = match drafts
            .iter()
            .position(|draft| draft.key == key && &draft.target == target)
        {
            Some(index) => &mut drafts[index],
            None => {
                let index = drafts.len();
                drafts.push(Draft {
                    target: target.clone(),
                    key,
                    current: baseline.clone(),
                    baseline,
                    source: None,
                    undo: Vec::new(),
                    redo: Vec::new(),
                    blocked: false,
                });
                &mut drafts[index]
            }
        };
        if source.is_some() {
            draft.source = source;
        }
        draft.blocked = false;
        draft.set(change);
        Ok(())
    }

    pub(super) fn restore_edits(&mut self) {
        if !std::mem::take(&mut self.edit.carry.rebase) {
            return;
        }
        let mut drafts = std::mem::take(&mut self.edit.carry.drafts);
        for draft in &mut drafts {
            let baseline = self.published(&draft.key, &draft.target).cloned();
            let source = draft
                .source
                .as_ref()
                .and_then(|id| self.published(&draft.key, id));
            draft.rebase(baseline, source);
        }
        self.edit.carry.drafts = drafts;
        if self
            .edit
            .carry
            .view
            .as_ref()
            .is_some_and(|view| self.current_put(view).is_none())
        {
            self.leave_preview();
        }
        self.edit.status =
            Some("Placement reloaded. Review the retained draft before saving.".into());
    }

    fn current_put(&self, view: &View) -> Option<(&SpaceKey, &PlacementPut)> {
        let operation = self
            .operation_for(&view.key, &view.target)
            .or_else(|| self.published(&view.key, &view.source))?;
        match operation {
            PlacementOperation::Put { space, put } => Some((space, put)),
            PlacementOperation::Remove => None,
        }
    }

    pub(in crate::editor::records) fn editing_version(
        &self,
        active: Option<&PackageId>,
    ) -> Option<(&PackageId, &PackageId, &SpaceKey, &PlacementPut)> {
        let view = self.edit.carry.view.as_ref().filter(|view| {
            active == Some(&view.target) && self.state.key.as_ref() == Some(&view.key)
        })?;
        let (space, put) = self.current_put(view)?;
        Some((&view.target, &view.source, space, put))
    }

    pub(in crate::editor::records) fn preview(
        &self,
        active: Option<&PackageId>,
        world: &NativeWorld,
    ) -> Result<Option<Preview>, String> {
        let Some(view) = self
            .edit
            .carry
            .view
            .as_ref()
            .filter(|view| active == Some(&view.target))
        else {
            return Ok(None);
        };
        let Some((space, put)) = self.current_put(view) else {
            return Ok(None);
        };
        let room = world
            .space_id(space)
            .ok_or("The version's space is outside this world.")?;
        let base = mundus_cook::placement_projection::base_alias(world, put)
            .map_err(|error| error.to_string())?;
        let lookup = if self.state.key.as_ref() == Some(&view.key) {
            &self.lookup
        } else {
            &self.edit.preview_lookup
        };
        let exclusion = match lookup {
            Some(Lookup::Complete(Ok(reply))) => match &reply.outcome {
                KeyedPlacementLookupOutcome::Found {
                    room,
                    placement,
                    page,
                    ..
                } => Some(PlacementExclusion {
                    space: room.clone(),
                    page: *page,
                    id: Arc::from(placement.id.as_str()),
                }),
                _ => None,
            },
            _ => return Ok(None),
        };
        Ok(Some(Preview {
            key: view.key.clone(),
            target: view.target.clone(),
            source: view.source.clone(),
            room: room.to_owned(),
            space: space.clone(),
            exclusion,
            record: Placement {
                id: format!(
                    "placement-preview-{}-{:08x}",
                    view.key.origin().as_str().replace('.', "_"),
                    view.key.local().get()
                ),
                base,
                pose: self
                    .edit
                    .drag
                    .as_ref()
                    .map_or(put.pose, |drag| drag.current),
                marker: put.marker,
                origin: put.origin.clone(),
            },
        }))
    }

    pub(in crate::editor::records) fn preview_bounds(
        &self,
        active: Option<&PackageId>,
        world: &NativeWorld,
        room: &str,
    ) -> Option<mundus_world::Bounds> {
        let preview = self.preview(active, world).ok()??;
        (preview.room == room)
            .then(|| bounds(world, room, &preview.record).ok())
            .flatten()
    }

    pub(super) fn lookup_for_selection(&mut self, next: Option<&PlacementKey>) -> Option<Lookup> {
        let Some(view) = &self.edit.carry.view else {
            return next.map(|_| Lookup::Requested);
        };
        let was_preview = self.state.key.as_ref() == Some(&view.key);
        let will_be_preview = next == Some(&view.key);
        if was_preview {
            if will_be_preview {
                return self.lookup.take().or(Some(Lookup::Requested));
            }
            self.edit.cancel_drag();
            self.edit.number_pose = None;
            self.edit.preview_lookup = self.lookup.take();
        }
        if will_be_preview {
            self.edit.preview_lookup.take().or(Some(Lookup::Requested))
        } else {
            next.map(|_| Lookup::Requested)
        }
    }

    pub(super) fn poll_preview_lookup(
        &mut self,
        stream: &Stream,
        memory: &Memory,
        snapshot: &Snapshot,
    ) {
        if let Some(view) = &self.edit.carry.view
            && self.state.key.as_ref() != Some(&view.key)
        {
            poll_lookup(
                &view.key,
                self.edit.preview_lookup.get_or_insert(Lookup::Requested),
                stream,
                memory,
                snapshot,
            );
        }
    }

    pub(super) fn show_preview_navigation(
        &self,
        ui: &mut egui::Ui,
        active: Option<&PackageId>,
        world: &NativeWorld,
        snapshot: &Snapshot,
        mut widgets: Option<&mut Widgets>,
    ) -> Option<Action> {
        let view = self
            .edit
            .carry
            .view
            .as_ref()
            .filter(|view| active == Some(&view.target))?;
        let other_selected = self.state.key.as_ref() != Some(&view.key);
        let entry = self.history.entry(&view.key);
        if other_selected {
            let name =
                super::placement_name(snapshot, entry, self.current_put(view).map(|(_, put)| put));
            ui.strong(format!("Editing scene · {}", name.unwrap_or("Placement")));
        }
        let profile_space = view.previous.space.replace(['-', '_'], " ");
        let winner = entry.and_then(|entry| entry.versions.last());
        let provider = winner.and_then(|winner| match &winner.operation {
            PlacementOperation::Put { space, .. }
                if world.space_id(space) == Some(view.previous.space.as_str()) =>
            {
                Some(winner.provider.as_str())
            }
            _ => None,
        });
        let profile = ui.add_enabled(
            !self.editing_placement(),
            egui::Button::new("Return to profile view"),
        );
        let profile = profile.on_hover_text(match provider {
            Some(provider) => format!("Restore the camera in {profile_space} and show the profile version from {provider}."),
            None => format!("Restore the profile scene and camera in {profile_space}."),
        });
        if let Some(widgets) = &mut widgets {
            widgets.note(Widget::ReturnProfile, &profile, ui.clip_rect());
        }
        let select = other_selected && ui.button("Select edited placement").clicked();
        ui.separator();
        if profile.clicked() {
            Some(Action::Edit(Command::Profile))
        } else if select {
            Some(Action::Select(view.key.clone()))
        } else {
            None
        }
    }

    pub(super) fn leave_preview(&mut self) {
        self.edit.preview_lookup = None;
        self.edit.cancel_drag();
        self.edit.number_pose = None;
        if let Some(view) = self.edit.carry.view.take() {
            self.edit.exit = Some(view.previous);
        }
    }

    pub(in crate::editor::records) fn restore_navigation(&mut self, pilot: &mut Pilot) {
        if let Some(previous) = self.edit.exit.take() {
            previous.restore(pilot);
        }
    }

    pub(in crate::editor) fn editing_placement(&self) -> bool {
        self.edit.save.is_some()
    }

    pub(in crate::editor) fn moving_placement(&self) -> bool {
        self.edit.drag.is_some()
    }

    pub(in crate::editor) fn viewing_placement_edit(&self, active: Option<&PackageId>) -> bool {
        self.edit.carry.view.as_ref().is_some_and(|view| {
            active == Some(&view.target) && self.state.key.as_ref() == Some(&view.key)
        })
    }

    pub(in crate::editor::records) fn edit_command(
        &mut self,
        command: Command,
        target: &PackageId,
        writer: Option<Arc<ModTarget>>,
        pilot: &mut Pilot,
        index: &SceneIndex,
        budget: u64,
    ) -> Result<(), String> {
        if self.edit.save.is_some() {
            return Err("Placement save in progress.".into());
        }
        if matches!(command, Command::Profile) {
            self.leave_preview();
            self.restore_navigation(pilot);
            return Ok(());
        }
        let key = self.state.key.clone().ok_or("Select a placement first.")?;
        match command {
            Command::Open(source) => {
                if self.operation(target).is_some() && &source != target {
                    return Err("The active mod already has an operation for this key.".into());
                }
                let view =
                    View {
                        target: target.clone(),
                        key,
                        source,
                        previous: self.edit.carry.view.as_ref().map_or_else(
                            || Navigation::capture(pilot),
                            |view| view.previous.clone(),
                        ),
                    };
                let (space, put) = self
                    .current_put(&view)
                    .ok_or("The selected operation has no pose.")?;
                let room = index
                    .0
                    .space_id(space)
                    .ok_or("The version's space is outside this world.")?;
                let base = mundus_cook::placement_projection::base_alias(&index.0, put)
                    .map_err(|error| error.to_string())?;
                let record = Placement {
                    id: "placement-preview".into(),
                    base,
                    pose: put.pose,
                    marker: put.marker,
                    origin: put.origin.clone(),
                };
                let (center, radius) = bounds(&index.0, room, &record)
                    .map(|bounds| {
                        let lo = Vec3::from_array(bounds.min);
                        let hi = Vec3::from_array(bounds.max);
                        ((lo + hi) * 0.5, lo.distance(hi) * 0.5)
                    })
                    .unwrap_or((Vec3::from_array(put.pose.translation), 1.));
                let room_bounds = index.space(room).expect("accepted space").bounds;
                let lo = Vec3::from_array(room_bounds.min) + Vec3::splat(0.1);
                let hi = Vec3::from_array(room_bounds.max) - Vec3::splat(0.1);
                let camera =
                    center + Vec3::new(0.0, 0.33, 1.0).normalize() * (radius * 4.2).max(1.0);
                let camera = if lo.cmple(hi).all() {
                    camera.clamp(lo, hi)
                } else {
                    camera
                };
                pilot.space = room.to_owned();
                pilot.pose = pose(Transform::from_translation(camera).looking_at(center, Vec3::Y));
                self.state.compare = false;
                self.edit.cancel_drag();
                self.edit.number_pose = None;
                self.edit.preview_lookup = None;
                self.edit.carry.view = Some(view);
            }
            Command::Profile => unreachable!("profile command handled before selection"),
            Command::ApplyPose(pose) => {
                if !pose.is_valid() {
                    return Err(
                        "Enter a finite translation and a unit quaternion in XYZW order.".into(),
                    );
                }
                let view = self
                    .edit
                    .carry
                    .view
                    .as_ref()
                    .filter(|view| &view.target == target && view.key == key)
                    .ok_or("Show a placement version before editing its pose.")?;
                let (space, put) = self
                    .current_put(view)
                    .ok_or("The selected operation has no pose.")?;
                if pose == put.pose {
                    return Ok(());
                }
                self.change(
                    target,
                    Some(PlacementOperation::Put {
                        space: space.clone(),
                        put: PlacementPut {
                            pose,
                            ..put.clone()
                        },
                    }),
                    Some(view.source.clone()),
                )?;
                self.edit.number_pose = None;
            }
            Command::Remove | Command::Drop => {
                if key.origin() == target {
                    return Err("The owning package must keep its origin Put.".into());
                }
                if self.entry().is_none() {
                    return Err("This key has no Placement origin declaration.".into());
                }
                let change =
                    matches!(command, Command::Remove).then_some(PlacementOperation::Remove);
                if change.is_none() && self.operation(target).is_none() {
                    return Err("The active mod has no operation to drop.".into());
                }
                self.change(target, change, None)?;
                if self.viewing_placement_edit(Some(target)) {
                    self.leave_preview();
                    self.restore_navigation(pilot);
                }
            }
            Command::Undo | Command::Redo => {
                self.edit.cancel_drag();
                self.edit.number_pose = None;
                if let Some(draft) = self
                    .edit
                    .carry
                    .drafts
                    .iter_mut()
                    .find(|draft| draft.key == key && &draft.target == target)
                {
                    if matches!(command, Command::Undo) {
                        draft.undo();
                        debug!(%key, %target, operation = ?draft.current, "placement draft undone");
                    } else {
                        draft.redo();
                    }
                }
                if self.viewing_placement_edit(Some(target))
                    && self.operation(target) == Some(&PlacementOperation::Remove)
                {
                    self.leave_preview();
                    self.restore_navigation(pilot);
                }
            }
            Command::Save => {
                let writer = writer.ok_or("Choose a writable active mod.")?;
                let draft = self
                    .draft(target)
                    .filter(|draft| draft.changed())
                    .ok_or("There is no placement edit to save.")?;
                if draft.blocked {
                    return Err("The authored Put changed to an operation without a pose. Undo the retained edit, then review the current history.".into());
                }
                let change = draft.current.clone();
                let world = index.0.clone();
                self.edit.status = Some("Saving Placement…".into());
                let saved_key = key.clone();
                let task = IoTaskPool::get().spawn(async move {
                    writer
                        .save_placement(&key, change.as_ref(), budget, |_, row| {
                            if let Some(put) = &row.put
                                && world.space_id(&row.space).is_some()
                            {
                                let base =
                                    mundus_cook::placement_projection::base_alias(&world, put)
                                        .map_err(std::io::Error::other)?;
                                let placement = Placement {
                                    id: key.to_string(),
                                    base,
                                    pose: put.pose,
                                    marker: put.marker,
                                    origin: put.origin.clone(),
                                };
                                let room = world.space_id(&row.space).expect("checked space");
                                bounds(&world, room, &placement).map_err(std::io::Error::other)?;
                            }
                            Ok(())
                        })
                        .map_err(|error| error.to_string())
                });
                self.edit.save = Some(Saving {
                    key: saved_key,
                    target: target.clone(),
                    task,
                });
            }
            Command::Reload => {
                self.edit.cancel_drag();
                self.edit.carry.rebase = true;
                self.edit.refresh = true;
            }
        }
        Ok(())
    }

    pub(in crate::editor) fn poll_placement_save(&mut self) {
        let Some(result) = self
            .edit
            .save
            .as_mut()
            .and_then(|save| block_on(poll_once(&mut save.task)))
        else {
            return;
        };
        let saving = self.edit.save.take().expect("completed placement save");
        match result {
            Ok(receipt) => {
                if let Ok(json) = serde_json::to_string(&receipt) {
                    println!("PLACEMENT_SAVE_RECEIPT {json}");
                }
                if let Some(draft) = self
                    .edit
                    .carry
                    .drafts
                    .iter_mut()
                    .find(|draft| draft.target == saving.target && draft.key == saving.key)
                {
                    draft.baseline.clone_from(&draft.current);
                    if let Some(view) = self.edit.carry.view.as_mut()
                        && view.target == saving.target
                        && view.key == saving.key
                        && matches!(draft.current, Some(PlacementOperation::Put { .. }))
                    {
                        view.source.clone_from(&view.target);
                    }
                }
                self.edit.status =
                    Some("Placement saved. Reopening its accepted projection…".into());
                self.edit.refresh = true;
            }
            Err(error) => {
                self.edit.status = Some(format!("Placement save failed · {error}"));
            }
        }
    }

    pub(super) fn show_edit_controls(
        &mut self,
        ui: &mut egui::Ui,
        target: &PackageId,
        world: &NativeWorld,
        mut widgets: Option<&mut crate::editor::mod_target::proof::Widgets>,
    ) -> Option<Command> {
        let entry = self.entry()?;
        let mut command = None;
        let operation = self.operation(target);
        let can_remove = operation != Some(&PlacementOperation::Remove);
        let can_drop = operation.is_some();
        let busy = self.editing_placement();
        if let Some(view) = self
            .edit
            .carry
            .view
            .as_ref()
            .filter(|_| self.viewing_placement_edit(Some(target)))
        {
            if let Some((_, put)) = self.current_put(view) {
                let pose = put.pose;
                ui.label("Drag the gizmo in the viewport to move this version.");
                ui.collapsing("Edit exact pose", |ui| {
                    let value = self.edit.number_pose.get_or_insert(pose);
                    ui.label("Position (m)");
                    ui.horizontal_wrapped(|ui| {
                        for (axis, coordinate) in
                            ["X ", "Y ", "Z "].into_iter().zip(&mut value.translation)
                        {
                            ui.add(egui::DragValue::new(coordinate).speed(0.05).prefix(axis));
                        }
                    });
                    ui.label("Rotation (quaternion)");
                    ui.horizontal_wrapped(|ui| {
                        for (axis, coordinate) in ["X ", "Y ", "Z ", "W "]
                            .into_iter()
                            .zip(&mut value.rotation)
                        {
                            ui.add(
                                egui::DragValue::new(coordinate)
                                    .speed(0.005)
                                    .max_decimals(8)
                                    .prefix(axis),
                            );
                        }
                    });
                    if ui
                        .add_enabled(!busy && pose != *value, egui::Button::new("Apply pose"))
                        .clicked()
                    {
                        command = Some(Command::ApplyPose(*value));
                    }
                });
            }
        } else {
            match operation {
                Some(PlacementOperation::Put { space, .. }) if world.space_id(space).is_some() => {
                    let open = ui.add_enabled(
                        !busy,
                        egui::Button::new(format!("Edit version in {}", space_label(world, space)))
                            .fill(ui.visuals().selection.bg_fill),
                    );
                    if let Some(widgets) = &mut widgets {
                        widgets.note(Widget::OpenPlacement, &open, ui.clip_rect());
                    }
                    if open.clicked() {
                        command = Some(Command::Open(target.clone()));
                    }
                }
                Some(PlacementOperation::Put { .. }) => {
                    ui.label("This version belongs to a space outside this world.");
                }
                Some(PlacementOperation::Remove) => {
                    ui.label("The active mod removes this placement. Drop its override to use an earlier version.");
                }
                None => {
                    ui.add_enabled_ui(!busy, |ui| {
                        ui.menu_button("Create override from…", |ui| {
                            for version in &entry.versions {
                                if let PlacementOperation::Put { space, .. } = &version.operation
                                    && world.space_id(space).is_some()
                                {
                                    let label = format!(
                                        "{} · {}",
                                        version.provider,
                                        space_label(world, space)
                                    );
                                    if ui.button(label).clicked() {
                                        command = Some(Command::Open(version.provider.clone()));
                                        ui.close();
                                    }
                                }
                            }
                        });
                    });
                    if !entry.versions.iter().any(|version| {
                        matches!(&version.operation, PlacementOperation::Put { space, .. } if world.space_id(space).is_some())
                    }) {
                        ui.label("There is no source version in this world.");
                    }
                }
            }
        }
        let draft = self.draft(target);
        if let Some(draft) = draft {
            let can_undo = draft.blocked || !draft.undo.is_empty();
            let can_redo = !draft.blocked && !draft.redo.is_empty();
            let dirty = draft.changed();
            if dirty {
                ui.label("Unsaved placement draft");
            }
            if can_undo || can_redo || dirty {
                ui.horizontal_wrapped(|ui| {
                    if can_undo {
                        let undo = ui.add_enabled(!busy, egui::Button::new("Undo"));
                        if let Some(widgets) = &mut widgets {
                            widgets.note(Widget::UndoPlacement, &undo, ui.clip_rect());
                        }
                        if undo.clicked() {
                            command = Some(Command::Undo);
                        }
                    }
                    if can_redo {
                        let redo = ui.add_enabled(!busy, egui::Button::new("Redo"));
                        if let Some(widgets) = &mut widgets {
                            widgets.note(Widget::RedoPlacement, &redo, ui.clip_rect());
                        }
                        if redo.clicked() {
                            command = Some(Command::Redo);
                        }
                    }
                    if dirty
                        && !draft.blocked
                        && ui
                            .add_enabled(!busy, egui::Button::new("Save placement"))
                            .clicked()
                    {
                        command = Some(Command::Save);
                    }
                });
            }
            if draft.blocked {
                ui.label("The reloaded operation has no source pose. Undo the retained edit to review it.");
            }
        }
        if let Some(status) = &self.edit.status {
            ui.label(status);
        }

        let owns_placement = self
            .state
            .key
            .as_ref()
            .is_some_and(|key| key.origin() == target);
        ui.collapsing("Placement actions", |ui| {
            if owns_placement {
                ui.label("The owning package must keep the original placement.");
            } else {
                if can_remove {
                    ui.label(format!("Remove adds an operation to {target} that hides this placement when it wins."));
                    if ui.add_enabled(!busy, egui::Button::new("Draft removal")).clicked() {
                        command = Some(Command::Remove);
                    }
                }
                if can_drop {
                    ui.label(format!("Drop override clears {target}’s operation so other versions can take effect."));
                    if ui.add_enabled(!busy, egui::Button::new("Draft drop override")).clicked() {
                        command = Some(Command::Drop);
                    }
                }
            }
            if ui.add_enabled(!busy, egui::Button::new("Reload from disk, keep drafts")).clicked() {
                command = Some(Command::Reload);
            }
        });
        command
    }
}

impl Edit {
    pub(super) fn cancel_drag(&mut self) {
        self.drag = None;
    }
}

fn bounds(
    world: &NativeWorld,
    room: &str,
    placement: &Placement,
) -> Result<mundus_world::Bounds, mundus_world::WorldError> {
    placement.bounds_in_space(
        world.space(room).expect("accepted space"),
        |key| world.base_slot(key).map(|slot| &world.render_bases()[slot]),
        |key| world.mesh_slot(key).map(|slot| &world.meshes()[slot]),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    use mundus_cook::placement_input::PlacementHistory;
    use mundus_world::KeyedPlacementLookup;

    #[test]
    fn changing_inspection_keeps_the_preview_draft_and_its_completed_lookup() {
        let target: PackageId = "acceptance.placement-a".parse().unwrap();
        let key: PlacementKey = "mundus.base:0x4".parse().unwrap();
        let other: PlacementKey = "mundus.base:0x8".parse().unwrap();
        let mut pilot = Pilot {
            space: "observatory".into(),
            pose: pose(Transform::from_xyz(3., 2., 1.)),
            open: false,
            crossings: 0,
            blocked: 0,
        };
        let previous = Navigation::capture(&pilot);
        let mut browser = Browser::new(PlacementHistory::default(), None);
        browser.select(key.clone());
        browser.edit.carry.view = Some(View {
            target: target.clone(),
            key: key.clone(),
            source: target.clone(),
            previous: previous.clone(),
        });
        let preview_eye = pose(Transform::from_xyz(-1.6, 2., 8.));
        pilot.space = "courtyard".into();
        pilot.pose = preview_eye;
        pilot.open = true;
        let edited_pose = pose(Transform::from_xyz(-1., 0.65, 7.7));
        browser
            .change(
                &target,
                Some(PlacementOperation::Put {
                    space: "mundus.base:0xa1".parse().unwrap(),
                    put: PlacementPut {
                        definition: "mundus.base:0x11".parse().unwrap(),
                        pose: edited_pose,
                        marker: None,
                        base_alias: None,
                        origin: None,
                    },
                }),
                Some(target.clone()),
            )
            .unwrap();
        browser.lookup = Some(Lookup::Complete(Ok(KeyedPlacementLookup::missing())));

        browser.select(other);
        assert!(matches!(browser.lookup, Some(Lookup::Requested)));
        assert!(matches!(
            browser.edit.preview_lookup,
            Some(Lookup::Complete(Ok(_)))
        ));
        assert!(!browser.viewing_placement_edit(Some(&target)));

        browser.select_local();
        browser.restore_navigation(&mut pilot);
        assert_eq!(pilot.space, "courtyard");
        assert_eq!(pilot.pose, preview_eye);
        assert!(pilot.open);
        assert!(browser.lookup.is_none());
        let view = browser.edit.carry.view.as_ref().unwrap();
        assert_eq!(browser.current_put(view).unwrap().1.pose, edited_pose);

        browser.select(key.clone());
        assert!(browser.viewing_placement_edit(Some(&target)));
        assert!(matches!(browser.lookup, Some(Lookup::Complete(Ok(_)))));
        assert!(browser.edit.preview_lookup.is_none());
        browser.select_local();

        let carried =
            serde_json::from_slice(&serde_json::to_vec(&browser.carry()).unwrap()).unwrap();
        let mut reopened = Browser::new(PlacementHistory::default(), Some(carried));
        let view = reopened.edit.carry.view.as_ref().unwrap();
        assert_eq!(reopened.current_put(view).unwrap().1.pose, edited_pose);
        reopened.leave_preview();
        reopened.restore_navigation(&mut pilot);
        assert_eq!(pilot.space, previous.space);
        assert_eq!(pilot.pose, previous.pose);
        assert_eq!(pilot.open, previous.open);
        assert!(reopened.edit.carry.view.is_none());
        assert!(reopened.draft_for(&key, &target).unwrap().changed());
    }
}
