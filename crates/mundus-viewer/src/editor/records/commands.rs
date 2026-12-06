use std::path::{Component, Path};

use mundus_records::{Operation, storage::RecordVersion};

use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::editor) struct CellEdit {
    pub(in crate::editor) key: RecordKey,
    pub(in crate::editor) package: PackageId,
    pub(in crate::editor) field: FieldPath,
}

#[derive(Clone, Copy)]
pub(in crate::editor) enum CopyKind {
    Field,
    Override,
    NewRecord,
    Patch,
}

pub(in crate::editor) enum CopyDestination {
    Existing {
        package: PackageId,
        first_source: Option<PackageId>,
    },
    New {
        folder: String,
        package: PackageId,
    },
}

pub(super) struct CopyCommand {
    key: RecordKey,
    source: PackageId,
    kind: CopyKind,
    field: Option<FieldPath>,
    destination: Option<PackageId>,
    first_source: Option<PackageId>,
    new_mod: bool,
    folder: String,
    id: String,
}

#[derive(Clone, Copy, Default)]
pub(super) struct ColumnAccess {
    pub(super) writable: bool,
    pub(super) dirty: bool,
}

impl Workspace {
    pub(super) fn comparison_access(&self) -> BTreeMap<PackageId, ColumnAccess> {
        let Some(selection) = &self.selection else {
            return BTreeMap::new();
        };
        let Some(table) = &selection.comparison else {
            return BTreeMap::new();
        };
        table
            .columns
            .iter()
            .map(|column| {
                let id = &column.provider;
                let fields_changed = if self.active.as_ref() == Some(id) {
                    selection.detail.as_ref().is_some_and(RecordDetail::changed)
                } else {
                    self.field_drafts
                        .get(&(Some(id.clone()), selection.key.clone()))
                        .is_some_and(DraftFields::changed)
                };
                (
                    id.clone(),
                    ColumnAccess {
                        writable: self.can_write(id),
                        dirty: fields_changed || self.is_record_dirty(id, &selection.key),
                    },
                )
            })
            .collect()
    }

    fn detail_for(&self, key: &RecordKey) -> Result<&RecordDetail, String> {
        self.inspector(key)?
            .ok_or_else(|| format!("{key} is opening"))
    }

    fn version(&self, key: &RecordKey, provider: &PackageId) -> Result<&RecordVersion, String> {
        self.detail_for(key)?
            .versions
            .iter()
            .find(|version| &version.provider == provider)
            .ok_or_else(|| format!("{provider} has no operation for {key}"))
    }

    pub(in crate::editor) fn select_cell(&mut self, cell: CellEdit) -> Result<(), String> {
        self.field_drafts.retain(|_, draft| draft.changed());
        let version = self.version(&cell.key, &cell.package)?;
        if version.operation.op != Operation::Put {
            return Err("Remove has no fields".into());
        }
        let editable = self.can_write(&cell.package);
        if editable && self.active.as_ref() != Some(&cell.package) {
            let identity = (Some(cell.package.clone()), cell.key.clone());
            if !self.field_drafts.contains_key(&identity) {
                let draft = DraftFields::new(&version.operation, &self.registry)?;
                self.field_drafts.insert(identity, draft);
            }
        }
        self.viewed_version = Some(cell.package.clone());
        self.cell = Some(cell);
        Ok(())
    }

    pub(in crate::editor) fn cell_input(&mut self) -> Option<&mut draft::FieldDraft> {
        let cell = self.cell.as_ref()?;
        let draft = if self.active.as_ref() == Some(&cell.package) {
            &mut self.selection.as_mut()?.detail.as_mut()?.draft
        } else {
            self.field_drafts
                .get_mut(&(Some(cell.package.clone()), cell.key.clone()))?
        };
        draft.field_mut(&cell.field).ok()
    }

    pub(super) fn apply_cell(&mut self, index: &SceneIndex) -> Result<(), String> {
        let cell = self.cell.as_ref().ok_or("Select a writable field")?.clone();
        let operation = self.displayed_operation(&cell.key, &cell.package)?;
        self.preview_operation_for(index, cell.package, operation)
    }

    fn displayed_operation(
        &self,
        key: &RecordKey,
        provider: &PackageId,
    ) -> Result<OperationDocument, String> {
        let version = self.version(key, provider)?;
        if self.active.as_ref() == Some(provider) {
            let detail = self.detail_for(key)?;
            if detail
                .source()
                .is_some_and(|source| &source.provider == provider)
            {
                return detail.draft_operation();
            }
        }
        if let Some(fields) = self
            .field_drafts
            .get(&(Some(provider.clone()), key.clone()))
        {
            return fields.operation(&version.operation);
        }
        Ok(version.operation.clone())
    }

    pub(super) fn open_copy(&mut self, kind: CopyKind) -> Result<(), String> {
        let patch = matches!(kind, CopyKind::Patch);
        if patch && self.installed.is_none() {
            return Err("Creating a patch requires an installed profile".into());
        }
        let key = self.selected_key().ok_or("Open a record before copying")?;
        let source = self
            .viewed_version
            .clone()
            .ok_or("Select a source column")?;
        let version = self.version(&key, &source)?;
        if version.operation.op != Operation::Put {
            return Err("Remove has no record body to copy".into());
        }
        let field = matches!(kind, CopyKind::Field)
            .then(|| {
                self.cell
                    .as_ref()
                    .filter(|cell| cell.package == source)
                    .map(|cell| cell.field.clone())
            })
            .flatten();
        if matches!(kind, CopyKind::Field) && field.is_none() {
            return Err("Select a source field".into());
        }
        self.status.clear();
        self.copy_command = Some(CopyCommand {
            key,
            source,
            kind,
            field,
            destination: None,
            first_source: None,
            new_mod: patch,
            folder: String::new(),
            id: String::new(),
        });
        Ok(())
    }

    fn destination_has_put(&self, key: &RecordKey, owner: &PackageId) -> bool {
        self.version(key, owner)
            .is_ok_and(|version| version.operation.op == Operation::Put)
    }

    fn copy_operation(
        &self,
        command: &CopyCommand,
        package: &PackageId,
        first_source: Option<&PackageId>,
    ) -> Result<OperationDocument, String> {
        if package == &command.source && !matches!(command.kind, CopyKind::NewRecord) {
            return Err("Choose a different destination package".into());
        }
        let replacing = !matches!(command.kind, CopyKind::NewRecord);
        // Keep typed input separate from the copy. A copy publishes a preview of
        // the chosen value/body, so don't implicitly apply or discard other input.
        if replacing && self.has_copy_destination_input(&command.key, package) {
            return Err(format!(
                "Apply the unapplied input in {package} before copying to it"
            ));
        }
        let source = self.displayed_operation(&command.key, &command.source)?;
        let Some(field) = &command.field else {
            return Ok(source);
        };
        let mut destination = if self.destination_has_put(&command.key, package) {
            self.displayed_operation(&command.key, package)?
        } else {
            let base = first_source.ok_or("Choose a full source for the first override")?;
            self.displayed_operation(&command.key, base)?
        };
        field.copy(&source, &mut destination)?;
        Ok(destination)
    }

    fn has_copy_destination_input(&self, key: &RecordKey, package: &PackageId) -> bool {
        self.field_drafts
            .get(&(Some(package.clone()), key.clone()))
            .is_some_and(DraftFields::changed)
            || (self.active.as_ref() == Some(package)
                && self.selection.as_ref().is_some_and(|selection| {
                    &selection.key == key
                        && selection.detail.as_ref().is_some_and(RecordDetail::changed)
                }))
    }

    pub(super) fn copy(
        &mut self,
        index: &SceneIndex,
        destination: CopyDestination,
    ) -> Result<(), String> {
        if self.busy() {
            return Err("A records transaction is in progress".into());
        }
        let command = self.copy_command.as_ref().ok_or("Open a copy command")?;
        let (package, first_source) = match &destination {
            CopyDestination::Existing {
                package,
                first_source,
            } => (package, first_source.as_ref()),
            CopyDestination::New { package, .. } => (package, Some(&command.source)),
        };
        let after = self.copy_operation(command, package, first_source)?;
        let allocate = matches!(command.kind, CopyKind::NewRecord);
        // Validate the operation and report dependencies before creating a folder.
        copy_dependencies(&self.visible, package, &after, allocate)?;
        match destination {
            CopyDestination::Existing { ref package, .. } if !self.can_write(package) => {
                return Err(format!("{package} is read only"));
            }
            CopyDestination::New {
                ref folder,
                ref package,
            } => {
                if matches!(command.kind, CopyKind::Field) {
                    return Err(
                        "Select the full source with Copy as override to start a new mod".into(),
                    );
                }
                let folder = Path::new(folder.trim());
                if !matches!(
                    (folder.components().next(), folder.components().count()),
                    (Some(Component::Normal(_)), 1)
                ) {
                    return Err("The mod folder must be a single name".into());
                }
                let installed = self
                    .installed
                    .as_mut()
                    .ok_or("New mods require an installed profile")?;
                let folder = Path::new("Data/Mods").join(folder);
                let entry = installed
                    .disk
                    .installed()
                    .root
                    .create_record_target(&folder, package.clone())
                    .map_err(|error| error.to_string())?;
                installed
                    .receipts
                    .admit(&entry)
                    .map_err(|error| error.to_string())?;
                Arc::make_mut(&mut installed.available).insert(package.clone(), entry);
            }
            _ => {}
        }
        self.prepare(
            index,
            Action::Apply(Box::new(Edit {
                package: package.clone(),
                before: None,
                after,
                allocate,
            })),
        )?;
        self.copy_command = None;
        Ok(())
    }

    pub(super) fn open_save(&mut self) {
        let unapplied = self.unapplied_packages();
        self.save_selection = Some(SaveSelection {
            selected: self
                .packages
                .iter()
                .filter(|(id, package)| package.dirty() && !unapplied.contains(*id))
                .map(|(id, _)| id.clone())
                .collect(),
            results: BTreeMap::new(),
        });
    }

    pub(super) fn show_copy(
        &mut self,
        context: &egui::Context,
        mut widgets: Option<&mut Widgets>,
    ) -> Option<UiAction> {
        let mut copy = self.copy_command.take()?;
        let mut open = true;
        let mut action = None;
        let title = match copy.kind {
            CopyKind::Field => "Copy field",
            CopyKind::Patch => "Create patch",
            CopyKind::Override => "Copy as override",
            CopyKind::NewRecord => "Copy as new record",
        };
        egui::Window::new(title).collapsible(false).open(&mut open)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(context, |ui| {
                let label = format!("Source · {} / {}", copy.source, copy.key);
                let response = ui.strong(&label);
                note_copy(&mut widgets, "copy_source", &label, &response, ui);
                if let Some(field) = &copy.field
                    && let Ok(operation) = self.displayed_operation(&copy.key, &copy.source)
                {
                    let value = field.authored_value(&operation).map_or_else(|| "Omitted".into(), Value::to_string);
                    ui.label(format!("{} · {value}", field.label()));
                }
                if self.comparison_access().get(&copy.source).is_some_and(|access| access.dirty) {
                    ui.label("Source includes draft changes");
                }
                match copy.kind {
                    CopyKind::Field => ui.label(format!("Keeps record key {}", copy.key)),
                    CopyKind::Override | CopyKind::Patch => ui.label(format!("Full override · keeps key {}", copy.key)),
                    CopyKind::NewRecord => ui.label("Standalone record · allocates a key in the destination package"),
                };
                if !matches!(copy.kind, CopyKind::Patch) {
                    self.choose_copy_target(ui, &mut copy, &mut widgets);
                }
                if copy.new_mod {
                    ui.label("New package under Data/Mods");
                    ui.horizontal(|ui| {
                        ui.label("Folder");
                        let response = ui.text_edit_singleline(&mut copy.folder);
                        note_copy(&mut widgets, "copy_input", "folder", &response, ui);
                    });
                    ui.horizontal(|ui| {
                        ui.label("Package ID");
                        let response = ui.text_edit_singleline(&mut copy.id);
                        note_copy(&mut widgets, "copy_input", "package", &response, ui);
                    });
                    ui.label("Adds the patch to this Editor session. Enable it separately in the Game profile.");
                }
                if copy.field.is_some()
                    && let Some(package) = &copy.destination
                    && !self.destination_has_put(&copy.key, package)
                    && let Ok(detail) = self.detail_for(&copy.key)
                {
                    ui.label("Destination has no Put. Choose the full starting version for its override.");
                    for version in &detail.versions {
                        if version.operation.op == Operation::Put {
                            let response = ui.selectable_value(&mut copy.first_source, Some(version.provider.clone()), version.provider.as_str());
                            note_copy(&mut widgets, "copy_starting_version", version.provider.as_str(), &response, ui);
                        }
                    }
                }
                let new_id = copy.new_mod.then(|| copy.id.trim().parse::<PackageId>().ok()).flatten();
                let target = copy.destination.as_ref().or(new_id.as_ref());
                let candidate = target.map(|target| {
                    self.copy_operation(&copy, target, copy.first_source.as_ref())
                        .and_then(|operation| copy_dependencies(&self.visible, target, &operation, matches!(copy.kind, CopyKind::NewRecord)))
                });
                match &candidate {
                    Some(Ok(dependencies)) => {
                        for (id, release) in dependencies {
                            ui.label(format!("Requires · {id} release {release}"));
                        }
                    }
                    Some(Err(error)) => { ui.label(error); }
                    None => {}
                }
                if !self.status.is_empty() {
                    ui.label(&self.status);
                }
                let ready = candidate.is_some_and(|candidate| candidate.is_ok())
                    && (!copy.new_mod || !copy.folder.trim().is_empty());
                let label = target.map_or_else(|| title.to_owned(), |id| format!("{title} · {id}"));
                let response = ui.add_enabled(ready && !self.busy(), egui::Button::new(label));
                note_copy(&mut widgets, "copy_confirm", title, &response, ui);
                if response.clicked() {
                    if let Some(package) = new_id {
                        action = Some(UiAction::Copy(CopyDestination::New { package, folder: copy.folder.clone() }));
                    } else if let Some(package) = &copy.destination {
                        action = Some(UiAction::Copy(CopyDestination::Existing { package: package.clone(), first_source: copy.first_source.clone() }));
                    }
                }
            });
        self.copy_command = open.then_some(copy);
        action
    }

    fn choose_copy_target(
        &self,
        ui: &mut egui::Ui,
        copy: &mut CopyCommand,
        widgets: &mut Option<&mut Widgets>,
    ) {
        ui.horizontal(|ui| {
            ui.label("Destination");
            let chooser = egui::ComboBox::from_id_salt("records copy target")
                .selected_text(if copy.new_mod {
                    "New mod…"
                } else {
                    copy.destination
                        .as_ref()
                        .map_or("Choose a package", PackageId::as_str)
                })
                .show_ui(ui, |ui| {
                    let mut targets: BTreeSet<_> = self.packages.keys().collect();
                    if let Some(installed) = &self.installed {
                        targets.extend(installed.available.keys());
                        if copy.field.is_none()
                            && ui.selectable_label(copy.new_mod, "New mod…").clicked()
                        {
                            copy.new_mod = true;
                            copy.destination = None;
                            copy.first_source = None;
                        }
                    }
                    for id in targets {
                        if id == &copy.source && !matches!(copy.kind, CopyKind::NewRecord) {
                            continue;
                        }
                        let response =
                            ui.selectable_label(copy.destination.as_ref() == Some(id), id.as_str());
                        note_copy(widgets, "copy_target", id.as_str(), &response, ui);
                        if response.clicked() {
                            copy.new_mod = false;
                            copy.destination = Some(id.clone());
                            copy.first_source = None;
                        }
                    }
                });
            note_copy(
                widgets,
                "copy_control",
                "destination",
                &chooser.response,
                ui,
            );
        });
    }
}

fn note_copy(
    widgets: &mut Option<&mut Widgets>,
    group: &str,
    id: &str,
    response: &egui::Response,
    ui: &egui::Ui,
) {
    if let Some(widgets) = widgets {
        widgets.note_named(group, id, response, ui.clip_rect());
    }
}

fn copy_dependencies(
    store: &RecordStore,
    owner: &PackageId,
    operation: &OperationDocument,
    allocate: bool,
) -> Result<BTreeMap<PackageId, u32>, String> {
    operation_dependencies(store, owner, operation, !allocate)
}

pub(super) fn required_packages(
    store: &RecordStore,
    owner: &PackageId,
    operation: &OperationDocument,
) -> Result<BTreeMap<PackageId, u32>, String> {
    operation_dependencies(store, owner, operation, true)
}

fn operation_dependencies(
    store: &RecordStore,
    owner: &PackageId,
    entry: &OperationDocument,
    include_key: bool,
) -> Result<BTreeMap<PackageId, u32>, String> {
    let registry = store.registry();
    let references = entry
        .value
        .as_ref()
        .map(|body| registry.references(entry.schema.as_ref(), entry.version, body))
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
    let mut origins = BTreeSet::new();
    if include_key {
        origins.insert(entry.key.origin());
    }
    origins.extend(references.iter().map(|link| link.target.origin()));
    while let Some(schema) = schemas.pop() {
        if visited.insert(&schema.id) {
            origins.insert(&schema.owner);
            schemas.extend(
                schema
                    .referenced_types()
                    .into_iter()
                    .filter_map(|id| registry.get(id.as_ref())),
            );
        }
    }
    origins
        .into_iter()
        .filter(|origin| *origin != owner)
        .map(|origin| {
            let release = store.package_release(origin).ok_or_else(|| {
                format!("Record {} requires unavailable package {origin}", entry.key)
            })?;
            Ok((origin.clone(), release))
        })
        .collect()
}
