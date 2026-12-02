use std::{io, sync::Arc};

use bevy::{
    prelude::*,
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use bevy_egui::{EguiContexts, egui};
use mundus_records::{
    Field, FieldKind, Lookup, Operation, RecordKey, Registry,
    storage::{OperationDocument, PackageDocument, RecordStore, StorageError, WritablePackage},
};
use mundus_vfs::Vfs;
use mundus_world::records_native::{SurfaceTable, is_native_schema};
use serde_json::{Map, Value};

use super::Editor;
use crate::{Pilot, SceneIndex, geometry::MeshStream, stream::Stream, texture::TextureStream};

pub(crate) mod proof;

#[derive(Resource)]
pub(crate) struct Workspace {
    base: Arc<RecordStore>,
    visible: Arc<RecordStore>,
    registry: Arc<Registry>,
    writable: Arc<WritablePackage>,
    assets: Arc<Vfs>,
    open_profile: Arc<dyn Fn() -> io::Result<Vfs> + Send + Sync>,
    document: Arc<PackageDocument>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    generation: u64,
    transaction: Option<Task<Finished>>,
    selection: Option<Selection>,
    key_input: String,
    status: String,
    dirty: bool,
}

struct Selection {
    key: RecordKey,
    pending: Option<Task<Result<RecordDetail, String>>>,
    detail: Option<RecordDetail>,
}

struct Edit {
    after: OperationDocument,
    before: Option<OperationDocument>,
}

enum Action {
    Apply(Box<Edit>),
    Undo,
    Redo,
}

struct Preview {
    action: Action,
    document: Arc<PackageDocument>,
    visible: Arc<RecordStore>,
    surfaces: Option<Arc<SurfaceTable>>,
    dirty: bool,
}

struct Finished {
    generation: u64,
    result: Result<Work, String>,
}

enum Work {
    Preview(Box<Preview>),
    Save(Arc<WritablePackage>),
}

impl Workspace {
    pub(crate) fn new(
        base: Arc<RecordStore>,
        visible: Arc<RecordStore>,
        registry: Arc<Registry>,
        writable: WritablePackage,
        assets: Arc<Vfs>,
        open_profile: impl Fn() -> io::Result<Vfs> + Send + Sync + 'static,
    ) -> Self {
        Self {
            base,
            visible,
            registry,
            document: Arc::new(writable.document().clone()),
            writable: Arc::new(writable),
            assets,
            open_profile: Arc::new(open_profile),
            undo: Vec::new(),
            redo: Vec::new(),
            generation: 0,
            transaction: None,
            selection: None,
            key_input: String::new(),
            status: String::new(),
            dirty: false,
        }
    }

    fn select(&mut self, key: RecordKey) {
        self.key_input = key.to_string();
        let store = self.visible.clone();
        let registry = self.registry.clone();
        let requested = key.clone();
        let pending = IoTaskPool::get()
            .spawn(async move { RecordDetail::open(&store, &registry, &requested) });
        self.selection = Some(Selection {
            key,
            pending: Some(pending),
            detail: None,
        });
    }

    fn preview_value(
        &mut self,
        index: &SceneIndex,
        key: RecordKey,
        value: Value,
    ) -> Result<(), String> {
        let Lookup::Found(winner) = self.visible.snapshot().outcome(&key) else {
            return Err(format!("{key} has no editable definition"));
        };
        let before = self
            .document
            .records
            .iter()
            .find(|entry| entry.key == key)
            .cloned();
        let after = OperationDocument {
            key: key.clone(),
            schema: winner.schema.clone(),
            version: winner.version,
            editor_id: winner.editor_id.clone(),
            op: Operation::Put,
            value: Some(value),
        };
        self.prepare(index, Action::Apply(Box::new(Edit { before, after })))
    }

    fn prepare(&mut self, index: &SceneIndex, action: Action) -> Result<(), String> {
        if self.transaction.is_some() {
            return Err("A records transaction is in progress".into());
        }
        let (edit, next) = match &action {
            Action::Apply(edit) => (edit.as_ref(), Some(&edit.after)),
            Action::Undo => {
                let edit = self.undo.last().ok_or("No record edit to undo")?;
                (edit, edit.before.as_ref())
            }
            Action::Redo => {
                let edit = self.redo.last().ok_or("No record edit to redo")?;
                (edit, Some(&edit.after))
            }
        };
        let key = edit.after.key.clone();
        let surface_change = is_native_schema(edit.after.schema.as_ref());
        let next = next.cloned();
        let writes_record = next.is_some();
        let current = self.document.clone();
        let writable = self.writable.clone();
        let base = self.base.clone();
        let registry = self.registry.clone();
        let assets = self.assets.clone();
        let world = index.3.clone();
        let active_surfaces = index.4.clone();
        let generation = self.generation;
        self.status = "Preparing record preview".into();
        self.transaction = Some(IoTaskPool::get().spawn(async move {
            let result = (|| {
                let mut document = (*current).clone();
                let mut requires = writable.document().requires.clone();
                document.records.retain(|entry| entry.key != key);
                document.records.extend(next);
                document.records.sort_by(|a, b| a.key.cmp(&b.key));
                for entry in &document.records {
                    let references = entry
                        .value
                        .as_ref()
                        .map(|value| {
                            registry.references(entry.schema.as_ref(), entry.version, value)
                        })
                        .transpose()
                        .map_err(|error| error.to_string())?
                        .unwrap_or_default();
                    for origin in std::iter::once(&entry.key)
                        .chain(references.iter().map(|reference| &reference.target))
                        .map(RecordKey::origin)
                        .filter(|origin| *origin != &document.id)
                    {
                        let release = base.package_release(origin).ok_or_else(|| {
                            format!("Record {key} requires unavailable package {origin}")
                        })?;
                        requires.entry(origin.clone()).or_insert(release);
                    }
                }
                document.requires = requires;
                let visible = Arc::new(
                    base.with_writable(&document, &registry)
                        .map_err(|error| error.to_string())?,
                );
                let snapshot = visible.snapshot();
                if writes_record
                    && !matches!(
                        snapshot.outcome(&key),
                        Lookup::Found(winner)
                            if snapshot.package(winner.provider) == Some(&document.id)
                    )
                {
                    return Err(format!("Writable package did not win record {key}"));
                }
                let surfaces = surface_change
                    .then(|| {
                        mundus_cook::records::prepare_surfaces(
                            &assets, &world, &visible, &registry, None,
                        )
                        .map(|prepared| Arc::new(prepared.table))
                        .map_err(|error| error.to_string())
                    })
                    .transpose()?
                    .filter(|table| **table != *active_surfaces);
                let dirty = document != *writable.document();
                Ok(Work::Preview(Box::new(Preview {
                    action,
                    document: Arc::new(document),
                    visible,
                    surfaces,
                    dirty,
                })))
            })();
            Finished { generation, result }
        }));
        Ok(())
    }

    fn save(&mut self) -> Result<(), String> {
        if self.transaction.is_some() {
            return Err("A records transaction is in progress".into());
        }
        let writable = self.writable.clone();
        let document = self.document.clone();
        let registry = self.registry.clone();
        let open_profile = self.open_profile.clone();
        let predecessor = self.base.stamp();
        let generation = self.generation;
        self.status = "Saving record edits".into();
        self.transaction = Some(IoTaskPool::get().spawn(async move {
            let result = (|| {
                let mut writable = (*writable).clone();
                writable
                    .save_checked(&document, &registry, || {
                        let profile = open_profile().map_err(|error| {
                            StorageError::Invalid(format!("Open records baseline · {error}"))
                        })?;
                        let current = RecordStore::open_for_editing(&profile, &registry)?
                            .ok_or_else(|| {
                                StorageError::Invalid("Records baseline is unavailable".into())
                            })?;
                        if current.stamp() != predecessor {
                            return Err(StorageError::Invalid(
                                "Records baseline changed. Reopen the editor before saving.".into(),
                            ));
                        }
                        Ok(())
                    })
                    .map_err(|error| error.to_string())?;
                Ok(Work::Save(Arc::new(writable)))
            })();
            Finished { generation, result }
        }));
        Ok(())
    }

    fn take_transaction(&mut self) -> Option<Finished> {
        let finished = block_on(poll_once(self.transaction.as_mut()?))?;
        self.transaction = None;
        Some(finished)
    }

    fn poll_selection(&mut self) {
        let Some(selection) = self.selection.as_mut() else {
            return;
        };
        let Some(result) = selection
            .pending
            .as_mut()
            .and_then(|task| block_on(poll_once(task)))
        else {
            return;
        };
        selection.pending = None;
        match result {
            Ok(detail) => selection.detail = Some(detail),
            Err(error) => self.status = error,
        }
    }

    fn finish_preview(&mut self, preview: Preview) {
        match preview.action {
            Action::Apply(edit) => {
                self.undo.push(*edit);
                self.redo.clear();
            }
            Action::Undo => {
                if let Some(edit) = self.undo.pop() {
                    self.redo.push(edit);
                }
            }
            Action::Redo => {
                if let Some(edit) = self.redo.pop() {
                    self.undo.push(edit);
                }
            }
        }
        self.generation += 1;
        self.document = preview.document;
        self.visible = preview.visible;
        self.dirty = preview.dirty;
        self.status = if self.dirty {
            "Record preview applied · unsaved changes".into()
        } else {
            "Preview matches the saved records layer".into()
        };
        if let Some(selection) = &self.selection {
            self.select(selection.key.clone());
        }
    }

    fn report(&mut self, result: Result<(), String>) {
        if let Err(error) = result {
            self.status = error;
        }
    }
}

pub(crate) fn poll(
    workspace: Option<ResMut<Workspace>>,
    mut index: ResMut<SceneIndex>,
    mut stream: ResMut<Stream>,
    mut textures: ResMut<TextureStream>,
    mut meshes: ResMut<MeshStream>,
) {
    let Some(mut workspace) = workspace else {
        return;
    };
    workspace.poll_selection();
    let Some(finished) = workspace.take_transaction() else {
        return;
    };
    if finished.generation != workspace.generation {
        return;
    }
    match finished.result {
        Ok(Work::Preview(preview)) => {
            if let Some(surfaces) = &preview.surfaces {
                crate::stream::apply_record_surfaces(
                    &mut index,
                    &mut stream,
                    &mut textures,
                    &mut meshes,
                    surfaces.clone(),
                );
            }
            workspace.finish_preview(*preview);
        }
        Ok(Work::Save(writable)) => {
            workspace.writable = writable;
            workspace.dirty = false;
            workspace.status = "Saved record edits".into();
        }
        Err(error) => workspace.status = error,
    }
}

struct Contributor {
    package: String,
    release: Option<u32>,
    source: String,
    operation: Operation,
}

struct RecordDetail {
    contributors: Vec<Contributor>,
    unavailable: Vec<String>,
    op: Option<Operation>,
    schema: Option<String>,
    version: u32,
    editor_id: Option<String>,
    fields: Option<Vec<FieldDraft>>,
}

impl RecordDetail {
    fn open(store: &RecordStore, registry: &Registry, key: &RecordKey) -> Result<Self, String> {
        let snapshot = store.snapshot();
        let mut detail = Self {
            contributors: Vec::new(),
            unavailable: store
                .opaque_documents()
                .iter()
                .filter(|opaque| &opaque.key == key)
                .map(|opaque| format!("{} · {opaque}", opaque.package))
                .collect(),
            op: None,
            schema: None,
            version: 0,
            editor_id: None,
            fields: None,
        };
        let winner = match snapshot.outcome(key) {
            Lookup::Found(winner) | Lookup::Removed(winner) => winner,
            Lookup::Missing => return Ok(detail),
        };
        if let Some(chain) = snapshot.chain(winner.key) {
            detail.contributors.extend(chain.iter().map(|candidate| {
                Contributor {
                    package: snapshot
                        .package(candidate.provider)
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                    release: snapshot.package_release(candidate.provider),
                    source: candidate.source.to_string(),
                    operation: candidate.op,
                }
            }));
        }
        detail.op = Some(winner.op);
        detail.schema = Some(winner.schema.to_string());
        detail.version = winner.version;
        detail.editor_id = winner.editor_id.clone();
        if winner.op == Operation::Put
            && let Some(schema) = registry.get(winner.schema.as_ref())
        {
            let body = store
                .read_winner(winner, registry)
                .map_err(|error| error.to_string())?;
            detail.fields = Some(
                schema
                    .fields
                    .iter()
                    .map(|field| FieldDraft::new(*field, body.get(field.name)))
                    .collect(),
            );
        }
        Ok(detail)
    }

    fn draft_value(&self) -> Result<Value, String> {
        let fields = self
            .fields
            .as_ref()
            .ok_or("Record has no editable fields")?;
        let mut object = Map::new();
        for field in fields {
            if let Some(value) = field.value()? {
                object.insert(field.field.name.to_owned(), value);
            }
        }
        Ok(Value::Object(object))
    }
}

struct FieldDraft {
    field: Field,
    before: Option<Value>,
    text: String,
    included: bool,
    null: bool,
}

impl FieldDraft {
    fn new(field: Field, current: Option<&Value>) -> Self {
        let text = match current {
            Some(Value::String(value)) if field_is_text(field.kind) => value.clone(),
            Some(value) => value.to_string(),
            None => String::new(),
        };
        Self {
            field,
            before: current.cloned(),
            text,
            included: current.is_some() || !field.optional,
            null: current.is_some_and(Value::is_null),
        }
    }

    fn value(&self) -> Result<Option<Value>, String> {
        if !self.included {
            return Ok(None);
        }
        if self.null {
            return Ok(Some(Value::Null));
        }
        if field_is_text(self.field.kind) {
            return Ok(Some(Value::String(self.text.clone())));
        }
        mundus_records::storage::parse_field_value(&self.text)
            .map(Some)
            .map_err(|error| format!("{} · {error}", self.field.name))
    }

    fn changed(&self) -> bool {
        self.value().ok().is_none_or(|value| value != self.before)
    }

    fn show(&mut self, ui: &mut egui::Ui) -> Option<RecordKey> {
        ui.push_id(self.field.id, |ui| {
            let mut reference = None;
            ui.horizontal(|ui| {
                ui.label(self.field.name);
                if self.field.optional {
                    ui.checkbox(&mut self.included, "Set");
                    if self.included {
                        ui.checkbox(&mut self.null, "Null");
                    }
                }
            });
            if self.included && !self.null {
                match self.field.kind {
                    FieldKind::Bool => {
                        let mut on = self.text == "true";
                        if ui.checkbox(&mut on, "Enabled").changed() || self.text.is_empty() {
                            self.text = on.to_string();
                        }
                    }
                    FieldKind::Color => {
                        let mut components =
                            serde_json::from_str::<[f32; 3]>(&self.text).unwrap_or_default();
                        let previous = components;
                        super::coordinates(ui, &mut components, &["R", "G", "B"]);
                        if components != previous {
                            self.text = serde_json::json!(components).to_string();
                        }
                    }
                    FieldKind::Json | FieldKind::ReferenceList(_) => {
                        ui.text_edit_multiline(&mut self.text);
                    }
                    _ => {
                        ui.text_edit_singleline(&mut self.text);
                    }
                }
                if let FieldKind::Reference(target) = self.field.kind
                    && ui.small_button(format!("Inspect {target}")).clicked()
                {
                    reference = self.text.parse().ok();
                }
            }
            reference
        })
        .inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_reference_drafts_preserve_omission_null_and_key() {
        let field = Field {
            id: 1,
            name: "target",
            kind: FieldKind::Reference("test.target"),
            optional: true,
        };
        let key = Value::String("test.package:0x1".into());
        for value in [None, Some(&Value::Null), Some(&key)] {
            let draft = FieldDraft::new(field, value);
            assert_eq!(draft.value().unwrap().as_ref(), value);
            assert!(!draft.changed());
        }
    }

    #[test]
    fn invalid_number_draft_reports_the_field_without_changing_original_value() {
        let field = Field {
            id: 7,
            name: "damage",
            kind: FieldKind::U16,
            optional: false,
        };
        let value = Value::from(10);
        let mut draft = FieldDraft::new(field, Some(&value));
        draft.text = "invalid".into();
        assert!(draft.value().unwrap_err().starts_with("damage"));
        assert!(draft.changed());
        assert_eq!(draft.before, Some(value));
    }
}

fn field_is_text(kind: FieldKind) -> bool {
    matches!(kind, FieldKind::Text | FieldKind::Reference(_))
}

fn selected_material<'a>(
    editor: &Editor,
    space: &str,
    index: &'a SceneIndex,
) -> Option<&'a RecordKey> {
    let base = editor.selected_base(space)?;
    let slot = *index.2.bases.get(base)?;
    index.4.material_key(slot, 0)
}

enum UiAction {
    Select(RecordKey),
    Apply(RecordKey, Result<Value, String>),
    Undo,
    Redo,
    Save,
}

pub(crate) fn panel(
    mut contexts: EguiContexts,
    workspace: Option<ResMut<Workspace>>,
    editor: Res<Editor>,
    pilot: Res<Pilot>,
    index: Res<SceneIndex>,
) -> Result {
    let Some(mut workspace) = workspace else {
        return Ok(());
    };
    let placement_material = selected_material(&editor, &pilot.space, &index);
    let mut action = None;
    egui::Window::new("Records")
        .default_pos([316., 20.])
        .default_width(345.)
        .vscroll(true)
        .show(contexts.ctx_mut()?, |ui| {
            if let Some(key) = placement_material
                && ui.button("Inspect selected placement material").clicked()
            {
                action = Some(UiAction::Select(key.clone()));
            }
            ui.horizontal(|ui| {
                let query = ui.add(
                    egui::TextEdit::singleline(&mut workspace.key_input)
                        .hint_text("package.name:0x800"),
                );
                if ui.button("Open").clicked()
                    || (query.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                {
                    match workspace.key_input.parse::<RecordKey>() {
                        Ok(key) => action = Some(UiAction::Select(key)),
                        Err(error) => workspace.status = error.to_string(),
                    }
                }
            });
            ui.collapsing("Browse records", |ui| {
                let snapshot = workspace.visible.snapshot();
                let count = snapshot.entries().len();
                let row_height = ui.spacing().interact_size.y;
                egui::ScrollArea::vertical().max_height(150.).show_rows(
                    ui,
                    row_height,
                    count,
                    |ui, rows| {
                        for winner in snapshot.entries().skip(rows.start).take(rows.len()) {
                            let Some(key) = snapshot.key(winner.key) else {
                                continue;
                            };
                            let name = winner.editor_id.as_deref().unwrap_or("");
                            let label = format!("{key} · {} {name}", winner.schema);
                            if ui.small_button(label.trim_end()).clicked() {
                                action = Some(UiAction::Select(key));
                            }
                        }
                    },
                );
            });
            let unavailable = workspace.visible.opaque_documents();
            if !unavailable.is_empty() {
                ui.collapsing("Unavailable schemas", |ui| {
                    let row_height = ui.spacing().interact_size.y;
                    egui::ScrollArea::vertical().max_height(90.).show_rows(
                        ui,
                        row_height,
                        unavailable.len(),
                        |ui, rows| {
                            for opaque in &unavailable[rows] {
                                if ui
                                    .small_button(format!("{} · {}", opaque.key, opaque.schema))
                                    .clicked()
                                {
                                    action = Some(UiAction::Select(opaque.key.clone()));
                                }
                            }
                        },
                    );
                });
            }
            let busy = workspace.transaction.is_some();
            if let Some(selection) = workspace.selection.as_mut() {
                ui.separator();
                ui.heading(selection.key.to_string());
                if let Some(detail) = &mut selection.detail {
                    show_detail(ui, selection.key.clone(), detail, busy, &mut action);
                } else if selection.pending.is_some() {
                    ui.spinner();
                }
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !busy && !workspace.undo.is_empty(),
                        egui::Button::new("Undo"),
                    )
                    .clicked()
                {
                    action = Some(UiAction::Undo);
                }
                if ui
                    .add_enabled(
                        !busy && !workspace.redo.is_empty(),
                        egui::Button::new("Redo"),
                    )
                    .clicked()
                {
                    action = Some(UiAction::Redo);
                }
                if ui
                    .add_enabled(!busy && workspace.dirty, egui::Button::new("Save records"))
                    .clicked()
                {
                    action = Some(UiAction::Save);
                }
            });
            if !workspace.status.is_empty() {
                ui.label(&workspace.status);
            }
        });
    let outcome = match action {
        Some(UiAction::Select(key)) => {
            workspace.select(key);
            Ok(())
        }
        Some(UiAction::Apply(key, value)) => {
            value.and_then(|value| workspace.preview_value(&index, key, value))
        }
        Some(UiAction::Undo) => workspace.prepare(&index, Action::Undo),
        Some(UiAction::Redo) => workspace.prepare(&index, Action::Redo),
        Some(UiAction::Save) => workspace.save(),
        None => Ok(()),
    };
    workspace.report(outcome);
    Ok(())
}

fn show_detail(
    ui: &mut egui::Ui,
    key: RecordKey,
    detail: &mut RecordDetail,
    busy: bool,
    action: &mut Option<UiAction>,
) {
    if !detail.unavailable.is_empty() {
        for source in &detail.unavailable {
            ui.label(source);
        }
        return;
    }
    if let Some(editor_id) = &detail.editor_id {
        ui.label(editor_id);
    }
    if let Some(schema) = &detail.schema {
        ui.label(format!("{schema} v{}", detail.version));
    }
    if let Some(winner) = detail.contributors.last() {
        ui.label(format!(
            "Winner · {} · {:?}",
            winner.package, winner.operation
        ));
        ui.collapsing("Provenance", |ui| {
            for source in &detail.contributors {
                ui.label(format!(
                    "{} · release {} · {:?} · {}",
                    source.package,
                    source
                        .release
                        .map_or("?".into(), |release| release.to_string()),
                    source.operation,
                    source.source
                ));
            }
        });
    }
    match (&detail.op, &mut detail.fields) {
        (None, _) => {
            ui.label("Missing record");
        }
        (Some(Operation::Remove), _) => {
            ui.label("Removed record");
        }
        (_, Some(fields)) => {
            ui.add_enabled_ui(!busy, |ui| {
                for field in fields.iter_mut() {
                    if let Some(target) = field.show(ui) {
                        *action = Some(UiAction::Select(target));
                    }
                }
            });
            let edited = fields.iter().any(FieldDraft::changed);
            if ui
                .add_enabled(edited && !busy, egui::Button::new("Apply preview"))
                .clicked()
            {
                *action = Some(UiAction::Apply(key, detail.draft_value()));
            }
        }
        _ => {
            ui.label("Schema unavailable");
        }
    }
}
