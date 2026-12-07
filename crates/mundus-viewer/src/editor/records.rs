use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

#[cfg(feature = "render-debug")]
use std::borrow::Cow;

use bevy::{
    prelude::*,
    tasks::{IoTaskPool, Task, block_on, poll_once},
};
use bevy_egui::{EguiContext, EguiContexts, egui};
use mundus_cook::{
    records::installation::{
        InstalledProfile, ModTarget, ProfileDraft, RecordTarget, RecordsReceipts,
        StagedRecordTarget,
    },
    resources::{AcceptedSource, PreparedResources},
};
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

use super::{
    Editor,
    mod_target::{
        PendingEdit,
        proof::{DetachedWidgets, Widget, Widgets},
    },
    workbench::{
        self, Tab,
        records_window::{RecordsContext, RecordsWindow, RecordsWindowCommand},
    },
};
use crate::{
    Pilot, SceneIndex, geometry::MeshStream, records_host::SessionRecords, stream::Stream,
    texture::TextureStream,
};

mod carry;
mod catalog;
mod changes;
mod commands;
mod comparison;
mod draft;
mod pinned_grid;
mod placement_records;
mod placement_view;
mod placements;
mod workspace_view;
pub(crate) use placement_view::PlacementGesture;
pub(crate) use placement_view::{
    HostGrant, PlacementPointer, placement_pointer, update_placement_preview,
};
pub(in crate::editor) use placements::EditCommand;
pub(crate) mod proof;
#[cfg(test)]
mod tests;
pub(crate) use carry::Carry;
use commands::CopyCommand;
pub(super) use commands::{CellEdit, CopyDestination};
pub(super) use draft::FieldPath;
use draft::{DraftFields, RecordDetail};

#[cfg(feature = "render-debug")]
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum GeometryPlacement<'a> {
    Keyed {
        key: Cow<'a, PlacementKey>,
    },
    Published {
        id: Cow<'a, str>,
        page: Option<mundus_world::PlacementPageId>,
    },
    Preview {
        key: Cow<'a, PlacementKey>,
        target: Cow<'a, PackageId>,
        source: Cow<'a, PackageId>,
    },
}

#[cfg(feature = "render-debug")]
impl GeometryPlacement<'_> {
    pub(crate) fn key(&self) -> Option<&PlacementKey> {
        match self {
            Self::Keyed { key } | Self::Preview { key, .. } => Some(key.as_ref()),
            Self::Published { .. } => None,
        }
    }

    pub(crate) fn into_owned(self) -> GeometryPlacement<'static> {
        match self {
            Self::Keyed { key } => GeometryPlacement::Keyed {
                key: Cow::Owned(key.into_owned()),
            },
            Self::Published { id, page } => GeometryPlacement::Published {
                id: Cow::Owned(id.into_owned()),
                page,
            },
            Self::Preview { key, target, source } => GeometryPlacement::Preview {
                key: Cow::Owned(key.into_owned()),
                target: Cow::Owned(target.into_owned()),
                source: Cow::Owned(source.into_owned()),
            },
        }
    }
}

#[derive(Resource)]
pub(crate) struct Workspace {
    base: Arc<RecordStore>,
    visible: Arc<RecordStore>,
    registry: Arc<Registry>,
    active: Option<PackageId>,
    packages: BTreeMap<PackageId, PackageEdit>,
    installed: Option<InstalledTargets>,
    save_selection: Option<SaveSelection>,
    copy_command: Option<CopyCommand>,
    cell: Option<CellEdit>,
    field_drafts: BTreeMap<(Option<PackageId>, RecordKey), DraftFields>,
    assets: Arc<Vfs>,
    resource_inputs: Option<ResourceInputs>,
    open_profile: Arc<dyn Fn() -> Result<Arc<RecordStore>, StorageError> + Send + Sync>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    generation: u64,
    transaction: Option<Task<Finished>>,
    selection: Option<Selection>,
    key_input: String,
    search_matches: Vec<RecordKey>,
    comparison_open: bool,
    records_view: workspace_view::View,
    viewed_version: Option<PackageId>,
    differences_only: bool,
    placement_input: String,
    placement_selection: Option<PlacementSelection>,
    placement_browser: Option<placements::Browser>,
    type_input: String,
    kdl_input: String,
    status: String,
    dirty: bool,
}

#[derive(Clone)]
struct PackageEdit {
    writable: Arc<WritablePackage>,
    target: Option<Arc<ModTarget>>,
    document: Arc<PackageDocument>,
    changed_records: Arc<BTreeSet<RecordKey>>,
    dirty: bool,
}

impl PackageEdit {
    fn new(writable: WritablePackage, target: Option<Arc<ModTarget>>) -> Self {
        Self {
            document: Arc::new(writable.document().clone()),
            writable: Arc::new(writable),
            target,
            changed_records: Arc::default(),
            dirty: false,
        }
    }

    fn dirty(&self) -> bool {
        self.dirty
    }

    fn record_dirty(&self, key: &RecordKey) -> bool {
        self.changed_records.contains(key)
    }

    fn set_document(&mut self, document: PackageDocument, edited: Option<&RecordKey>) {
        let saved = self.writable.document();
        self.dirty = document != *saved;
        if let Some(key) = edited {
            let changed = Arc::make_mut(&mut self.changed_records);
            if operation_for(saved, key) == operation_for(&document, key) {
                changed.remove(key);
            } else {
                changed.insert(key.clone());
            }
        } else {
            // Continuations can restore many changed records in a single document.
            self.changed_records = Arc::new(
                saved
                    .records
                    .iter()
                    .filter(|row| operation_for(&document, &row.key).is_none())
                    .chain(
                        document
                            .records
                            .iter()
                            .filter(|row| operation_for(saved, &row.key) != Some(row)),
                    )
                    .map(|row| row.key.clone())
                    .collect(),
            );
        }
        self.document = Arc::new(document);
    }
}

#[derive(Clone)]
pub(crate) struct InstalledTargets {
    disk: ProfileDraft,
    session: InstalledProfile,
    available: Arc<BTreeMap<PackageId, RecordTarget>>,
    receipts: RecordsReceipts,
    retained_folders: Vec<PathBuf>,
}

impl InstalledTargets {
    pub(crate) fn new(
        disk: ProfileDraft,
        session: InstalledProfile,
        available: BTreeMap<PackageId, RecordTarget>,
        receipts: RecordsReceipts,
    ) -> Self {
        Self {
            disk,
            session,
            available: Arc::new(available),
            receipts,
            retained_folders: Vec::new(),
        }
    }
}

#[derive(Default)]
struct SaveSelection {
    selected: BTreeSet<PackageId>,
    results: BTreeMap<PackageId, Result<(), String>>,
}

struct SaveResult {
    package: PackageId,
    result: Result<WritablePackage, String>,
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
    id: String,
    page: Option<mundus_world::PlacementPageId>,
    identity: Option<(PlacementKey, PackageId)>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Edit {
    package: PackageId,
    after: OperationDocument,
    before: Option<OperationDocument>,
    allocate: bool,
}

enum Action {
    Apply(Box<Edit>),
    Copy {
        edit: Box<Edit>,
        folder: Option<PathBuf>,
    },
    Undo,
    Redo,
}

struct Preview {
    action: Action,
    selected_before: Option<RecordKey>,
    package: PackageEdit,
    staged_target: Option<StagedRecordTarget>,
    visible: Arc<RecordStore>,
    surfaces: Option<Arc<NativeWorld>>,
    resources: Option<(Arc<PreparedResources>, Arc<ResourceBindings>)>,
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
    Save(Vec<SaveResult>),
}

impl Workspace {
    pub(crate) fn set_prepared_assets(&mut self, assets: Arc<Vfs>) {
        self.assets = assets;
    }

    pub(crate) fn set_resource_inputs(&mut self, inputs: ResourceInputs) {
        self.resource_inputs = Some(inputs);
    }

    pub(super) fn prepared_resources(&self) -> Option<&Arc<PreparedResources>> {
        self.resource_inputs
            .as_ref()
            .map(|inputs| &inputs.resources)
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
        workspace.set_initial_target(writable, None);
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
        workspace.set_initial_target(writable, Some(target));
        workspace
    }

    pub(crate) fn viewing(base: Arc<RecordStore>, assets: Arc<Vfs>) -> Self {
        Self {
            registry: base.shared_registry(),
            visible: base.clone(),
            base,
            active: None,
            packages: BTreeMap::new(),
            installed: None,
            save_selection: None,
            copy_command: None,
            cell: None,
            field_drafts: BTreeMap::new(),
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
            records_view: workspace_view::View::default(),
            viewed_version: None,
            differences_only: false,
            placement_input: String::new(),
            placement_selection: None,
            placement_browser: None,
            type_input: String::new(),
            kdl_input: String::new(),
            status: String::new(),
            dirty: false,
        }
    }

    pub(crate) fn visible(&self) -> Arc<RecordStore> {
        self.visible.clone()
    }

    pub(crate) fn configure_installed(&mut self, installed: Option<InstalledTargets>) {
        self.installed = installed;
    }

    fn set_initial_target(&mut self, writable: WritablePackage, target: Option<Arc<ModTarget>>) {
        let id = writable.document().id.clone();
        self.active = Some(id.clone());
        self.packages.insert(id, PackageEdit::new(writable, target));
    }

    pub(crate) fn target_id(&self) -> Option<PackageId> {
        self.active.clone()
    }

    fn active_package(&self) -> Option<&PackageEdit> {
        self.active.as_ref().and_then(|id| self.packages.get(id))
    }

    fn can_write(&self, id: &PackageId) -> bool {
        self.packages.contains_key(id)
            || self
                .installed
                .as_ref()
                .is_some_and(|targets| targets.available.contains_key(id))
    }

    fn is_record_dirty(&self, id: &PackageId, key: &RecordKey) -> bool {
        self.packages
            .get(id)
            .is_some_and(|edit| edit.record_dirty(key))
    }

    pub(super) fn selected_key(&self) -> Option<RecordKey> {
        self.selection
            .as_ref()
            .map(|selection| selection.key.clone())
    }

    pub(super) fn active_dirty(&self) -> bool {
        self.active_package().is_some_and(PackageEdit::dirty) || self.active_field_draft()
    }

    pub(super) fn active_field_draft(&self) -> bool {
        self.field_drafts
            .iter()
            .any(|((id, _), fields)| id == &self.active && fields.changed())
            || self
                .selection
                .as_ref()
                .and_then(|selection| selection.detail.as_ref())
                .is_some_and(RecordDetail::changed)
    }

    pub(super) fn revision(&self) -> u64 {
        self.generation
    }

    pub(super) fn has_field_draft(&self) -> bool {
        self.unapplied_fields().next().is_some()
    }

    fn stash_inspector(&mut self) {
        if let Some(selection) = &mut self.selection
            && let Some(detail) = &mut selection.detail
        {
            let identity = (self.active.clone(), selection.key.clone());
            let draft = std::mem::take(&mut detail.draft);
            if draft.changed() {
                self.field_drafts.insert(identity, draft);
            }
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.transaction.is_some()
            || self
                .placement_browser
                .as_ref()
                .is_some_and(placements::Browser::editing_placement)
    }

    pub(crate) fn placement_pointer_captured(&self) -> bool {
        self.placement_browser
            .as_ref()
            .is_some_and(placements::Browser::moving_placement)
    }

    pub(in crate::editor) fn placement_rebase(&self) -> bool {
        self.placement_browser
            .as_ref()
            .is_some_and(|browser| browser.edit.carry.rebase())
    }

    pub(in crate::editor) fn placement_refresh_pending(&self) -> bool {
        self.placement_browser
            .as_ref()
            .is_some_and(|browser| browser.edit.refresh)
    }

    pub(in crate::editor) fn take_placement_refresh(&mut self) {
        if let Some(browser) = &mut self.placement_browser {
            browser.edit.refresh = false;
        }
    }

    pub(in crate::editor) fn placement_status(&self) -> Option<&str> {
        self.placement_browser.as_ref()?.edit.status.as_deref()
    }

    pub(in crate::editor) fn placement_edit(
        &mut self,
        command: placements::EditCommand,
        pilot: &mut Pilot,
        index: &SceneIndex,
        budget: u64,
    ) -> Result<(), String> {
        let active = self.active.clone().ok_or("Choose a writable active mod.")?;
        let writer = self
            .active_package()
            .and_then(|package| package.target.clone());
        let browser = self
            .placement_browser
            .as_mut()
            .ok_or("No installed Placement workspace.")?;
        browser.edit_command(command, &active, writer, pilot, index, budget)
    }

    pub(super) fn has_target(&self) -> bool {
        self.active.is_some()
    }

    fn document(&self) -> Result<&Arc<PackageDocument>, String> {
        self.active_package()
            .map(|package| &package.document)
            .ok_or_else(|| "Choose an active mod first".into())
    }

    pub(crate) fn install_placement_history(
        &mut self,
        history: mundus_cook::placement_input::PlacementHistory,
        carry: Option<placements::Carry>,
    ) {
        self.placement_browser = Some(placements::Browser::new(history, carry));
        self.records_view.catalog.invalidate();
        if let Some(key) = self
            .records_view
            .placement
            .as_ref()
            .map(|selection| selection.key.clone())
        {
            self.select_placement_for_records(key);
        }
    }

    pub(super) fn placement_selection_revision(&self) -> Option<u64> {
        self.placement_browser
            .as_ref()
            .map(placements::Browser::revision)
    }

    pub(crate) fn poll_placement_lookup(
        &mut self,
        stream: &Stream,
        memory: &crate::memory::Memory,
    ) {
        if let Some(browser) = &mut self.placement_browser {
            browser.poll(stream, memory, self.visible.snapshot());
        }
    }

    pub(crate) fn placement_observation(&self, key: &PlacementKey) -> Option<Value> {
        self.placement_browser
            .as_ref()?
            .observation(key, self.active.as_ref())
    }

    pub(super) fn listed_placement(&self, key: &PlacementKey) -> bool {
        self.placement_browser
            .as_ref()
            .is_some_and(|browser| browser.listed(self.active.as_ref(), key))
    }

    pub(crate) fn search_placement(&mut self, query: String) {
        self.dispatch_placement(placements::Action::Search(query));
    }

    fn dispatch_placement(&mut self, action: placements::Action) {
        let Some(browser) = &mut self.placement_browser else {
            return;
        };
        let comparing = matches!(action, placements::Action::Compare);
        let placement = comparing.then(|| browser.key().cloned()).flatten();
        if let Some(key) = browser.dispatch(action) {
            self.select(key);
            self.comparison_open = true;
        } else if comparing {
            self.comparison_open = false;
            if let Some(key) = placement {
                self.select_placement_for_records(key);
            }
        }
    }

    pub(super) fn select_placement(
        &mut self,
        space: &str,
        id: &str,
        identity: Option<(&PlacementKey, &PackageId)>,
        page: Option<mundus_world::PlacementPageId>,
    ) {
        id.clone_into(&mut self.placement_input);
        if let Some(browser) = &mut self.placement_browser {
            match identity {
                Some((key, _)) => browser.select(key.clone()),
                None => browser.select_local(),
            }
        }
        self.placement_selection = Some(PlacementSelection {
            space: space.to_owned(),
            id: id.to_owned(),
            page,
            identity: identity.map(|(key, provider)| (key.clone(), provider.clone())),
        });
        self.status.clear();
    }

    pub(super) fn outline_placement(
        &self,
        space: &str,
    ) -> Option<crate::stream::OutlinePlacement<'_>> {
        if let Some(browser) = &self.placement_browser {
            if browser.viewing_placement_edit(self.active.as_ref()) {
                return Some(crate::stream::OutlinePlacement::Preview);
            }
            if browser.has_selection() {
                return browser.outline_placement(space);
            }
        }
        self.placement_selection
            .as_ref()
            .filter(|selection| selection.space == space && selection.identity.is_none())
            .map(|selection| crate::stream::OutlinePlacement::Published {
                id: &selection.id,
                page: selection.page,
            })
    }

    pub(super) fn selection_bounds(
        &self,
        space: &str,
        index: &SceneIndex,
        stream: &Stream,
    ) -> Option<[Vec3; 2]> {
        let placement = self.outline_placement(space)?;
        match placement {
            crate::stream::OutlinePlacement::Preview => {
                let bounds = self.placement_browser.as_ref()?.preview_bounds(
                    self.active.as_ref(),
                    &index.0,
                    space,
                )?;
                Some([bounds.min.into(), bounds.max.into()])
            }
            _ => stream.selection_bounds(space, placement),
        }
    }

    #[cfg(feature = "render-debug")]
    pub(crate) fn select_diagnostic_placement(&mut self, key: PlacementKey) {
        if let Some(browser) = &mut self.placement_browser {
            browser.select(key);
        }
    }

    #[cfg(feature = "render-debug")]
    pub(crate) fn geometry_placement(&self, space: &str) -> Option<GeometryPlacement<'_>> {
        if let Some(browser) = &self.placement_browser
            && let Some(key) = browser.key()
        {
            let key = Cow::Borrowed(key);
            return Some(match browser.editing_version(self.active.as_ref()) {
                Some((target, source, ..)) => GeometryPlacement::Preview {
                    key,
                    target: Cow::Borrowed(target),
                    source: Cow::Borrowed(source),
                },
                None => GeometryPlacement::Keyed { key },
            });
        }
        if let Some((key, _)) = self
            .placement_selection
            .as_ref()
            .and_then(|selection| selection.identity.as_ref())
        {
            return Some(GeometryPlacement::Keyed {
                key: Cow::Borrowed(key),
            });
        }
        let crate::stream::OutlinePlacement::Published { id, page } = self.outline_placement(space)?
        else {
            return None;
        };
        Some(GeometryPlacement::Published {
            id: Cow::Borrowed(id),
            page,
        })
    }

    pub(crate) fn outline_lookup_pending(&self) -> bool {
        self.placement_browser.as_ref().is_some_and(|browser| {
            !browser.viewing_placement_edit(self.active.as_ref())
                && browser.outline_lookup_pending()
        })
    }

    pub(crate) fn select(&mut self, key: RecordKey) {
        self.records_view.placement = None;
        self.open_detail(key);
    }

    fn open_detail(&mut self, key: RecordKey) {
        self.stash_inspector();
        self.field_drafts.retain(|_, draft| draft.changed());
        if self.installed.is_some() {
            self.comparison_open = true;
        }
        if self.selected_key().as_ref() != Some(&key) {
            self.comparison_open = self.installed.is_some();
            self.records_view.history = comparison::HistoryView::default();
            self.viewed_version = None;
            self.cell = None;
        }
        self.key_input = key.to_string();
        self.search_matches.clear();
        let store = self.visible.clone();
        let requested = key.clone();
        let target = self.target_id();
        let applied_draft = target
            .as_ref()
            .is_some_and(|id| self.is_record_dirty(id, &key));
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
        let target = self.target_id().ok_or("Choose an active mod first")?;
        self.preview_operation_for(index, target, after)
    }

    fn preview_operation_for(
        &mut self,
        index: &SceneIndex,
        package: PackageId,
        after: OperationDocument,
    ) -> Result<(), String> {
        if !self.can_write(&package) {
            return Err(format!("{package} is read only"));
        }
        self.prepare(
            index,
            Action::Apply(Box::new(Edit {
                package,
                before: None,
                after,
                allocate: false,
            })),
        )
    }

    fn validate_operation(
        visible: &RecordStore,
        document: &PackageDocument,
        after: &OperationDocument,
    ) -> Result<(), String> {
        match visible.snapshot().outcome(&after.key) {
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
        Ok(())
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

    fn prepare(&mut self, index: &SceneIndex, mut action: Action) -> Result<(), String> {
        if self.transaction.is_some() {
            return Err("A records transaction is in progress".into());
        }
        let (edit, next) = match &action {
            Action::Apply(edit) | Action::Copy { edit, .. } => (edit.as_ref(), Some(&edit.after)),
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
        let target = edit.package.clone();
        let package = self.packages.get(&target).cloned();
        let installed = self.installed.clone();
        let base = self.visible.clone();
        let registry = self.registry.clone();
        let assets = self.assets.clone();
        let resource_inputs = self.resource_inputs.clone();
        let world = index.0.clone();
        let generation = self.generation;
        let selected_before = self.selected_key();
        self.status = "Preparing record preview".into();
        self.transaction = Some(IoTaskPool::get().spawn(async move {
            let result = (|| {
                let (mut package, staged_target) = match (&action, package) {
                    (Action::Copy { folder: Some(folder), .. }, _) => {
                        let installed = installed.ok_or("New mods require an installed profile")?;
                        let (staged, writer, writable) = StagedRecordTarget::prepare(
                            folder,
                            target.clone(),
                            installed.disk,
                            installed.session,
                            registry.clone(),
                            installed.receipts,
                        ).map_err(|error| error.to_string())?;
                        (PackageEdit::new(writable, Some(writer)), Some(staged))
                    }
                    (_, Some(package)) => (package, None),
                    (_, None) => {
                        let installed = installed.ok_or("Choose an active mod first")?;
                        let entry = installed.available.get(&target).ok_or("Destination is read only")?;
                        let (writer, writable) = entry.open(installed.disk, installed.session, registry.clone(), installed.receipts)
                            .map_err(|error| error.to_string())?;
                        (PackageEdit::new(writable, Some(Arc::new(writer))), None)
                    }
                };
                let mut next = next;
                if let Action::Apply(edit) | Action::Copy { edit, .. } = &mut action {
                    if edit.allocate {
                        if package.document.ledger.exhausted() {
                            return Err(format!("{} has exhausted its local ID range", package.document.id));
                        }
                        edit.after.key = RecordKey::new(target.clone(), package.document.ledger.next());
                        next = Some(edit.after.clone());
                    }
                    Self::validate_operation(&base, &package.document, &edit.after)?;
                    edit.before = operation_for(&package.document, &edit.after.key).cloned();
                }
                let key = next.as_ref().map_or(key, |operation| operation.key.clone());
                let mut document = (*package.document).clone();
                if key.origin() == &document.id
                    && key.local() == document.ledger.next()
                    && !document.ledger.exhausted()
                    && operation == Some(Operation::Put)
                {
                    document.allocate_key().map_err(|error| error.to_string())?;
                }
                let mut requires = package.writable.document().requires.clone();
                document.records.retain(|entry| entry.key != key);
                document.records.extend(next);
                document.records.sort_by(|a, b| a.key.cmp(&b.key));
                for entry in &document.records {
                    for (id, release) in commands::required_packages(&base, &document.id, entry)? {
                        requires.entry(id).or_insert(release);
                    }
                }
                document.requires = requires;
                let visible = Arc::new(
                    if package.target.is_some() {
                        base.with_writable_source(&document, Arc::from(package.writable.path().display().to_string()))
                    } else {
                        base.with_writable(&document, &registry)
                    }.map_err(|error| error.to_string())?,
                );
                for entry in &document.records {
                    if operation_for(package.writable.document(), &entry.key) != Some(entry) {
                        visible.validate_version(&entry.key, &document.id).map_err(|error| error.to_string())?;
                    }
                }
                let effective_change = (resource_change || surface_change) &&
                    effective_record_changed(&base, &visible, &key).map_err(|error| error.to_string())?;
                let resources = if resource_change && effective_change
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
                let surfaces = if surface_change && effective_change {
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
                package.set_document(document, Some(&key));
                Ok(Work::Preview(Box::new(Preview {
                    action,
                    selected_before,
                    package,
                    staged_target,
                    visible,
                    surfaces,
                    resources,
                })))
            })();
            Finished { generation, result }
        }));
        Ok(())
    }

    pub(super) fn save(&mut self) -> Result<(), String> {
        let target = self.target_id().ok_or("Choose an active mod first")?;
        self.save_packages(BTreeSet::from([target]))
    }

    fn unapplied_fields(
        &self,
    ) -> impl Iterator<Item = (Option<&PackageId>, &RecordKey, &DraftFields)> {
        let current = self.selection.as_ref().and_then(|selection| {
            let fields = &selection.detail.as_ref()?.draft;
            Some((self.active.as_ref(), &selection.key, fields))
        });
        self.field_drafts
            .iter()
            .map(|((owner, key), fields)| (owner.as_ref(), key, fields))
            .chain(current)
            .filter(|(_, _, fields)| fields.changed())
    }

    fn unapplied_packages(&self) -> BTreeSet<PackageId> {
        self.unapplied_fields()
            .filter_map(|(id, _, _)| id.cloned())
            .collect()
    }

    fn save_packages(&mut self, selected: BTreeSet<PackageId>) -> Result<(), String> {
        if self.transaction.is_some() {
            return Err("A records transaction is in progress".into());
        }
        let registry = self.registry.clone();
        let open_profile = self.open_profile.clone();
        let base = self.base.clone();
        let unapplied = self.unapplied_packages();
        let snapshot = self.visible.snapshot();
        let packages: Vec<_> = snapshot
            .load_order()
            .iter()
            .filter_map(|&symbol| snapshot.package(symbol))
            .filter(|id| selected.contains(*id))
            .filter_map(|id| {
                let pending = self
                    .packages
                    .get(id)
                    .filter(|package| package.dirty())
                    .cloned();
                (pending.is_some() || unapplied.contains(id)).then(|| (id.clone(), pending))
            })
            .collect();
        if packages.is_empty() {
            return Err("Select at least one package with applied changes".into());
        }
        let generation = self.generation;
        self.status = "Saving record edits".into();
        self.transaction = Some(IoTaskPool::get().spawn(async move {
            let results = packages.into_iter().map(|(package_id, package)| {
                if unapplied.contains(&package_id) {
                    return SaveResult {
                        package: package_id,
                        result: Err("Apply the unapplied field edits before saving this package".into()),
                    };
                }
                let package = package.expect("selected applied package");
                let document = package.document;
                let save = || {
                    if let Some(target) = package.target {
                        trace!(target: "mundus_record_edit", package = %document.id, "publish installed records");
                        return target.save_records(&package.writable, &document, &registry);
                    }
                    let mut writable = (*package.writable).clone();
                    let predecessor = base.stamp_excluding_package_payload(&document.id)?;
                    writable.save_checked(&document, &registry, || {
                        let current = open_profile().map_err(|error| {
                            StorageError::Invalid(format!("Open records baseline · {error}"))
                        })?;
                        if current.stamp_excluding_package_payload(&document.id)? != predecessor {
                            return Err(StorageError::Invalid(
                                "Records baseline changed. Reopen the editor before saving.".into(),
                            ));
                        }
                        Ok(())
                    })?;
                    Ok(writable)
                };
                SaveResult { package: package_id, result: save().map_err(|error| error.to_string()) }
            }).collect();
            Finished { generation, result: Ok(Work::Save(results)) }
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
            Ok((mut detail, comparison)) => {
                let inspector = (self.active.clone(), selection.key.clone());
                // Unapplied input belongs to the field, not to the old complete
                // Put. Undo/redo may have changed another field while this input
                // remained open in either editor.
                for version in &detail.versions {
                    let identity = (Some(version.provider.clone()), selection.key.clone());
                    if identity == inspector {
                        continue;
                    }
                    if let Some(draft) = self.field_drafts.get_mut(&identity) {
                        let rebase = DraftFields::new(&version.operation, &self.registry).and_then(
                            |mut latest| {
                                latest.restore_inputs(&draft.inputs())?;
                                Ok(latest)
                            },
                        );
                        match rebase {
                            Ok(latest) => *draft = latest,
                            Err(error) => {
                                self.status =
                                    format!("{} · draft retained · {error}", version.provider)
                            }
                        }
                    }
                }
                if let Some(draft) = self.field_drafts.remove(&inspector)
                    && let Err(error) = detail.draft.restore_inputs(&draft.inputs())
                {
                    self.field_drafts.insert(inspector, draft);
                    self.status = format!("Draft retained · {error}");
                }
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

    fn publish_preview_target(&mut self, preview: &mut Preview) -> Result<(), String> {
        let Some(staged) = preview.staged_target.take() else {
            return Ok(());
        };
        let installed = self
            .installed
            .as_mut()
            .ok_or("Missing installed Records targets")?;
        let target = staged.publish().map_err(|error| error.to_string())?;
        Arc::make_mut(&mut installed.available).insert(preview.package.document.id.clone(), target);
        Ok(())
    }

    fn finish_preview(&mut self, preview: Preview) {
        let current = self.selected_key();
        let selected = match &preview.action {
            Action::Apply(edit) | Action::Copy { edit, .. }
                if current == preview.selected_before =>
            {
                Some(edit.after.key.clone())
            }
            _ => current,
        };
        self.stash_inspector();
        if let Action::Apply(edit) | Action::Copy { edit, .. } = &preview.action {
            self.field_drafts
                .remove(&(Some(edit.package.clone()), edit.after.key.clone()));
            // The no-target inspector draft is used only while choosing the first active mod.
            self.field_drafts.remove(&(None, edit.after.key.clone()));
        }
        if matches!(preview.action, Action::Copy { .. }) {
            self.copy_command = None;
        }
        match preview.action {
            Action::Apply(edit) | Action::Copy { edit, .. } => {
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
        let owner = preview.package.document.id.clone();
        self.packages.insert(owner, preview.package);
        self.visible = preview.visible;
        if let Some((resources, bindings)) = preview.resources
            && let Some(inputs) = &mut self.resource_inputs
        {
            inputs.bindings = bindings;
            inputs.resources = resources;
        }
        self.dirty = self.packages.values().any(PackageEdit::dirty);
        self.status = if self.dirty {
            "Record preview applied · unsaved changes".into()
        } else {
            "Preview matches the saved records layer".into()
        };
        if let Some(key) = selected {
            self.open_detail(key);
        }
    }

    pub(super) fn report(&mut self, result: Result<(), String>) {
        if let Err(error) = result {
            self.status = error;
        }
    }

    fn finish_save(&mut self, results: Vec<SaveResult>) {
        let mut saved = 0;
        let mut failed = 0;
        for outcome in results {
            let id = outcome.package;
            let result = match outcome.result {
                Ok(writable) => {
                    let introduces_key = |edit: &Edit| {
                        edit.package == id
                            && edit.before.is_none()
                            && edit.after.key.origin() == &id
                    };
                    if let Some(position) = self.undo.iter().rposition(introduces_key) {
                        let mut position = position + 1;
                        self.undo.retain(|edit| {
                            let keep = edit.package != id || position == 0;
                            position = position.saturating_sub(1);
                            keep
                        });
                    }
                    if let Some(position) = self.redo.iter().rposition(introduces_key) {
                        let mut position = position + 1;
                        self.redo.retain(|edit| {
                            let keep = edit.package != id || position == 0;
                            position = position.saturating_sub(1);
                            keep
                        });
                    }
                    let package = self
                        .packages
                        .get_mut(&id)
                        .expect("known publication target");
                    package.document = Arc::new(writable.document().clone());
                    package.writable = Arc::new(writable);
                    package.changed_records = Arc::default();
                    package.dirty = false;
                    if self.active.as_ref() == Some(&id)
                        && let Some(selection) = &mut self.selection
                    {
                        selection.applied_draft = false;
                    }
                    saved += 1;
                    Ok(())
                }
                Err(error) => {
                    failed += 1;
                    Err(error)
                }
            };
            if let Some(selection) = &mut self.save_selection {
                if result.is_ok() {
                    selection.selected.remove(&id);
                }
                selection.results.insert(id, result.clone());
            }
            if let Err(error) = result {
                self.status = error;
            }
        }
        self.dirty = self.packages.values().any(PackageEdit::dirty);
        if failed == 0 {
            self.status = "Saved record edits".into();
        } else if saved > 0 {
            self.status = format!("Saved {saved} · failed {failed} · {}", self.status);
        }
    }
}

pub(crate) fn poll(
    workspace: Option<ResMut<Workspace>>,
    session: Option<ResMut<SessionRecords>>,
    mut index: ResMut<SceneIndex>,
    mut stream: ResMut<Stream>,
    mut textures: ResMut<TextureStream>,
    mut meshes: ResMut<MeshStream>,
    memory: Option<Res<crate::memory::Memory>>,
) {
    let (Some(mut workspace), Some(mut session)) = (workspace, session) else {
        return;
    };
    workspace.poll_selection();
    if let Some(memory) = memory {
        workspace.poll_placement_lookup(&stream, &memory);
    }
    if let Some(browser) = &mut workspace.placement_browser {
        browser.poll_placement_save();
    }
    let Some(finished) = workspace.take_transaction() else {
        return;
    };
    if finished.generation != workspace.generation {
        return;
    }
    match finished.result {
        Ok(Work::Preview(mut preview)) => {
            if let Err(error) = workspace.publish_preview_target(&mut preview) {
                workspace.status = error;
                return;
            }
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

fn selected_asset_source<'a>(
    resources: Option<&'a PreparedResources>,
    key: &RecordKey,
) -> Option<&'a AcceptedSource> {
    resources?
        .selections()
        .get(key)
        .map(|selection| &selection.source)
}

fn show_asset_source(ui: &mut egui::Ui, source: &AcceptedSource) -> egui::Response {
    let path = &source.path;
    let label = match &source.provider {
        Some(provider) => format!("Profile asset file  /  {provider}  /  {path}"),
        None => format!("Profile asset file  /  {path}"),
    };
    ui.add(egui::Label::new(&label).truncate())
        .on_hover_text(label)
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
    FollowReference(RecordKey),
    OpenRecord(String),
    Compare,
    ViewVersion(PackageId),
    SelectCell(CellEdit),
    ApplyCell,
    OpenCopy(commands::CopyKind),
    Copy(commands::CopyDestination),
    SaveSelected,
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
    mut widgets: Option<ResMut<Widgets>>,
    editor: Option<Res<Editor>>,
    stream: Res<Stream>,
    mut pilot: ResMut<Pilot>,
    index: Res<SceneIndex>,
    budget: Option<Res<placement_view::HostGrant>>,
    viewport_layout: super::workbench::UiViewport,
    mut layout: Option<ResMut<workbench::Layout>>,
    mut tab: Option<ResMut<Tab>>,
    terrain: Option<Res<super::terrain::PackageTerrainEditor>>,
    mut records_window: Option<ResMut<RecordsWindow>>,
) -> Result {
    let Some(mut workspace) = workspace else {
        return Ok(());
    };
    let placement_material = editor
        .as_deref()
        .and_then(|editor| selected_material(editor, &pilot.space, &index));
    let context = contexts.ctx_mut()?;
    if let Some(tab) = tab.as_deref_mut()
        && *tab == Tab::Records
        && let Some(window) = records_window.as_deref_mut()
        && let Some(layout) = layout.as_deref_mut()
    {
        if window.detached() {
            workbench::records(context, Some(&viewport_layout), |ui| {
                if ui.button("Focus Records window").clicked() {
                    window.request(RecordsWindowCommand::Focus);
                }
            });
        } else {
            workspace.draw_installed(
                context,
                Some(&viewport_layout),
                layout,
                window,
                tab,
                mod_mode.as_deref_mut(),
                &index,
                widgets.as_deref_mut(),
            );
        }
        return Ok(());
    }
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
    let mut placement_action = None;
    let page = tab.as_deref().copied();
    let show_world = page.is_none_or(|page| page == Tab::World);
    let show_records = page.is_none_or(|page| page == Tab::Records);
    let active = workspace.target_id();
    let installed_snapshot = workspace.visible.clone();
    let show = |ui: &mut egui::Ui| {
        if installed {
            let width = ui.available_width();
            ui.spacing_mut().text_edit_width = (width - 115.).max(60.);
        }
        if let Some(key) = placement_material
            && ui.button("Inspect selected placement material").clicked()
        {
            action = Some(UiAction::Select(key.clone()));
        }
        if editor.is_none() && show_world {
            if let Some(browser) = &mut workspace.placement_browser {
                placement_action = browser.inspector(
                    ui,
                    active.as_ref(),
                    &index.0,
                    installed_snapshot.snapshot(),
                    widgets.as_deref_mut(),
                );
            }
            if let Some(selection) = &workspace.placement_selection
                && selection.identity.is_none()
            {
                ui.strong(&selection.id);
                ui.label(format!("Placement · {}", selection.space));
            }
            let selected_material = match workspace.placement_browser.as_ref() {
                Some(browser) if browser.has_selection() => browser
                    .scene_put(active.as_ref())
                    .and_then(|(_, put)| {
                        mundus_cook::placement_projection::base_alias(&index.0, put).ok()
                    })
                    .and_then(|base| material_for_base(&index, &base)),
                _ => workspace
                    .placement_selection
                    .as_ref()
                    .and_then(|selection| {
                        packed_placement_material(&stream, &selection.space, &selection.id, &index)
                            .flatten()
                    }),
            };
            if let Some(key) = selected_material
                && ui.button("Inspect selected material").clicked()
            {
                action = Some(UiAction::Select(key.clone()));
            }
            ui.collapsing("Find visible material by placement ID", |ui| {
                ui.horizontal(|ui| {
                    let query = ui.add(
                        egui::TextEdit::singleline(&mut workspace.placement_input)
                            .hint_text("Visible placement ID"),
                    );
                    if query.changed() {
                        workspace.placement_selection = None;
                    }
                    if ui.button("Inspect material").clicked()
                        || (query.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter)))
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
            });
        }
        if !show_records {
            if !workspace.status.is_empty() {
                ui.label(&workspace.status);
            }
            return;
        }
        if page.is_some() {
            ui.heading("Records");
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
        if let Some(package) = workspace.active_package() {
            let writable = &package.writable;
            ui.label(format!("Writing to {}", writable.document().id));
            for (id, release) in &package.document.requires {
                if !writable.document().requires.contains_key(id) {
                    ui.label(format!("Adds dependency · {id} release {release}"));
                }
            }
            if package
                .target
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
            if let Some(source) = selected_asset_source(prepared.as_deref(), &selection.key) {
                show_asset_source(ui, source);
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
            let save = ui.add_enabled(
                !busy
                    && (workspace.dirty
                        || (workspace.has_field_draft() && workspace.installed.is_some())),
                egui::Button::new(if workspace.installed.is_some() {
                    "Save packages…"
                } else {
                    "Save records"
                }),
            );
            if let Some(widgets) = &mut widgets {
                widgets.note(Widget::Save, &save, ui.clip_rect());
            }
            if save.clicked() {
                action = Some(UiAction::Save);
            }
        });
        if !workspace.status.is_empty() {
            ui.label(&workspace.status);
        }
    };
    match page {
        None => {
            window.show(context, show);
        }
        Some(Tab::World) => {
            if let Some(layout) = layout.as_deref_mut() {
                workbench::inspector(context, &viewport_layout, layout, Tab::World, show);
            }
        }
        Some(Tab::Records) => {}
        Some(Tab::Changes) => {
            let busy = workspace.busy() || mod_mode.as_ref().is_some_and(|mode| mode.editing());
            workbench::changes(context, &viewport_layout, |ui| {
                ui.heading("Changes");
                ui.label(
                    "Choose the record packages to write to disk. Unchecked drafts stay open.",
                );
                if let Some(mode) = &mod_mode {
                    mode.show_profile_status(ui);
                }
                if workspace
                    .placement_browser
                    .as_ref()
                    .is_some_and(placements::Browser::has_placement_changes)
                    && ui.button("Review placement drafts in World").clicked()
                    && let Some(tab) = tab.as_mut()
                {
                    **tab = Tab::World;
                }
                if terrain
                    .as_deref()
                    .is_some_and(super::terrain::PackageTerrainEditor::dirty)
                    && ui.button("Review edits in Terrain").clicked()
                    && let Some(tab) = tab.as_mut()
                {
                    **tab = Tab::Terrain;
                }
                action = workspace.show_changes(ui, busy, widgets.as_deref_mut());
            });
        }
        Some(Tab::Terrain) => {}
    }
    let compare_width = workbench::view_rect(context, &viewport_layout).map_or_else(
        || (viewport.width() - width - 49.).max(250.),
        |view| (view.width() - 24.).max(160.),
    );
    let compare_height = (viewport.height() * 0.30).clamp(95., 300.);
    if let Some(command) = placement_action {
        let open_records = matches!(
            command,
            placements::Action::OpenBase(_) | placements::Action::Compare
        );
        match command {
            placements::Action::Edit(edit) => {
                if mod_mode.as_ref().is_some_and(|mode| mode.editing()) || workspace.busy() {
                    workspace.status = "Wait for the current edit or save to finish.".into();
                } else {
                    let result = workspace.placement_edit(
                        edit,
                        &mut pilot,
                        &index,
                        budget
                            .as_ref()
                            .map_or_else(mundus_cook::cli_host_budget, |budget| budget.0),
                    );
                    if let Err(error) = result {
                        workspace.status = error;
                    }
                }
            }
            placements::Action::ChooseTarget => {
                if let Some(mode) = mod_mode.as_deref_mut()
                    && let Err(error) = mode.open_picker(None)
                {
                    workspace.status = error;
                }
            }
            command => workspace.dispatch_placement(command),
        }
        if open_records && let Some(tab) = tab.as_deref_mut() {
            open_records_view(tab, records_window.as_deref_mut());
        }
    }
    if page.is_none() && workspace.comparison_open {
        let busy = workspace.busy() || mod_mode.as_ref().is_some_and(|mode| mode.editing());
        let access = workspace.comparison_access();
        let mut column_access =
            |provider: &PackageId| access.get(provider).copied().unwrap_or_default();
        let Workspace {
            visible,
            active,
            selection,
            viewed_version,
            differences_only,
            cell,
            field_drafts,
            ..
        } = &mut *workspace;
        if let Some(selection) = selection
            && let (Some(detail), Some(comparison)) =
                (&mut selection.detail, &mut selection.comparison)
        {
            let mut field = cell.as_ref().and_then(|cell| {
                let draft = if active.as_ref() == Some(&cell.package) {
                    &mut detail.draft
                } else {
                    field_drafts.get_mut(&(Some(cell.package.clone()), cell.key.clone()))?
                };
                draft.field_mut(&cell.field).ok()
            });
            let mut inputs = comparison::Inputs {
                key: &selection.key,
                store: visible,
                versions: &detail.versions,
                viewed: viewed_version.as_ref(),
                access: &mut column_access,
                selected: cell.as_ref(),
                field_input: field.as_deref_mut(),
                busy,
                installed,
                widgets: widgets.as_deref_mut(),
            };
            let (close, command) = comparison.show(
                context,
                differences_only,
                compare_width,
                compare_height,
                &mut inputs,
            );
            if close {
                workspace.comparison_open = false;
            }
            if command.is_some() {
                action = command;
            }
        }
    }
    if page.is_none()
        && let Some(command) = workspace.show_copy(context, widgets.as_deref_mut())
    {
        action = Some(command);
    }
    if page.is_none()
        && let Some(command) = workspace.show_save(context, widgets.as_deref_mut())
    {
        action = Some(command);
    }
    if let Some(action) = action {
        if installed
            && matches!(action, UiAction::Save)
            && let Some(tab) = tab.as_mut()
        {
            **tab = Tab::Changes;
        }
        if matches!(action, UiAction::Select(_) | UiAction::FollowReference(_))
            && let Some(tab) = tab.as_deref_mut()
        {
            open_records_view(tab, records_window.as_deref_mut());
        }
        let result = workspace.dispatch(action, &index, mod_mode.as_deref_mut());
        workspace.report(result);
    }
    Ok(())
}

fn open_records_view(tab: &mut Tab, window: Option<&mut RecordsWindow>) {
    if let Some(window) = window.filter(|window| window.detached()) {
        window.request(RecordsWindowCommand::Focus);
    } else {
        *tab = Tab::Records;
    }
}

fn records_shortcut(
    context: &egui::Context,
    text_focused_at_start: bool,
    undo: bool,
    redo: bool,
) -> Option<UiAction> {
    // TextEdit reads a copy of the input events and may release focus on Enter.
    if text_focused_at_start || context.text_edit_focused() {
        return None;
    }
    context.input_mut(|input| {
        use egui::{Event, Key, Modifiers};
        if !input.focused {
            return None;
        }
        let shortcuts = [
            (
                Modifiers::COMMAND | Modifiers::SHIFT,
                Key::Z,
                redo.then_some(UiAction::Redo),
            ),
            (Modifiers::COMMAND, Key::Y, redo.then_some(UiAction::Redo)),
            (Modifiers::COMMAND, Key::Z, undo.then_some(UiAction::Undo)),
        ];
        for (modifiers, key, action) in shortcuts {
            let Some(action) = action else { continue };
            let events_before = input.events.len();
            input.events.retain(|event| {
                !matches!(event, Event::Key {
                    key: pressed_key,
                    pressed: true,
                    modifiers: pressed_modifiers,
                    ..
                } if *pressed_key == key && pressed_modifiers.matches_exact(modifiers))
            });
            if input.events.len() < events_before {
                return Some(action);
            }
        }
        None
    })
}

pub(crate) fn detached_panel(
    mut context: Single<&mut EguiContext, With<RecordsContext>>,
    mut layout: ResMut<workbench::Layout>,
    mut workspace: ResMut<Workspace>,
    mut window: ResMut<RecordsWindow>,
    mut tab: ResMut<Tab>,
    mut mode: ResMut<super::mod_target::Mode>,
    index: Res<SceneIndex>,
    mut widgets: Option<ResMut<DetachedWidgets>>,
) {
    let widgets = widgets.as_deref_mut().map(|widgets| {
        widgets.0.clear();
        &mut widgets.0
    });
    workspace.draw_installed(
        context.get_mut(),
        None,
        &mut layout,
        &mut window,
        &mut tab,
        Some(&mut mode),
        &index,
        widgets,
    );
}

impl Workspace {
    fn draw_installed(
        &mut self,
        context: &egui::Context,
        viewport: Option<&workbench::UiViewport>,
        layout: &mut workbench::Layout,
        window: &mut RecordsWindow,
        tab: &mut Tab,
        mode: Option<&mut super::mod_target::Mode>,
        index: &SceneIndex,
        mut widgets: Option<&mut Widgets>,
    ) {
        workbench::use_dark_theme(context);
        let text_focused_at_start = context.text_edit_focused();
        let picker_open = mode.as_ref().is_some_and(|mode| mode.has_records_picker());
        let busy = self.busy() || mode.as_ref().is_some_and(|mode| mode.editing());
        let mut action = None;
        workbench::records(context, viewport, |ui| {
            ui.horizontal(|ui| {
                let detached = viewport.is_none();
                let (label, command, widget) = if detached {
                    (
                        "Reattach",
                        RecordsWindowCommand::Attach,
                        Widget::AttachRecords,
                    )
                } else {
                    (
                        "Detach to window",
                        RecordsWindowCommand::Detach,
                        Widget::DetachRecords,
                    )
                };
                let response = ui.button(label);
                if let Some(widgets) = &mut widgets {
                    widgets.note(widget, &response, ui.clip_rect());
                }
                if response.clicked() {
                    window.request(command);
                }
                if detached {
                    layout.menu(ui);
                    if let Some(active) = self.active.as_ref() {
                        ui.label(format!("Active mod · {active}"));
                    }
                }
            });
            let body = egui::Rect::from_min_max(ui.cursor().min, ui.max_rect().max);
            ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
                action = self.show_records_workspace(
                    ui,
                    layout,
                    busy,
                    viewport.is_none(),
                    widgets.as_deref_mut(),
                );
            });
        });
        let dialog_open = self.copy_command.is_some() || picker_open;
        if let Some(copy) = self.show_copy(context, widgets) {
            action = Some(copy);
        }
        if action.is_none() && !busy && !dialog_open && !context.any_popup_open() {
            action = records_shortcut(
                context,
                text_focused_at_start,
                !self.undo.is_empty(),
                !self.redo.is_empty(),
            );
        }
        if let Some(action) = action {
            if matches!(action, UiAction::Save) {
                *tab = Tab::Changes;
            }
            let result = self.dispatch(action, index, mode);
            self.report(result);
        }
    }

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
            UiAction::FollowReference(key) => {
                self.records_view.catalog.reveal_reference(&key);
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
                self.records_view.edit_active = false;
                if let Some(browser) = &mut self.placement_browser {
                    browser.close_comparison();
                }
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
                if self.viewed_version.as_ref() != Some(&provider) {
                    self.cell = None;
                }
                self.viewed_version = Some(provider);
                Ok(())
            }
            UiAction::SelectCell(cell) => self.select_cell(cell),
            UiAction::ApplyCell => self.apply_cell(index),
            UiAction::OpenCopy(kind) => self.open_copy(kind),
            UiAction::Copy(destination) => self.copy(index, destination),
            UiAction::SaveSelected => {
                let selected = self
                    .save_selection
                    .as_ref()
                    .ok_or("Open Changes to select packages first")?
                    .selected
                    .clone();
                self.save_packages(selected)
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
            UiAction::Save if self.installed.is_some() => {
                if self.save_selection.is_none() {
                    self.open_save();
                }
                Ok(())
            }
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

    pub(super) fn choose_save_packages(
        &mut self,
        packages: BTreeSet<PackageId>,
    ) -> Result<(), String> {
        self.save_selection
            .as_mut()
            .ok_or("Open Changes to select packages first")?
            .selected = packages;
        Ok(())
    }

    pub(super) fn save_outcome(&self, id: &PackageId) -> Option<&Result<(), String>> {
        self.save_selection.as_ref()?.results.get(id)
    }

    pub(super) fn status(&self) -> &str {
        &self.status
    }
}

fn effective_record_changed(
    before: &RecordStore,
    after: &RecordStore,
    key: &RecordKey,
) -> Result<bool, StorageError> {
    let before_snapshot = before.snapshot();
    let after_snapshot = after.snapshot();
    Ok(
        match (before_snapshot.outcome(key), after_snapshot.outcome(key)) {
            (Lookup::Found(old), Lookup::Found(new)) => {
                before_snapshot.package(old.provider) != after_snapshot.package(new.provider)
                    || before.body_fingerprint(old)? != after.body_fingerprint(new)?
            }
            (Lookup::Missing | Lookup::Removed(_), Lookup::Missing | Lookup::Removed(_)) => false,
            _ => true,
        },
    )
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
        if let Some(fields) = &mut detail.draft.fields {
            for field in fields {
                field.show(ui);
            }
        }
        if !detail.draft.components.is_empty() {
            ui.collapsing("Inline components", |ui| {
                for component in &mut detail.draft.components {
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
