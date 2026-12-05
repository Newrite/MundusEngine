use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use bevy::{
    prelude::*,
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use bevy_egui::{EguiContexts, egui};
use mundus_cook::{records::installation::ModTarget, resources::PreparedResources};
use mundus_records::{
    COMPONENTS_FIELD, Lookup, Operation, PackageId, PlacementKey, RecordKey, Registry, SchemaKind,
    authoring,
    storage::{OperationDocument, PackageDocument, RecordStore, StorageError, WritablePackage},
};
use mundus_vfs::Vfs;
use mundus_world::{
    NativeWorld, WorldIndex,
    records_native::{IMAGE_SCHEMA, MODEL_SCHEMA, ResourceBindings, is_native_schema},
};
use serde_json::Value;

use super::{Editor, mod_target::PendingEdit};
use crate::{
    Pilot, SceneIndex, geometry::MeshStream, records_host::SessionRecords, stream::Stream,
    texture::TextureStream,
};

mod comparison;
mod draft;
pub(crate) mod proof;
#[cfg(test)]
mod tests;
use draft::RecordDetail;

#[derive(Resource)]
pub(crate) struct Workspace {
    base: Arc<RecordStore>,
    visible: Arc<RecordStore>,
    registry: Arc<Registry>,
    writable: Option<Arc<WritablePackage>>,
    installed: Option<Arc<ModTarget>>,
    assets: Arc<Vfs>,
    resource_inputs: Option<ResourceInputs>,
    open_profile: Arc<dyn Fn() -> Result<Arc<RecordStore>, StorageError> + Send + Sync>,
    document: Option<Arc<PackageDocument>>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    generation: u64,
    transaction: Option<Task<Finished>>,
    selection: Option<Selection>,
    key_input: String,
    search_matches: Vec<RecordKey>,
    comparison_open: bool,
    viewed_version: Option<PackageId>,
    differences_only: bool,
    placement_input: String,
    placement_selection: Option<PlacementSelection>,
    type_input: String,
    kdl_input: String,
    status: String,
    dirty: bool,
}

struct Selection {
    key: RecordKey,
    pending: Option<Task<Result<(RecordDetail, comparison::Table), String>>>,
    detail: Option<RecordDetail>,
    comparison: Option<comparison::Table>,
    applied_draft: bool,
}

struct PlacementSelection {
    space: String,
    key: PlacementKey,
    provider: PackageId,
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
    surfaces: Option<Arc<NativeWorld>>,
    resources: Option<(Arc<PreparedResources>, Arc<ResourceBindings>)>,
    dirty: bool,
}

struct Finished {
    generation: u64,
    result: Result<Work, String>,
}

#[derive(Clone)]
pub(crate) struct ResourceInputs {
    pub(crate) header: Arc<WorldIndex>,
    pub(crate) assets: Arc<Vfs>,
    pub(crate) owners: crate::records_host::Providers,
    pub(crate) cache: PathBuf,
    pub(crate) bindings: Arc<ResourceBindings>,
    pub(crate) resources: Arc<PreparedResources>,
    pub(crate) memory: crate::memory::Settings,
}

enum Work {
    Preview(Box<Preview>),
    Save(Arc<WritablePackage>),
}

impl Workspace {
    pub(crate) fn set_prepared_assets(&mut self, assets: Arc<Vfs>) {
        self.assets = assets;
    }

    pub(crate) fn set_resource_inputs(&mut self, inputs: ResourceInputs) {
        self.resource_inputs = Some(inputs);
    }

    pub(crate) fn new(
        base: Arc<RecordStore>,
        visible: Arc<RecordStore>,
        registry: Arc<Registry>,
        writable: WritablePackage,
        assets: Arc<Vfs>,
        open_profile: impl Fn() -> Result<Arc<RecordStore>, StorageError> + Send + Sync + 'static,
    ) -> Self {
        let mut workspace = Self::viewing(base, assets);
        workspace.visible = visible;
        workspace.registry = registry;
        workspace.document = Some(Arc::new(writable.document().clone()));
        workspace.writable = Some(Arc::new(writable));
        workspace.open_profile = Arc::new(open_profile);
        workspace
    }

    pub(crate) fn installed(
        base: Arc<RecordStore>,
        writable: WritablePackage,
        target: Arc<ModTarget>,
        assets: Arc<Vfs>,
    ) -> Self {
        let mut workspace = Self::viewing(base, assets);
        workspace.document = Some(Arc::new(writable.document().clone()));
        workspace.writable = Some(Arc::new(writable));
        workspace.installed = Some(target);
        workspace
    }

    pub(crate) fn viewing(base: Arc<RecordStore>, assets: Arc<Vfs>) -> Self {
        Self {
            registry: base.shared_registry(),
            visible: base.clone(),
            base,
            document: None,
            writable: None,
            installed: None,
            assets,
            resource_inputs: None,
            open_profile: Arc::new(|| {
                unreachable!("loose profile opener is only used for loose saves")
            }),
            undo: Vec::new(),
            redo: Vec::new(),
            generation: 0,
            transaction: None,
            selection: None,
            key_input: String::new(),
            search_matches: Vec::new(),
            comparison_open: false,
            viewed_version: None,
            differences_only: false,
            placement_input: String::new(),
            placement_selection: None,
            type_input: String::new(),
            kdl_input: String::new(),
            status: String::new(),
            dirty: false,
        }
    }

    pub(crate) fn visible(&self) -> Arc<RecordStore> {
        self.visible.clone()
    }

    pub(crate) fn target_id(&self) -> Option<PackageId> {
        self.writable
            .as_ref()
            .map(|writable| writable.document().id.clone())
    }

    pub(super) fn selected_key(&self) -> Option<RecordKey> {
        self.selection
            .as_ref()
            .map(|selection| selection.key.clone())
    }

    pub(super) fn dirty(&self) -> bool {
        self.dirty || self.has_field_draft()
    }

    pub(super) fn has_field_draft(&self) -> bool {
        self.selection
            .as_ref()
            .and_then(|selection| selection.detail.as_ref())
            .is_some_and(RecordDetail::changed)
    }

    pub(super) fn busy(&self) -> bool {
        self.transaction.is_some()
    }

    pub(super) fn has_target(&self) -> bool {
        self.writable.is_some()
    }

    fn document(&self) -> Result<&Arc<PackageDocument>, String> {
        self.document
            .as_ref()
            .ok_or_else(|| "Choose an active mod first".into())
    }

    pub(super) fn select_placement(
        &mut self,
        space: &str,
        id: &str,
        identity: Option<(&PlacementKey, &PackageId)>,
    ) {
        id.clone_into(&mut self.placement_input);
        self.placement_selection = identity.map(|(key, provider)| PlacementSelection {
            space: space.to_owned(),
            key: key.clone(),
            provider: provider.clone(),
        });
        self.status = match identity {
            Some((key, provider)) => format!("Selected placement {key} from {provider}"),
            None => format!("Selected placement {id}"),
        };
    }

    pub(crate) fn select(&mut self, key: RecordKey) {
        if self.selected_key().as_ref() != Some(&key) {
            self.comparison_open = false;
            self.viewed_version = None;
        }
        self.key_input = key.to_string();
        self.search_matches.clear();
        let store = self.visible.clone();
        let requested = key.clone();
        let target = self.target_id();
        let applied_draft = self.dirty
            && self
                .writable
                .as_ref()
                .zip(self.document.as_ref())
                .is_some_and(|(saved, document)| {
                    let operation = operation_for(document, &key);
                    let before = operation_for(saved.document(), &key);
                    operation != before
                });
        let pending = IoTaskPool::get().spawn(async move {
            let detail = RecordDetail::open(&store, &requested, target.as_ref())?;
            let comparison = comparison::Table::new(&store, &detail.versions, target.as_ref());
            Ok((detail, comparison))
        });
        self.selection = Some(Selection {
            key,
            pending: Some(pending),
            detail: None,
            comparison: None,
            applied_draft,
        });
    }

    fn open_record(&mut self, query: &str) -> Result<(), String> {
        let query = query.trim();
        if query.is_empty() {
            return Err("Enter a record key or Editor ID".into());
        }
        if let Ok(key) = query.parse::<RecordKey>() {
            self.select(key);
            return Ok(());
        }
        self.key_input = query.to_owned();
        self.search_matches = self.visible.snapshot().records_named(query).collect();
        match self.search_matches.as_slice() {
            [] => Err(format!("No record named {query}")),
            [key] => {
                self.select(key.clone());
                self.status.clear();
                Ok(())
            }
            _ => {
                self.status = format!("{} records named {query}", self.search_matches.len());
                Ok(())
            }
        }
    }

    #[cfg(test)]
    pub(super) fn preview_value(
        &mut self,
        index: &SceneIndex,
        key: RecordKey,
        value: Value,
    ) -> Result<(), String> {
        let detail = RecordDetail::open(&self.visible, &key, self.target_id().as_ref())?;
        let mut operation = detail.draft_operation()?;
        operation.value = Some(value);
        self.preview_operation(index, operation)
    }

    pub(super) fn preview_operation(
        &mut self,
        index: &SceneIndex,
        after: OperationDocument,
    ) -> Result<(), String> {
        let document = self.document()?;
        let before = operation_for(document, &after.key).cloned();
        match self.visible.snapshot().outcome(&after.key) {
            Lookup::Found(winner) | Lookup::Removed(winner) if winner.schema != after.schema => {
                return Err(format!(
                    "{} is already published as {}",
                    after.key, winner.schema
                ));
            }
            Lookup::Missing
                if after.key.origin() != &document.id
                    || after.key.local() != document.ledger.next()
                    || document.ledger.exhausted()
                    || after.op != Operation::Put =>
            {
                return Err(format!(
                    "new definitions must use the next key of {}",
                    document.id
                ));
            }
            _ => {}
        }
        if after.op == Operation::Remove && after.key.origin() == &document.id {
            return Err(
                "Removing a definition owned by this package requires retiring its key".into(),
            );
        }
        self.prepare(index, Action::Apply(Box::new(Edit { before, after })))
    }

    pub(super) fn new_template(&self) -> Result<String, String> {
        let document = self.document()?;
        let schema = self
            .registry
            .get(&self.type_input)
            .ok_or("Select a record type")?;
        if document.ledger.exhausted() {
            return Err("The writable package has exhausted its local ID range".into());
        }
        let value = draft::template(&self.registry, schema)?;
        Ok(authoring::render_record(&OperationDocument {
            key: RecordKey::new(document.id.clone(), document.ledger.next()),
            schema: schema.id.clone(),
            version: schema.version,
            editor_id: None,
            op: Operation::Put,
            value: Some(value),
        }))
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
        use mundus_world::records_native::{TERRAIN_LAYER_SCHEMA, TERRAIN_SCHEMA};
        if matches!(
            edit.after.schema.as_ref(),
            TERRAIN_LAYER_SCHEMA | TERRAIN_SCHEMA
        ) || index.0.catalog().terrain_material(&key).is_some()
        {
            return Err("Terrain material edits require reopening the installed profile to prepare its page colors.".into());
        }
        use mundus_world::records_native::spatial::{
            ENVIRONMENT_SCHEMA, PORTAL_SCHEMA, SPACE_SCHEMA, WORLD_SCHEMA,
        };
        if matches!(
            edit.after.schema.as_ref(),
            WORLD_SCHEMA | SPACE_SCHEMA | ENVIRONMENT_SCHEMA | PORTAL_SCHEMA
        ) {
            return Err("Spatial records are validated when opening an installed profile. Compile the package and reopen the profile to apply them.".into());
        }
        let surface_change = is_native_schema(edit.after.schema.as_ref());
        let resource_change = matches!(edit.after.schema.as_ref(), IMAGE_SCHEMA | MODEL_SCHEMA);
        let next = next.cloned();
        let operation = next.as_ref().map(|op| op.op);
        let current = self.document()?.clone();
        let writable = self
            .writable
            .clone()
            .expect("document has a writable package");
        let installed_source = self
            .installed
            .as_ref()
            .map(|_| Arc::<str>::from(writable.path().display().to_string()));
        let base = self.base.clone();
        let registry = self.registry.clone();
        let assets = self.assets.clone();
        let resource_inputs = self.resource_inputs.clone();
        let world = index.0.clone();
        let generation = self.generation;
        self.status = "Preparing record preview".into();
        self.transaction = Some(IoTaskPool::get().spawn(async move {
            let result = (|| {
                let mut document = (*current).clone();
                if key.origin() == &document.id
                    && key.local() == document.ledger.next()
                    && !document.ledger.exhausted()
                    && operation == Some(Operation::Put)
                {
                    document.allocate_key().map_err(|error| error.to_string())?;
                }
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
                    let schema = registry
                        .get(entry.schema.as_ref())
                        .ok_or_else(|| format!("Unknown schema {}", entry.schema))?;
                    let components = entry
                        .value
                        .as_ref()
                        .and_then(|value| value.get(COMPONENTS_FIELD))
                        .and_then(Value::as_object)
                        .into_iter()
                        .flat_map(|components| components.keys())
                        .filter_map(|component| registry.get(component));
                    let mut schemas: Vec<_> = std::iter::once(schema).chain(components).collect();
                    let mut visited = BTreeSet::new();
                    let mut owners = BTreeSet::new();
                    while let Some(schema) = schemas.pop() {
                        if visited.insert(&schema.id) {
                            owners.insert(&schema.owner);
                            schemas.extend(
                                schema
                                    .referenced_types()
                                    .into_iter()
                                    .filter_map(|id| registry.get(id.as_ref())),
                            );
                        }
                    }
                    for origin in std::iter::once(entry.key.origin())
                        .chain(references.iter().map(|reference| reference.target.origin()))
                        .chain(owners)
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
                    if let Some(source) = installed_source {
                        base.with_writable_source(&document, source)
                    } else {
                        base.with_writable(&document, &registry)
                    }.map_err(|error| error.to_string())?,
                );
                for entry in &document.records {
                    if operation_for(writable.document(), &entry.key) != Some(entry) {
                        visible.validate_version(&entry.key, &document.id).map_err(|error| error.to_string())?;
                    }
                }
                let resources = if resource_change
                    && let Some(inputs) = &resource_inputs
                {
                    trace!(target: "mundus_record_edit", %key, "prepare registered resources");
                    let resources = mundus_cook::resources::prepare_with_budget(
                        &inputs.assets, &inputs.owners, &visible, &inputs.cache,
                        crate::startup::host_budget(inputs.memory),
                    ).map_err(|error| error.to_string())?;
                    let (effective, bindings) = resources.project(&inputs.header)
                        .map_err(|error| error.to_string())?;
                    if effective.meshes != world.header().meshes
                        || effective.textures != world.header().textures
                    {
                        return Err("Resource backing changes require reopening the profile to prepare world products".into());
                    }
                    Some((Arc::new(resources), Arc::new(bindings)))
                } else {
                    None
                };
                let surfaces = if surface_change {
                    trace!(target: "mundus_record_edit", %key, "prepare record surfaces");
                    let default_bindings = ResourceBindings::default();
                    let bindings = resources.as_ref().map(|(_, bindings)| bindings.as_ref())
                        .or_else(|| resource_inputs.as_ref().map(|inputs| inputs.bindings.as_ref()))
                        .unwrap_or(&default_bindings);
                    let catalog = mundus_cook::records::prepare_catalog_preview_with_resources(
                        &assets, world.header(), &visible, world.catalog(), bindings,
                    ).map_err(|error| error.to_string())?;
                    if catalog == **world.catalog() {
                        None
                    } else {
                        if !world.catalog().changed_geometry_base_slots(&catalog).is_empty() {
                            return Err("Object geometry changes require reopening the profile to prepare spatial pages".into());
                        }
                        let header = world.header().clone();
                        let source = world.source_header().clone();
                        let catalog = Arc::new(catalog);
                        let stock = Arc::new(match world.graph() {
                            Some(graph) => NativeWorld::new_with_graph(header, source, catalog, graph.clone()),
                            None => NativeWorld::new_with_source(header, source, catalog),
                        }.map_err(|error| error.to_string())?);
                        let next = mundus_cook::mesh::vegetation::open(&assets, &stock)
                            .map_err(|error| error.to_string())?
                            .ok_or("Changed vegetation inputs require reopening the profile for preparation")?;
                        if world.meshes() != next.meshes() || world.textures() != next.textures()
                            || world.render_bases().iter().zip(next.render_bases()).any(|(old, new)| old.geometry != new.geometry) {
                            return Err("Changed render geometry requires reopening the profile for preparation".into());
                        }
                        Some(next)
                    }
                } else { None };
                let dirty = document != *writable.document();
                Ok(Work::Preview(Box::new(Preview {
                    action,
                    document: Arc::new(document),
                    visible,
                    surfaces,
                    resources,
                    dirty,
                })))
            })();
            Finished { generation, result }
        }));
        Ok(())
    }

    pub(super) fn save(&mut self) -> Result<(), String> {
        if self.transaction.is_some() {
            return Err("A records transaction is in progress".into());
        }
        let document = self.document()?.clone();
        let writable = self
            .writable
            .clone()
            .expect("document has a writable package");
        let target = self.installed.clone();
        let registry = self.registry.clone();
        let open_profile = self.open_profile.clone();
        let predecessor = self
            .base
            .stamp_excluding_package_payload(&document.id)
            .map_err(|error| error.to_string())?;
        let generation = self.generation;
        self.status = "Saving record edits".into();
        self.transaction = Some(IoTaskPool::get().spawn(async move {
            let result = (|| {
                if let Some(target) = target {
                    trace!(target: "mundus_record_edit", package = %document.id, "publish installed records");
                    let saved = target
                        .save_records(&writable, &document, &registry)
                        .map_err(|error| error.to_string())?;
                    return Ok(Work::Save(Arc::new(saved)));
                }
                let mut writable = (*writable).clone();
                writable
                    .save_checked(&document, &registry, || {
                        let current = open_profile().map_err(|error| {
                            StorageError::Invalid(format!("Open records baseline · {error}"))
                        })?;
                        if current.stamp_excluding_package_payload(&document.id)? != predecessor {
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
            Ok((detail, comparison)) => {
                if self.comparison_open
                    && self.viewed_version.as_ref().is_none_or(|provider| {
                        !comparison
                            .columns
                            .iter()
                            .any(|column| &column.provider == provider)
                    })
                {
                    self.viewed_version = comparison.default_view();
                }
                selection.detail = Some(detail);
                selection.comparison = Some(comparison);
            }
            Err(error) => self.status = error,
        }
    }

    fn finish_preview(&mut self, preview: Preview) {
        let selected = match &preview.action {
            Action::Apply(edit) => Some(edit.after.key.clone()),
            _ => self
                .selection
                .as_ref()
                .map(|selection| selection.key.clone()),
        };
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
        self.document = Some(preview.document);
        self.visible = preview.visible;
        if let Some((resources, bindings)) = preview.resources
            && let Some(inputs) = &mut self.resource_inputs
        {
            inputs.bindings = bindings;
            inputs.resources = resources;
        }
        self.dirty = preview.dirty;
        self.status = if self.dirty {
            "Record preview applied · unsaved changes".into()
        } else {
            "Preview matches the saved records layer".into()
        };
        if let Some(key) = selected {
            self.select(key);
        }
    }

    pub(super) fn report(&mut self, result: Result<(), String>) {
        if let Err(error) = result {
            self.status = error;
        }
    }

    fn finish_save(&mut self, writable: Arc<WritablePackage>) {
        let owner = &writable.document().id;
        let introduces_key =
            |edit: &Edit| edit.before.is_none() && edit.after.key.origin() == owner;
        if let Some(position) = self.undo.iter().rposition(introduces_key) {
            self.undo.drain(..=position);
        }
        if let Some(position) = self.redo.iter().rposition(introduces_key) {
            self.redo.drain(..=position);
        }
        self.document = Some(Arc::new(writable.document().clone()));
        self.writable = Some(writable);
        self.dirty = false;
        if let Some(selection) = &mut self.selection {
            selection.applied_draft = false;
        }
        self.status = "Saved record edits".into();
    }
}

pub(crate) fn poll(
    workspace: Option<ResMut<Workspace>>,
    session: Option<ResMut<SessionRecords>>,
    mut index: ResMut<SceneIndex>,
    mut stream: ResMut<Stream>,
    mut textures: ResMut<TextureStream>,
    mut meshes: ResMut<MeshStream>,
) {
    let (Some(mut workspace), Some(mut session)) = (workspace, session) else {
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
            session.publish(workspace.visible.clone());
        }
        Ok(Work::Save(writable)) => workspace.finish_save(writable),
        Err(error) => workspace.status = error,
    }
}

fn selected_material<'a>(
    editor: &Editor,
    space: &str,
    index: &'a SceneIndex,
) -> Option<&'a RecordKey> {
    material_for_base(index, editor.selected_base(space)?)
}

fn material_for_base<'a>(index: &'a SceneIndex, base: &str) -> Option<&'a RecordKey> {
    let slot = *index.2.bases.get(base)?;
    index.0.catalog().material_key(slot, 0)
}

/// Inspect a visible native mesh by its authored ID through the admitted draws.
fn packed_placement_material<'a>(
    stream: &Stream,
    space: &str,
    placement: &str,
    index: &'a SceneIndex,
) -> Option<Option<&'a RecordKey>> {
    let placement = stream.mesh_placement(space, placement)?;
    Some(material_for_base(index, &placement.record.base))
}

pub(super) enum UiAction {
    Select(RecordKey),
    OpenRecord(String),
    Compare,
    ViewVersion(PackageId),
    Apply(Result<OperationDocument, String>),
    Export(Result<OperationDocument, String>),
    Template,
    Import,
    Undo,
    Redo,
    Save,
}

pub(crate) fn panel(
    mut contexts: EguiContexts,
    workspace: Option<ResMut<Workspace>>,
    mut mod_mode: Option<ResMut<super::mod_target::Mode>>,
    editor: Option<Res<Editor>>,
    stream: Res<Stream>,
    pilot: Res<Pilot>,
    index: Res<SceneIndex>,
) -> Result {
    let Some(mut workspace) = workspace else {
        return Ok(());
    };
    let placement_material = editor
        .as_deref()
        .and_then(|editor| selected_material(editor, &pilot.space, &index));
    let context = contexts.ctx_mut()?;
    let installed = mod_mode.is_some() || workspace.installed.is_some();
    let viewport = context.viewport_rect();
    let width = if installed {
        (viewport.width() * 0.45).clamp(242., 360.)
    } else {
        345.
    };
    let position = if installed {
        [
            (viewport.right() - width - 27.).max(viewport.left()),
            viewport.top() + 55.,
        ]
    } else {
        [316., 20.]
    };
    let mut window = egui::Window::new("Records")
        .default_pos(position)
        .default_width(width)
        .vscroll(true);
    if installed {
        window = window.default_height((viewport.height() - 83.).clamp(150., 535.));
    }
    let mut action = None;
    let active = workspace.target_id();
    let installed_snapshot = workspace.visible.clone();
    window.show(context, |ui| {
        if installed {
            ui.spacing_mut().text_edit_width = (width - 105.).max(110.);
        }
        if let Some(key) = placement_material
            && ui.button("Inspect selected placement material").clicked()
        {
            action = Some(UiAction::Select(key.clone()));
        }
        if editor.is_none() {
            ui.horizontal(|ui| {
                let query = ui.add(
                    egui::TextEdit::singleline(&mut workspace.placement_input)
                        .hint_text("Visible placement ID"),
                );
                if query.changed() {
                    workspace.placement_selection = None;
                }
                if ui.button("Inspect material").clicked()
                    || (query.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                {
                    let placement = workspace.placement_input.trim();
                    let space = workspace
                        .placement_selection
                        .as_ref()
                        .map_or(pilot.space.as_str(), |selection| selection.space.as_str());
                    match packed_placement_material(&stream, space, placement, &index) {
                        Some(Some(key)) => action = Some(UiAction::Select(key.clone())),
                        Some(None) => {
                            workspace.status = format!("{placement} has an inline surface")
                        }
                        None => {
                            workspace.status =
                                format!("{placement} is not a resident mesh in {space}")
                        }
                    }
                }
            });
            if let Some(PlacementSelection { key, provider, .. }) = &workspace.placement_selection {
                ui.label(format!("{key} · {provider}"));
            }
        }
        ui.horizontal(|ui| {
            let query = ui.add(
                egui::TextEdit::singleline(&mut workspace.key_input)
                    .hint_text("Record key or Editor ID"),
            );
            if ui.button("Open").clicked()
                || (query.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)))
            {
                action = Some(UiAction::OpenRecord(workspace.key_input.clone()));
            }
            if query.changed() {
                workspace.search_matches.clear();
            }
        });
        if !workspace.search_matches.is_empty() {
            egui::ScrollArea::vertical()
                .id_salt("records search matches")
                .max_height(120.)
                .show(ui, |ui| {
                    for key in &workspace.search_matches {
                        if ui.small_button(key.to_string()).clicked() {
                            action = Some(UiAction::Select(key.clone()));
                        }
                    }
                });
        }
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
        let busy =
            workspace.transaction.is_some() || mod_mode.as_ref().is_some_and(|mode| mode.editing());
        if let Some(writable) = &workspace.writable {
            ui.label(format!("Writing to {}", writable.document().id));
            if let Some(document) = &workspace.document {
                for (id, release) in &document.requires {
                    if !writable.document().requires.contains_key(id) {
                        ui.label(format!("Adds dependency · {id} release {release}"));
                    }
                }
            }
            if workspace
                .installed
                .as_ref()
                .and_then(|target| target.first_records())
                .is_some()
                && writable.predecessor().is_none()
            {
                ui.label(format!("First Save mod adds {}", writable.path().display()));
            }
        }
        let prepared = workspace
            .resource_inputs
            .as_ref()
            .map(|inputs| inputs.resources.clone());
        if let Some(selection) = workspace.selection.as_mut() {
            ui.separator();
            ui.heading(selection.key.to_string());
            if let Some(source) = prepared
                .as_ref()
                .and_then(|resources| resources.selections().get(&selection.key))
                .map(|selection| &selection.source)
            {
                if let Some(provider) = &source.provider {
                    ui.label(format!("Asset · {provider} · {}", source.path));
                } else {
                    ui.label(format!("Asset · {}", source.path));
                }
            }
            if let Some(detail) = &mut selection.detail {
                show_detail(
                    ui,
                    detail,
                    active.as_ref(),
                    installed_snapshot.snapshot(),
                    selection.applied_draft,
                    busy,
                    &mut action,
                );
            } else if selection.pending.is_some() {
                ui.spinner();
            }
        }
        show_interchange(ui, &mut workspace, busy, &mut action);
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
                .add_enabled(
                    !busy && workspace.dirty,
                    egui::Button::new(if workspace.installed.is_some() {
                        "Save mod"
                    } else {
                        "Save records"
                    }),
                )
                .clicked()
            {
                action = Some(UiAction::Save);
            }
        });
        if !workspace.status.is_empty() {
            ui.label(&workspace.status);
        }
    });
    if workspace.comparison_open {
        let Workspace {
            selection,
            viewed_version,
            differences_only,
            ..
        } = &mut *workspace;
        if let Some(selection) = selection
            && let (Some(detail), Some(comparison)) = (&selection.detail, &selection.comparison)
        {
            let available = (viewport.width() - width - 49.).max(250.);
            let (close, view) = comparison.show(
                context,
                &selection.key,
                detail,
                viewed_version.as_ref(),
                differences_only,
                available,
                (viewport.height() * 0.30).clamp(95., 300.),
                selection.applied_draft,
            );
            if close {
                workspace.comparison_open = false;
            } else if let Some(provider) = view {
                action = Some(UiAction::ViewVersion(provider));
            }
        }
    }
    if let Some(action) = action {
        let result = workspace.dispatch(action, &index, mod_mode.as_deref_mut());
        workspace.report(result);
    }
    Ok(())
}

impl Workspace {
    pub(super) fn dispatch(
        &mut self,
        action: UiAction,
        index: &SceneIndex,
        mod_mode: Option<&mut super::mod_target::Mode>,
    ) -> Result<(), String> {
        use super::mod_target::PendingEdit;
        match action {
            UiAction::Select(key) => {
                self.select(key);
                Ok(())
            }
            UiAction::OpenRecord(query) => self.open_record(&query),
            UiAction::Compare => {
                let table = self
                    .selection
                    .as_ref()
                    .and_then(|selection| selection.comparison.as_ref())
                    .ok_or("Open a record before comparing versions")?;
                self.viewed_version = table.default_view();
                self.comparison_open = true;
                Ok(())
            }
            UiAction::ViewVersion(provider) => {
                let table = self
                    .selection
                    .as_ref()
                    .and_then(|selection| selection.comparison.as_ref())
                    .filter(|_| self.comparison_open)
                    .ok_or("Open the record comparison first")?;
                if !table
                    .columns
                    .iter()
                    .any(|column| column.provider == provider)
                {
                    return Err(format!("{provider} is not in this comparison"));
                }
                self.viewed_version = Some(provider);
                Ok(())
            }
            UiAction::Apply(operation) => {
                let operation = operation?;
                if !self.has_target()
                    && let Some(mode) = mod_mode
                {
                    let original = self
                        .selection
                        .as_ref()
                        .and_then(|selection| selection.detail.as_ref())
                        .and_then(|detail| detail.source())
                        .and_then(|source| source.operation.value.clone())
                        .ok_or("Record has no editable definition")?;
                    return mode.request(PendingEdit::Record {
                        key: operation.key,
                        original,
                        value: operation.value.ok_or("Record has no editable definition")?,
                    });
                }
                self.preview_operation(index, operation)
            }
            UiAction::Export(operation) => operation.map(|operation| {
                self.kdl_input = authoring::render_record(&operation);
            }),
            UiAction::Template if !self.has_target() && mod_mode.is_some() => mod_mode
                .expect("mode present")
                .request(PendingEdit::Template {
                    schema: self.type_input.clone(),
                }),
            UiAction::Template => self
                .new_template()
                .map(|template| self.kdl_input = template),
            UiAction::Import => {
                if !self.has_target()
                    && let Some(mode) = mod_mode
                {
                    // Parse before switching so an invalid draft stays in the input.
                    authoring::parse_record(&self.kdl_input).map_err(|error| error.to_string())?;
                    return mode.request(PendingEdit::Import {
                        source: self.kdl_input.clone(),
                    });
                }
                authoring::parse_record(&self.kdl_input)
                    .map_err(|error| error.to_string())
                    .and_then(|operation| self.preview_operation(index, operation))
            }
            UiAction::Undo => self.prepare(index, Action::Undo),
            UiAction::Redo => self.prepare(index, Action::Redo),
            UiAction::Save => self.save(),
        }
    }

    pub(super) fn apply_pending(
        &mut self,
        edit: PendingEdit,
        index: &SceneIndex,
    ) -> Result<(), String> {
        use super::mod_target::PendingEdit;
        match edit {
            PendingEdit::Record {
                key,
                original,
                value,
            } => {
                let detail = RecordDetail::open(&self.visible, &key, self.target_id().as_ref())?;
                let mut operation = detail.draft_operation()?;
                let current = operation
                    .value
                    .as_mut()
                    .ok_or("Record has no editable definition")?;
                apply_field_changes(current, &original, value);
                self.preview_operation(index, operation)
            }
            PendingEdit::Template { schema } => {
                self.type_input = schema;
                self.dispatch(UiAction::Template, index, None)
            }
            PendingEdit::Import { source } => {
                self.kdl_input = source;
                self.dispatch(UiAction::Import, index, None)
            }
            PendingEdit::Brush { .. } => Err("A terrain brush needs the Terrain editor".into()),
        }
    }

    pub(super) fn apply_field_draft(&mut self, index: &SceneIndex) -> Result<(), String> {
        let Some(selection) = &self.selection else {
            return Ok(());
        };
        let Some(detail) = &selection.detail else {
            return Ok(());
        };
        if detail.changed() {
            self.dispatch(UiAction::Apply(detail.draft_operation()), index, None)?;
        }
        Ok(())
    }

    pub(super) fn has_applied_changes(&self) -> bool {
        self.dirty
    }

    pub(super) fn observed_record(
        &self,
        key: &RecordKey,
    ) -> Result<Option<(Value, &str, &str)>, String> {
        let selection = self
            .selection
            .as_ref()
            .filter(|selection| &selection.key == key)
            .ok_or_else(|| format!("{key} is not selected"))?;
        if selection.pending.is_some() {
            return Ok(None);
        }
        let detail = selection
            .detail
            .as_ref()
            .ok_or("The record could not be opened")?;
        let source = detail.effective().ok_or("The record has no provider")?;
        let value = source
            .operation
            .value
            .clone()
            .ok_or("The effective version is removed")?;
        Ok(Some((
            value,
            source.provider.as_str(),
            source.source.as_ref(),
        )))
    }

    fn inspector(&self, key: &RecordKey) -> Result<Option<&RecordDetail>, String> {
        let selection = self
            .selection
            .as_ref()
            .filter(|selection| &selection.key == key)
            .ok_or_else(|| format!("{key} is not selected"))?;
        if selection.pending.is_some() {
            return Ok(None);
        }
        Ok(Some(
            selection
                .detail
                .as_ref()
                .ok_or("The record could not be opened")?,
        ))
    }

    pub(super) fn selection_ready(&self, key: &RecordKey) -> Result<bool, String> {
        Ok(self.inspector(key)?.is_some())
    }

    pub(super) fn observed_inspector(
        &self,
        key: &RecordKey,
    ) -> Result<Option<(Value, &PackageId)>, String> {
        let Some(detail) = self.inspector(key)? else {
            return Ok(None);
        };
        let source = detail.source().ok_or("The record has no provider")?;
        Ok(Some((detail.draft_value()?, &source.provider)))
    }

    pub(super) fn observed_versions(&self, key: &RecordKey) -> Result<Option<Value>, String> {
        if self.comparison_view(key).is_none() {
            return Err("The comparison for the selected record is closed".into());
        }
        let Some(detail) = self.inspector(key)? else {
            return Ok(None);
        };
        let table = self
            .selection
            .as_ref()
            .and_then(|selection| selection.comparison.as_ref())
            .ok_or("The comparison has no columns")?;
        let columns: Vec<_> = table.columns.iter().map(|column| {
            let version = column.version.map(|index| &detail.versions[index]);
            serde_json::json!({
                "provider": column.provider,
                "operation": version.map(|version| version.operation.op),
                "schema_version": version.map(|version| version.operation.version),
                "source": version.map(|version| version.source.as_ref()),
                "fields": version.and_then(|version| version.operation.value.as_ref()),
                "effective": detail.effective().is_some_and(|version| version.provider == column.provider),
                "active": self.target_id().as_ref() == Some(&column.provider),
            })
        }).collect();
        Ok(Some(serde_json::json!(columns)))
    }

    pub(super) fn apply_selected(
        &mut self,
        index: &SceneIndex,
        mod_mode: Option<&mut super::mod_target::Mode>,
    ) -> Result<(), String> {
        let detail = self
            .selection
            .as_ref()
            .and_then(|selection| selection.detail.as_ref())
            .ok_or("Open a record before applying changes")?;
        self.dispatch(UiAction::Apply(detail.draft_operation()), index, mod_mode)
    }

    pub(super) fn set_field_draft(
        &mut self,
        key: &RecordKey,
        field: &str,
        value: &Value,
    ) -> Result<bool, String> {
        let selection = self
            .selection
            .as_mut()
            .filter(|selection| &selection.key == key)
            .ok_or_else(|| format!("{key} is not selected"))?;
        if selection.pending.is_some() {
            return Ok(false);
        }
        selection
            .detail
            .as_mut()
            .ok_or("The record could not be opened")?
            .set_field(field, value)?;
        Ok(true)
    }

    pub(super) fn comparison_view(&self, key: &RecordKey) -> Option<&PackageId> {
        (self.comparison_open && self.selected_key().as_ref() == Some(key))
            .then_some(self.viewed_version.as_ref())
            .flatten()
    }

    pub(super) fn status(&self) -> &str {
        &self.status
    }
}

fn operation_for<'a>(
    document: &'a PackageDocument,
    key: &RecordKey,
) -> Option<&'a OperationDocument> {
    let index = document
        .records
        .binary_search_by(|row| row.key.cmp(key))
        .ok()?;
    Some(&document.records[index])
}

/// Replay only the user's changed fields onto the new active package's edit source.
fn apply_field_changes(current: &mut Value, original: &Value, edited: Value) {
    if *original == edited {
        return;
    }
    let Value::Object(edited) = edited else {
        *current = edited;
        return;
    };
    let (Some(current), Some(original)) = (current.as_object_mut(), original.as_object()) else {
        *current = Value::Object(edited);
        return;
    };
    for name in original.keys().filter(|name| !edited.contains_key(*name)) {
        current.remove(name);
    }
    for (name, value) in edited {
        match (current.get_mut(&name), original.get(&name)) {
            (Some(current), Some(original)) => apply_field_changes(current, original, value),
            (_, Some(original)) if *original == value => {}
            _ => {
                current.insert(name, value);
            }
        }
    }
}

fn show_interchange(
    ui: &mut egui::Ui,
    workspace: &mut Workspace,
    busy: bool,
    action: &mut Option<UiAction>,
) {
    ui.collapsing("KDL import and export", |ui| {
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal(|ui| {
                if ui.button("Export selected").clicked()
                    && let Some(selection) = &workspace.selection
                    && let Some(detail) = &selection.detail
                {
                    *action = Some(UiAction::Export(detail.draft_operation()));
                }
                egui::ComboBox::from_id_salt("new-record-type")
                    .selected_text(if workspace.type_input.is_empty() {
                        "Record type"
                    } else {
                        &workspace.type_input
                    })
                    .show_ui(ui, |ui| {
                        for schema in workspace
                            .registry
                            .descriptors()
                            .filter(|schema| matches!(schema.kind, SchemaKind::Record { .. }))
                        {
                            ui.selectable_value(
                                &mut workspace.type_input,
                                schema.id.to_string(),
                                schema.id.as_ref(),
                            );
                        }
                    });
                if ui
                    .add_enabled(
                        !workspace.type_input.is_empty(),
                        egui::Button::new("New draft"),
                    )
                    .clicked()
                {
                    *action = Some(UiAction::Template);
                }
            });
            ui.add(
                egui::TextEdit::multiline(&mut workspace.kdl_input)
                    .code_editor()
                    .desired_rows(6),
            );
            if ui
                .add_enabled(
                    !workspace.kdl_input.is_empty(),
                    egui::Button::new("Apply KDL preview"),
                )
                .clicked()
            {
                *action = Some(UiAction::Import);
            }
        });
    });
}

fn show_detail(
    ui: &mut egui::Ui,
    detail: &mut RecordDetail,
    active: Option<&PackageId>,
    snapshot: &mundus_records::Snapshot,
    applied_draft: bool,
    busy: bool,
    action: &mut Option<UiAction>,
) {
    let Some(source) = detail.source() else {
        ui.label("Missing record");
        return;
    };
    let effective = detail
        .effective()
        .expect("selected source has a profile outcome");
    let operation = source.operation.op;
    let first_override = active.is_some_and(|active| active != &source.provider);
    if let Some(editor_id) = &source.operation.editor_id {
        ui.label(editor_id);
    }
    ui.label(format!(
        "{} v{}",
        source.operation.schema, source.operation.version
    ));
    ui.horizontal_wrapped(|ui| {
        ui.label(format!(
            "Version {} · in profile {}",
            source.provider, effective.provider
        ));
        let count = detail.versions.len() + usize::from(first_override);
        if ui.button(format!("Compare ({count})")).clicked() {
            *action = Some(UiAction::Compare);
        }
    });
    if let Some(active) = active.filter(|_| first_override) {
        ui.label(format!("No operation in {active}"));
        if operation == Operation::Put {
            ui.label(format!(
                "The first override uses {} as its source.",
                source.provider
            ));
        }
    }
    if effective.operation.op == Operation::Remove && operation != Operation::Remove {
        ui.label("Removed in profile");
    }
    ui.collapsing("Provenance", |ui| {
        for version in &detail.versions {
            ui.label(format!(
                "{} · release {} · {:?} · {}",
                version.provider, version.release, version.operation.op, version.source
            ));
        }
    });
    if operation == Operation::Remove {
        ui.label("Remove · no record body");
        return;
    }
    let edited = detail.changed();
    ui.add_enabled_ui(!busy, |ui| {
        if let Some(fields) = &mut detail.fields {
            for field in fields {
                field.show(ui);
            }
        }
        if !detail.components.is_empty() {
            ui.collapsing("Inline components", |ui| {
                for component in &mut detail.components {
                    component.show(ui);
                }
            });
        }
        if !detail.references.is_empty() {
            ui.collapsing("Record links", |ui| {
                for link in &detail.references {
                    let availability = match snapshot.outcome(&link.target) {
                        Lookup::Found(_) => "",
                        Lookup::Removed(_) => " · target removed",
                        Lookup::Missing => " · target missing",
                    };
                    if ui
                        .small_button(format!(
                            "{} → {} ({}){availability}",
                            link.path, link.target, link.target_schema
                        ))
                        .clicked()
                    {
                        *action = Some(UiAction::Select(link.target.clone()));
                    }
                }
            });
        }
    });
    let edited = edited || detail.changed();
    if edited {
        ui.label("Draft · unapplied field edits");
    } else if applied_draft {
        ui.label("Draft · unsaved mod changes");
    }
    let label = if first_override {
        "Apply first override"
    } else {
        "Apply preview"
    };
    if ui
        .add_enabled(edited && !busy, egui::Button::new(label))
        .clicked()
    {
        *action = Some(UiAction::Apply(detail.draft_operation()));
    }
}
