use std::sync::Arc;

use bevy_egui::egui;
use mundus_cook::placement_input::{
    PlacementHistory, PlacementHistoryEntry, PlacementOperation, PlacementVersion,
};
use mundus_records::{PackageId, PlacementKey, RecordKey, Snapshot, SpaceKey};
use mundus_world::{KeyedPlacementLookup, KeyedPlacementLookupOutcome, NativeWorld};
use serde::{Deserialize, Serialize};

mod edit;
pub(in crate::editor) use edit::Command as EditCommand;
pub(in crate::editor) use edit::pointer::{Event as PointerEvent, Viewport as PointerViewport};

use crate::{
    editor::mod_target::proof::{Widget, Widgets},
    memory::Memory,
    stream::{
        Stream,
        placement_lookup::{KeyedPlacementLookupTicket, PlacementLookupError},
    },
};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct Carry {
    key: Option<PlacementKey>,
    pub(super) affected_only: bool,
    compare: bool,
    #[serde(default)]
    edit: edit::Carry,
}

impl Carry {
    pub(in crate::editor) fn close_view(&mut self) -> Option<(String, mundus_world::Pose, bool)> {
        self.edit.close_view()
    }
}

pub(super) struct Browser {
    history: Arc<PlacementHistory>,
    state: Carry,
    input: String,
    selection_message: Option<String>,
    lookup: Option<Lookup>,
    revision: u64,
    pub(super) edit: edit::Edit,
}

enum Lookup {
    Requested,
    Pending(KeyedPlacementLookupTicket),
    Complete(Result<KeyedPlacementLookup, PlacementLookupError>),
}

pub(super) enum Action {
    Search(String),
    Select(PlacementKey),
    Compare,
    OpenBase(RecordKey),
    ChooseTarget,
    Edit(EditCommand),
}

impl Browser {
    pub(super) fn new(history: PlacementHistory, carry: Option<Carry>) -> Self {
        let mut state = carry.unwrap_or_default();
        let edits = std::mem::take(&mut state.edit);
        let mut browser = Self {
            input: state
                .key
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
            lookup: state.key.as_ref().map(|_| Lookup::Requested),
            history: Arc::new(history),
            state,
            selection_message: None,
            revision: 0,
            edit: edit::Edit::default(),
        };
        browser.edit.carry = edits;
        browser.restore_edits();
        browser
    }

    pub(super) fn history(&self) -> &Arc<PlacementHistory> {
        &self.history
    }

    pub(super) fn key(&self) -> Option<&PlacementKey> {
        self.state.key.as_ref()
    }

    pub(super) fn carry(&self) -> Carry {
        let mut state = self.state.clone();
        state.edit = self.edit.carry.clone();
        state
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn has_selection(&self) -> bool {
        self.state.key.is_some()
    }

    pub(super) fn outline_lookup_pending(&self) -> bool {
        matches!(self.lookup, Some(Lookup::Requested | Lookup::Pending(_)))
    }

    pub(super) fn outline_placement(
        &self,
        space: &str,
    ) -> Option<crate::stream::OutlinePlacement<'_>> {
        let Some(Lookup::Complete(Ok(lookup))) = &self.lookup else {
            return None;
        };
        match &lookup.outcome {
            KeyedPlacementLookupOutcome::Found {
                room,
                placement,
                page,
                ..
            } if room == space => Some(crate::stream::OutlinePlacement::Published {
                id: &placement.id,
                page: Some(*page),
            }),
            _ => None,
        }
    }

    pub(super) fn select(&mut self, key: PlacementKey) {
        self.lookup = self.lookup_for_selection(Some(&key));
        self.revision = self.revision.wrapping_add(1);
        self.input = key.to_string();
        self.state.key = Some(key);
        self.selection_message = None;
    }

    pub(super) fn select_local(&mut self) {
        self.lookup = self.lookup_for_selection(None);
        self.revision = self.revision.wrapping_add(1);
        self.state.key = None;
        self.state.compare = false;
        self.input.clear();
        self.selection_message = Some("The selected object has no PlacementKey.".into());
    }

    pub(super) fn poll(&mut self, stream: &Stream, memory: &Memory, snapshot: &Snapshot) {
        if let (Some(key), Some(lookup)) = (&self.state.key, &mut self.lookup) {
            poll_lookup(key, lookup, stream, memory, snapshot);
        }
        self.poll_preview_lookup(stream, memory, snapshot);
    }

    fn entry(&self) -> Option<&PlacementHistoryEntry> {
        self.history.entry(self.state.key.as_ref()?)
    }

    fn visible_keys(&self, active: Option<&PackageId>) -> &[PlacementKey] {
        match (self.state.affected_only, active) {
            (true, Some(active)) => self.history.affected(active),
            _ => self.history.keys(),
        }
    }

    pub(super) fn dispatch(&mut self, action: Action) -> Option<RecordKey> {
        match action {
            Action::Search(query) => match query.trim().parse::<PlacementKey>() {
                Ok(key) => self.select(key),
                Err(_) => {
                    self.revision = self.revision.wrapping_add(1);
                    self.selection_message =
                        Some("Enter a PlacementKey, for example mundus.base:0x4".into());
                }
            },
            Action::Select(key) => self.select(key),
            Action::Compare => self.state.compare = true,
            Action::Edit(_) | Action::ChooseTarget => {
                unreachable!("Uses the installed Editor context")
            }
            Action::OpenBase(definition) => {
                self.state.compare = false;
                return Some(definition);
            }
        }
        None
    }

    pub(super) fn observation(
        &self,
        key: &PlacementKey,
        active: Option<&PackageId>,
    ) -> Option<serde_json::Value> {
        if self.state.key.as_ref() != Some(key) {
            return None;
        }
        let Some(Lookup::Complete(outcome)) = &self.lookup else {
            return None;
        };
        let result = match outcome {
            Ok(reply) => crate::stream::placement_lookup::keyed_reply_record(reply),
            Err(error) => crate::stream::placement_lookup::error_record(error),
        };
        let entry = self.entry();
        let versions = entry.map_or(&[][..], |entry| entry.versions.as_slice());
        let active_version = active.and_then(|id| versions.iter().find(|row| &row.provider == id));
        Some(serde_json::json!({
            "key": key,
            "owner": key.origin(),
            "active": active,
            "active_operation": operation_label(active_version),
            "placement_dirty": active.is_some_and(|active| self.edited(active)),
            "winner": versions.last().map(|version| &version.provider),
            "entry": entry,
            "order": self.history.order(),
            "comparison": self.state.compare,
            "result": result,
        }))
    }

    pub(super) fn listed(&self, active: Option<&PackageId>, key: &PlacementKey) -> bool {
        self.visible_keys(active).binary_search(key).is_ok()
    }

    pub(super) fn close_comparison(&mut self) {
        self.state.compare = false;
    }

    pub(super) fn scene_put(
        &self,
        active: Option<&PackageId>,
    ) -> Option<(&SpaceKey, &mundus_cook::placement_input::PlacementPut)> {
        if let Some((_, _, space, put)) = self.editing_version(active) {
            return Some((space, put));
        }
        match &self.entry()?.versions.last()?.operation {
            PlacementOperation::Put { space, put } => Some((space, put)),
            PlacementOperation::Remove => None,
        }
    }

    pub(super) fn inspector(
        &mut self,
        ui: &mut egui::Ui,
        active: Option<&PackageId>,
        world: &NativeWorld,
        snapshot: &Snapshot,
        mut widgets: Option<&mut Widgets>,
    ) -> Option<Action> {
        let mut action;
        if let Some(key) = self.state.key.clone() {
            let entry = self.entry();
            let versions = entry.map_or(&[][..], |entry| entry.versions.as_slice());
            let winner = versions.last();
            let editing = self.editing_version(active);
            let scene_put = self.scene_put(active);
            let named_put = scene_put.map(|(_, put)| put).or_else(|| {
                versions
                    .iter()
                    .rev()
                    .find_map(|version| match &version.operation {
                        PlacementOperation::Put { put, .. } => Some(put),
                        PlacementOperation::Remove => None,
                    })
            });

            ui.heading(placement_name(snapshot, entry, named_put).unwrap_or("Placement"));
            if let Some((target, source, space, _)) = editing {
                ui.strong(format!("Editing scene · {}", space_label(world, space)));
                ui.label(format!("Version · {target}"));
                if target != source {
                    ui.label(format!("Based on · {source}"));
                }
            } else if let Some(winner) = winner {
                ui.strong(match &winner.operation {
                    PlacementOperation::Put { space, .. } => {
                        format!("Profile scene · {}", space_label(world, space))
                    }
                    PlacementOperation::Remove => "Removed from profile scene".into(),
                });
                ui.label(format!("Version · {}", winner.provider));
            }
            if scene_put.is_none_or(|(space, _)| world.space_id(space).is_none()) {
                ui.label(self.lookup_label());
            }

            action =
                self.show_preview_navigation(ui, active, world, snapshot, widgets.as_deref_mut());
            ui.add_space(6.);
            if let Some(active) = active {
                ui.label(format!("Active mod · {active}"));
                if let Some(edit) =
                    self.show_edit_controls(ui, active, world, widgets.as_deref_mut())
                {
                    action = Some(Action::Edit(edit));
                }
            } else {
                ui.label("A writable active mod is needed to edit this placement.");
                if ui.button("Choose active mod…").clicked() {
                    action = Some(Action::ChooseTarget);
                }
            }

            let entry = self.entry();
            let versions = entry.map_or(&[][..], |entry| entry.versions.as_slice());
            let scene_put = self.scene_put(active);
            ui.separator();
            if let Some((_, put)) = scene_put {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Base object");
                    let name = record_name(snapshot, &put.definition).or(put.base_alias.as_deref());
                    if ui
                        .link(name.unwrap_or("Open definition"))
                        .on_hover_text(put.definition.to_string())
                        .clicked()
                    {
                        action = Some(Action::OpenBase(put.definition.clone()));
                    }
                });
            }
            if !versions.is_empty() {
                let compare = ui.button(format!("Compare versions ({})", versions.len()));
                if let Some(widgets) = &mut widgets {
                    widgets.note(Widget::ComparePlacement, &compare, ui.clip_rect());
                }
                if compare.clicked() {
                    action = Some(Action::Compare);
                }
            }
            ui.collapsing("Placement identity and source", |ui| {
                super::super::copy_key(ui, "Placement", &key);
                if let Some((space, put)) = scene_put {
                    super::super::copy_key(ui, "Space", space);
                    super::super::copy_key(ui, "Base object", &put.definition);
                    if let Some(origin) = &put.origin {
                        ui.label(format!("Authored origin · {origin}"));
                    }
                }
                if let Some(source) = entry.and_then(|entry| entry.source.as_ref()) {
                    ui.label(format!(
                        "Source row · {} / {}",
                        space_label(world, &source.space),
                        source.id
                    ));
                    super::super::copy_key(ui, "Source space", &source.space);
                }
                ui.label(format!("Key owner · {}", key.origin()));
                if !versions.is_empty() && ui.link("Open complete package history").clicked() {
                    action = Some(Action::Compare);
                }
            });
            ui.separator();
        } else {
            action =
                self.show_preview_navigation(ui, active, world, snapshot, widgets.as_deref_mut());
            if self.selection_message.is_none() {
                ui.heading("Select a placement");
                ui.label("Click an object in the viewport. Press F to frame your selection.");
                ui.label("Right-drag to look around. Hover the viewport and use WASD to move.");
                ui.separator();
            }
        }
        let search = ui.collapsing("Find by placement key", |ui| {
            ui.horizontal(|ui| {
                let input =
                    ui.add(egui::TextEdit::singleline(&mut self.input).hint_text("PlacementKey"));
                if ui.button("Find").clicked()
                    || (input.lost_focus()
                        && ui.input(|events| events.key_pressed(egui::Key::Enter)))
                {
                    action = Some(Action::Search(self.input.clone()));
                }
            });
        });
        if let Some(widgets) = &mut widgets {
            widgets.note_named(
                "world",
                "find_placement",
                &search.header_response,
                ui.clip_rect(),
            );
        }
        if let Some(message) = &self.selection_message {
            ui.label(message);
        }

        let browse = ui.collapsing("Browse placements", |ui| {
            let filter = ui.add_enabled(
                active.is_some(),
                egui::Checkbox::new(&mut self.state.affected_only, "Affected by active mod"),
            );
            if let Some(widgets) = &mut widgets {
                widgets.note(Widget::AffectedPlacements, &filter, ui.clip_rect());
            }
            let keys = self.visible_keys(active);
            if keys.is_empty() {
                ui.label("No placements");
            }
            egui::ScrollArea::vertical()
                .id_salt(("placement list", active, self.state.affected_only))
                .max_height(136.)
                .show_rows(ui, 20., keys.len(), |ui, range| {
                    for index in range {
                        let key = &keys[index];
                        let row = ui.selectable_label(
                            self.state.key.as_ref() == Some(key),
                            key.to_string(),
                        );
                        if let Some(widgets) = &mut widgets
                            && index == 0
                        {
                            widgets.note(Widget::FirstPlacement, &row, ui.clip_rect());
                        }
                        if row.clicked() {
                            action = Some(Action::Select(key.clone()));
                        }
                    }
                });
        });
        if let Some(widgets) = &mut widgets {
            widgets.note(
                Widget::BrowsePlacements,
                &browse.header_response,
                ui.clip_rect(),
            );
        }

        action
    }

    fn lookup_label(&self) -> String {
        match &self.lookup {
            Some(Lookup::Complete(Ok(reply))) => match &reply.outcome {
                KeyedPlacementLookupOutcome::Found { room, provider, .. } => {
                    format!("Found in {room} · {provider}")
                }
                KeyedPlacementLookupOutcome::Removed { provider } => {
                    format!("Removed · {provider}")
                }
                KeyedPlacementLookupOutcome::Missing => "Missing".into(),
            },
            Some(Lookup::Complete(Err(PlacementLookupError::WrongType { schema }))) => {
                format!("Expected PlacementKey. This is a RecordKey ({schema}).")
            }
            Some(Lookup::Complete(Err(error))) => format!("Lookup unavailable · {error:?}"),
            _ => "Looking up placement…".into(),
        }
    }
}
fn operation_label(version: Option<&PlacementVersion>) -> &'static str {
    match version.map(|row| &row.operation) {
        Some(PlacementOperation::Put { .. }) => "Put",
        Some(PlacementOperation::Remove) => "Remove",
        None => "No operation",
    }
}

fn record_name<'a>(snapshot: &'a Snapshot, key: &RecordKey) -> Option<&'a str> {
    match snapshot.outcome(key) {
        mundus_records::Lookup::Found(record) => record.editor_id.as_deref(),
        _ => None,
    }
}

fn placement_name<'a>(
    snapshot: &'a Snapshot,
    entry: Option<&'a PlacementHistoryEntry>,
    put: Option<&'a mundus_cook::placement_input::PlacementPut>,
) -> Option<&'a str> {
    put.and_then(|put| record_name(snapshot, &put.definition))
        .or_else(|| entry?.source.as_ref().map(|source| source.id.as_str()))
        .or_else(|| put?.base_alias.as_deref())
}

fn poll_lookup(
    key: &PlacementKey,
    lookup: &mut Lookup,
    stream: &Stream,
    memory: &Memory,
    snapshot: &Snapshot,
) {
    match lookup {
        Lookup::Requested => {
            *lookup = match stream.request_placement_key_lookup(
                memory,
                key,
                stream.placement_page_read_bytes,
                Some(snapshot),
            ) {
                Ok(ticket) => Lookup::Pending(ticket),
                Err(PlacementLookupError::JobsFull) => return,
                Err(error) => Lookup::Complete(Err(error)),
            };
        }
        Lookup::Pending(ticket) => {
            if let Some(result) = ticket.poll(stream) {
                *lookup = Lookup::Complete(result);
            }
        }
        Lookup::Complete(_) => {}
    }
}

fn space_label(world: &NativeWorld, key: &SpaceKey) -> String {
    world
        .space_id(key)
        .map_or_else(|| key.to_string(), |room| room.replace(['-', '_'], " "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::records::Workspace;
    use mundus_records::storage::RecordStore;
    use mundus_vfs::{Mount, Vfs};
    use std::{path::Path, sync::Arc};

    #[test]
    fn local_hit_clears_the_registered_selection_and_keeps_material_address() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/portal-lab");
        let assets = Arc::new(Vfs::new(vec![Mount::loose(&source).unwrap()]));
        let store =
            RecordStore::open_for_cooking(&assets, &mundus_cook::records::registry().unwrap())
                .unwrap()
                .unwrap();
        let mut workspace = Workspace::viewing(Arc::new(store), assets);
        workspace.install_placement_history(PlacementHistory::default(), None);
        let key: PlacementKey = "mundus.base:0x4".parse().unwrap();
        workspace.select_placement(
            "observatory",
            "registered-row",
            Some((&key, key.origin())),
            None,
        );
        let browser = workspace.placement_browser.as_mut().unwrap();
        browser.dispatch(Action::Compare);
        assert!(browser.state.compare);
        assert_eq!(browser.state.key.as_ref(), Some(&key));
        assert!(matches!(browser.lookup, Some(Lookup::Requested)));
        let revision = browser.revision();

        workspace.select_placement("courtyard", "sculpture-west", None, None);
        let browser = workspace.placement_browser.as_ref().unwrap();
        assert_eq!(browser.revision(), revision + 1);
        assert!(browser.state.key.is_none());
        assert!(!browser.state.compare);
        assert!(browser.input.is_empty());
        assert!(browser.lookup.is_none());
        assert!(
            browser
                .selection_message
                .as_deref()
                .is_some_and(|text| text.contains("PlacementKey"))
        );
        assert_eq!(workspace.placement_input, "sculpture-west");
        let local = workspace.placement_selection.as_ref().unwrap();
        assert_eq!(local.space, "courtyard");
        assert!(local.identity.is_none());
    }
}
