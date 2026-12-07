use std::collections::{BTreeMap, BTreeSet};

use bevy_egui::egui;
use mundus_records::{
    COMPONENTS_FIELD, Field, FieldKind, Lookup, PackageId, RecordKey, SchemaId, SchemaKind,
    storage::{RecordStore, RecordVersion},
};
use serde_json::Value;

use super::{
    UiAction, Widget, Widgets,
    commands::{CellEdit, ColumnAccess, CopyKind},
    draft::{FieldDraft, FieldPath},
    pinned_grid::{self, Cell as GridCell},
};

pub(super) struct Table {
    pub(super) columns: Vec<Column>,
    rows: Vec<Row>,
    display: Display,
}

pub(super) struct Column {
    pub(super) provider: PackageId,
    pub(super) version: Option<usize>,
    active: bool,
    effective: bool,
}

impl Column {
    pub(super) fn ordered<'a>(
        order: impl IntoIterator<Item = &'a PackageId>,
        providers: impl IntoIterator<Item = &'a PackageId>,
        active: Option<&PackageId>,
    ) -> Vec<Self> {
        let indexes: BTreeMap<_, _> = providers
            .into_iter()
            .enumerate()
            .map(|(index, provider)| (provider, index))
            .collect();
        order
            .into_iter()
            .filter_map(|provider| {
                let version = indexes.get(provider).copied();
                let active = Some(provider) == active;
                (version.is_some() || active).then(|| Self {
                    provider: provider.clone(),
                    version,
                    active,
                    effective: version.is_some() && version == indexes.len().checked_sub(1),
                })
            })
            .collect()
    }

    pub(super) fn winner(&self) -> bool {
        self.effective
    }

    fn suggested(&self) -> bool {
        self.version == Some(0) || self.active || self.effective
    }

    fn role(&self, dirty: bool) -> String {
        let mut roles = Vec::new();
        if self.version == Some(0) {
            roles.push("Origin");
        }
        if self.active {
            roles.push("Active mod");
        }
        if self.effective {
            roles.push("Winner");
        }
        if dirty {
            roles.push("Draft");
        }
        roles.join("  /  ")
    }

    pub(super) fn show_header(
        &self,
        ui: &mut egui::Ui,
        viewed: Option<&PackageId>,
        dirty: bool,
        operation: &str,
        widgets: &mut Option<&mut Widgets>,
    ) -> bool {
        let response = ui
            .add_sized(
                [ui.available_width(), 22.],
                egui::Button::selectable(viewed == Some(&self.provider), self.provider.as_str())
                    .truncate(),
            )
            .on_hover_text(self.provider.as_str());
        if let Some(widgets) = widgets {
            widgets.note_named(
                "record_header",
                self.provider.as_str(),
                &response,
                ui.clip_rect(),
            );
        }
        let role = self.role(dirty);
        let caption = if role.is_empty() {
            operation.to_owned()
        } else {
            format!("{operation}  /  {role}")
        };
        ui.add(egui::Label::new(caption).truncate());
        response.clicked()
    }
}

#[derive(Clone, Default, PartialEq)]
pub(super) enum Columns {
    #[default]
    Suggested,
    All,
    Pinned(BTreeSet<PackageId>),
}

impl Columns {
    fn includes(&self, column: &Column) -> bool {
        match self {
            Self::Suggested => column.suggested(),
            Self::All => true,
            Self::Pinned(ids) => ids.contains(&column.provider),
        }
    }

    pub(super) fn indices(&self, columns: &[Column]) -> Vec<usize> {
        columns
            .iter()
            .enumerate()
            .filter_map(|(i, column)| self.includes(column).then_some(i))
            .collect()
    }

    fn toggle(&mut self, columns: &[Column], provider: &PackageId) {
        if !matches!(self, Self::Pinned(_)) {
            *self = Self::Pinned(
                columns
                    .iter()
                    .filter(|column| self.includes(column))
                    .map(|column| column.provider.clone())
                    .collect(),
            );
        }
        if let Self::Pinned(ids) = self {
            if !ids.remove(provider) {
                ids.insert(provider.clone());
            }
        }
    }
}

#[derive(Default)]
pub(super) struct HistoryView {
    pub(super) history: bool,
    pub(super) columns: Columns,
    pub(super) differences_only: bool,
}

impl HistoryView {
    pub(super) fn toolbar(
        &mut self,
        ui: &mut egui::Ui,
        count: usize,
        shown: usize,
        mut widgets: Option<&mut Widgets>,
    ) {
        ui.horizontal_wrapped(|ui| {
            let fields = ui.selectable_label(!self.history, "Fields");
            if let Some(widgets) = &mut widgets {
                widgets.note(Widget::RecordFields, &fields, ui.clip_rect());
            }
            if fields.clicked() {
                self.history = false;
            }
            let history = ui.selectable_label(self.history, format!("History ({count})"));
            if let Some(widgets) = &mut widgets {
                widgets.note(Widget::RecordHistory, &history, ui.clip_rect());
            }
            if history.clicked() {
                self.history = true;
            }
            ui.separator();
            let suggested = ui.selectable_label(self.columns == Columns::Suggested, "Suggested");
            if let Some(widgets) = &mut widgets {
                widgets.note(Widget::RecordSuggestedColumns, &suggested, ui.clip_rect());
            }
            if suggested.clicked() {
                self.columns = Columns::Suggested;
            }
            let all = ui.selectable_label(self.columns == Columns::All, "All versions");
            if let Some(widgets) = &mut widgets {
                widgets.note(Widget::RecordAllColumns, &all, ui.clip_rect());
            }
            if all.clicked() {
                self.columns = Columns::All;
            }
            ui.small(format!("{shown} columns"));
            if !self.history {
                let differences = ui.checkbox(&mut self.differences_only, "Differences only");
                if let Some(widgets) = &mut widgets {
                    widgets.note(Widget::RecordDifferences, &differences, ui.clip_rect());
                }
            }
        });
    }

    pub(super) fn show_history(
        &mut self,
        ui: &mut egui::Ui,
        height: f32,
        columns: &[Column],
        viewed: Option<&PackageId>,
        mut describe: impl FnMut(&mut egui::Ui, &Column),
        widgets: &mut Option<&mut Widgets>,
    ) -> Option<PackageId> {
        let mut view = None;
        ui.label("Profile order  /  Check versions to pin them in Fields");
        egui::ScrollArea::vertical()
            .id_salt("version history")
            .max_height((height - 26.).max(0.))
            .auto_shrink(false)
            .show_rows(ui, 43., columns.len(), |ui, rows| {
                for column in &columns[rows] {
                    ui.push_id(&column.provider, |ui| {
                        ui.horizontal(|ui| {
                            let mut checked = self.columns.includes(column);
                            let pin = ui
                                .checkbox(&mut checked, "")
                                .on_hover_text(format!("Compare {}", column.provider));
                            if let Some(widgets) = widgets {
                                widgets.note_named(
                                    "record_pin",
                                    column.provider.as_str(),
                                    &pin,
                                    ui.clip_rect(),
                                );
                            }
                            if pin.changed() {
                                self.columns.toggle(columns, &column.provider);
                            }
                            ui.vertical(|ui| {
                                let label =
                                    format!("{}  /  {}", column.provider, column.role(false));
                                let button = ui.selectable_label(
                                    viewed == Some(&column.provider),
                                    label.trim_end_matches("  /  "),
                                );
                                if let Some(widgets) = widgets {
                                    widgets.note_named(
                                        "record_version",
                                        column.provider.as_str(),
                                        &button,
                                        ui.clip_rect(),
                                    );
                                }
                                if button.clicked() {
                                    view = Some(column.provider.clone());
                                }
                                describe(ui, column);
                            });
                        });
                    });
                }
            });
        view
    }
}

#[derive(Default)]
struct Display {
    mode: Option<Columns>,
    columns: Vec<usize>,
    different: Option<Vec<usize>>,
}

enum Row {
    EditorId,
    Component(SchemaId, u32),
    Field(FieldPath, Field),
}

#[derive(Clone, Copy, PartialEq)]
enum Cell<'a> {
    NoOperation,
    Removed,
    OmittedComponent,
    Omitted,
    Component,
    EditorId(&'a str),
    Value(&'a Value),
}

pub(super) struct Inputs<'a> {
    pub(super) key: &'a RecordKey,
    pub(super) store: &'a RecordStore,
    pub(super) versions: &'a [RecordVersion],
    pub(super) viewed: Option<&'a PackageId>,
    pub(super) access: &'a mut dyn FnMut(&PackageId) -> ColumnAccess,
    pub(super) selected: Option<&'a CellEdit>,
    pub(super) field_input: Option<&'a mut FieldDraft>,
    pub(super) busy: bool,
    pub(super) installed: bool,
    pub(super) widgets: Option<&'a mut Widgets>,
}

impl Table {
    pub(super) fn new(
        store: &RecordStore,
        versions: &[RecordVersion],
        active: Option<&PackageId>,
    ) -> Self {
        let snapshot = store.snapshot();
        let columns = Column::ordered(
            snapshot
                .load_order()
                .iter()
                .filter_map(|&symbol| snapshot.package(symbol)),
            versions.iter().map(|version| &version.provider),
            active,
        );
        let mut table = Self {
            columns,
            rows: Vec::new(),
            display: Display::default(),
        };
        let Some(record) = versions.last() else {
            return table;
        };
        let registry = store.registry();
        let schema = registry
            .get(record.operation.schema.as_str())
            .expect("accepted schema");
        if versions
            .iter()
            .any(|version| version.operation.editor_id.is_some())
        {
            table.rows.push(Row::EditorId);
        }
        table.rows.extend(schema.fields.iter().map(|field| {
            Row::Field(
                FieldPath {
                    component: None,
                    field: field.name.to_string(),
                },
                field.clone(),
            )
        }));
        let mut components: BTreeSet<&str> = match &schema.kind {
            SchemaKind::Record { components, .. } => {
                components.keys().map(SchemaId::as_str).collect()
            }
            _ => BTreeSet::new(),
        };
        for version in versions {
            if let Some(authored) = version
                .operation
                .value
                .as_ref()
                .and_then(|value| value.get(COMPONENTS_FIELD))
                .and_then(Value::as_object)
            {
                components.extend(authored.keys().map(String::as_str));
            }
        }
        for id in components {
            let component = registry.get(id).expect("accepted component");
            table
                .rows
                .push(Row::Component(component.id.clone(), component.version));
            table.rows.extend(component.fields.iter().map(|field| {
                Row::Field(
                    FieldPath {
                        component: Some(component.id.clone()),
                        field: field.name.to_string(),
                    },
                    field.clone(),
                )
            }));
        }
        table
    }

    pub(super) fn displayed(&self) -> serde_json::Value {
        serde_json::json!({
            "columns": self.display.columns.iter().map(|&i| &self.columns[i].provider).collect::<Vec<_>>(),
            "fields": self.rows.len(),
            "different": self.display.different.as_ref().map(|rows| rows.iter().map(|&i| self.rows[i].label()).collect::<Vec<_>>()),
        })
    }

    pub(super) fn default_view(&self) -> Option<PackageId> {
        self.columns
            .iter()
            .find(|column| column.active)
            .or_else(|| self.columns.iter().find(|column| column.effective))
            .map(|column| column.provider.clone())
    }

    pub(super) fn docked(
        &mut self,
        ui: &mut egui::Ui,
        height: f32,
        view: &mut HistoryView,
        inputs: &mut Inputs<'_>,
    ) -> Option<UiAction> {
        self.update_columns(&view.columns, inputs.versions, view.differences_only);
        view.toolbar(
            ui,
            inputs.versions.len(),
            self.display.columns.len(),
            inputs.widgets.as_deref_mut(),
        );
        ui.separator();
        let compact = ui.available_width() < 610. || ui.available_height() < 245.;
        let compact_action = compact
            .then(|| self.version_controls(ui, inputs, true))
            .flatten();
        let height = if compact {
            ui.available_height().max(0.)
        } else {
            height
        };
        let action = if view.history {
            view.show_history(
                ui,
                height,
                &self.columns,
                inputs.viewed,
                |ui, column| {
                    let (operation, provenance, source) = details(column, inputs.versions);
                    ui.add(egui::Label::new(format!("{operation}  /  {provenance}")).truncate())
                        .on_hover_text(source);
                },
                &mut inputs.widgets,
            )
            .map(UiAction::ViewVersion)
        } else {
            self.update_columns(&view.columns, inputs.versions, view.differences_only);
            self.fields(ui, height, view.differences_only, inputs)
        };
        if compact {
            compact_action.or(action)
        } else {
            self.version_controls(ui, inputs, false).or(action)
        }
    }

    pub(super) fn show(
        &mut self,
        context: &egui::Context,
        differences_only: &mut bool,
        width: f32,
        height: f32,
        inputs: &mut Inputs<'_>,
    ) -> (bool, Option<UiAction>) {
        let mut close = false;
        let mut action = None;
        egui::Area::new(egui::Id::new("record comparison"))
            .fade_in(false)
            .anchor(egui::Align2::LEFT_BOTTOM, egui::vec2(8., -8.))
            .show(context, |ui| {
                egui::Frame::window(ui.style()).show(ui, |ui| {
                    ui.set_width(width);
                    ui.horizontal(|ui| {
                        ui.strong("Compare record versions");
                        ui.monospace(inputs.key.to_string());
                        ui.checkbox(differences_only, "Differences only");
                        close = ui.button("Close").clicked();
                    });
                    self.update_columns(&Columns::All, inputs.versions, *differences_only);
                    action = self.fields(ui, height, *differences_only, inputs);
                    action = self.version_controls(ui, inputs, false).or(action.take());
                });
            });
        (close, action)
    }

    fn update_columns(&mut self, mode: &Columns, versions: &[RecordVersion], differences: bool) {
        if self.display.mode.as_ref() != Some(mode) {
            self.display.columns = mode.indices(&self.columns);
            self.display.different = None;
            self.display.mode = Some(mode.clone());
        }
        if differences && self.display.different.is_none() {
            self.display.different = Some(
                self.rows
                    .iter()
                    .enumerate()
                    .filter_map(|(i, row)| {
                        let mut cells = self.display.columns.iter().filter_map(|&column| {
                            let cell = row.cell(&self.columns[column], versions);
                            (!matches!(cell, Cell::Removed | Cell::NoOperation)).then_some(cell)
                        });
                        cells
                            .next()
                            .is_some_and(|first| cells.any(|cell| cell != first))
                            .then_some(i)
                    })
                    .collect(),
            );
        }
    }

    fn fields(
        &self,
        ui: &mut egui::Ui,
        height: f32,
        differences_only: bool,
        inputs: &mut Inputs<'_>,
    ) -> Option<UiAction> {
        if self.display.columns.is_empty() {
            ui.label("Choose versions in History or restore Suggested.");
            return None;
        }
        let differences = self
            .display
            .different
            .as_deref()
            .filter(|_| differences_only);
        let row_count = differences.map_or(self.rows.len(), <[usize]>::len);
        let mut action = None;
        ui.push_id(("record", inputs.key), |ui| {
            pinned_grid::show(
                ui,
                height,
                row_count,
                self.display.columns.len(),
                |ui, cell| {
                    let row_at = |row| &self.rows[differences.map_or(row, |rows| rows[row])];
                    let column_at = |column| &self.columns[self.display.columns[column]];
                    match cell {
                        GridCell::Corner => {
                            ui.strong("Field");
                        }
                        GridCell::Header(column) => {
                            let column = column_at(column);
                            let operation = operation_label(column, inputs.versions);
                            let dirty = (inputs.access)(&column.provider).dirty;
                            if column.show_header(
                                ui,
                                inputs.viewed,
                                dirty,
                                &operation,
                                &mut inputs.widgets,
                            ) {
                                action = Some(UiAction::ViewVersion(column.provider.clone()));
                            }
                        }
                        GridCell::Label(row) => {
                            let label = row_at(row).label();
                            let response = ui
                                .add(
                                    egui::Label::new(egui::RichText::new(&label).strong())
                                        .truncate(),
                                )
                                .on_hover_text(&label);
                            if let Some(widgets) = &mut inputs.widgets {
                                widgets.note_named(
                                    "record_field",
                                    &label,
                                    &response,
                                    ui.clip_rect(),
                                );
                            }
                        }
                        GridCell::Value { row, column } => {
                            let row = row_at(row);
                            let column = column_at(column);
                            if let Some(selected) = row.show_value(ui, column, inputs) {
                                action = Some(UiAction::SelectCell(selected));
                            }
                        }
                    }
                },
            )
        });
        if differences_only && row_count == 0 {
            ui.label("No field or component differences");
        }
        action
    }

    fn version_controls(
        &self,
        ui: &mut egui::Ui,
        inputs: &mut Inputs<'_>,
        menu: bool,
    ) -> Option<UiAction> {
        let column = self
            .columns
            .iter()
            .find(|column| Some(&column.provider) == inputs.viewed)?;
        let (operation, provenance, source) = details(column, inputs.versions);
        ui.add(
            egui::Label::new(format!(
                "Viewing {}  /  {operation}  /  {provenance}",
                column.provider
            ))
            .truncate(),
        )
        .on_hover_text(source);
        if let Some(cell) = inputs
            .selected
            .filter(|cell| cell.package == column.provider)
        {
            let mode = if inputs.field_input.is_some() {
                "Edit destination"
            } else {
                "Copy source"
            };
            let label = format!("{mode} · {} / {}", cell.package, cell.field.label());
            let response = ui
                .add(egui::Label::new(egui::RichText::new(&label).strong()).truncate())
                .on_hover_text(&label);
            if let Some(widgets) = &mut inputs.widgets {
                widgets.note_named("cell_destination", &label, &response, ui.clip_rect());
            }
        }
        if column
            .version
            .is_none_or(|index| inputs.versions[index].operation.value.is_none())
        {
            return None;
        }
        let mut action = None;
        ui.add_enabled_ui(!inputs.busy, |ui| {
            let show_commands = |ui: &mut egui::Ui| {
                if let Some(cell) = inputs
                    .selected
                    .filter(|cell| cell.package == column.provider)
                {
                    if menu {
                        ui.label(format!("{} / {}", cell.package, cell.field.label()));
                    }
                    if inputs.field_input.is_some()
                        && action_button(
                            ui,
                            &format!("Apply draft to {}", cell.package),
                            Widget::RecordApplyCell,
                            &mut inputs.widgets,
                        )
                    {
                        action = Some(UiAction::ApplyCell);
                    }
                    if action_button(ui, "Copy field...", Widget::CopyField, &mut inputs.widgets) {
                        action = Some(UiAction::OpenCopy(CopyKind::Field));
                    }
                }
                if action_button(
                    ui,
                    "Copy as override...",
                    Widget::CopyOverride,
                    &mut inputs.widgets,
                ) {
                    action = Some(UiAction::OpenCopy(CopyKind::Override));
                }
                if action_button(
                    ui,
                    "Copy as new record...",
                    Widget::CopyNew,
                    &mut inputs.widgets,
                ) {
                    action = Some(UiAction::OpenCopy(CopyKind::NewRecord));
                }
                if inputs.installed
                    && action_button(
                        ui,
                        "Create patch...",
                        Widget::CreatePatch,
                        &mut inputs.widgets,
                    )
                {
                    action = Some(UiAction::OpenCopy(CopyKind::Patch));
                }
                if menu && action.is_some() {
                    ui.close();
                }
            };
            if menu {
                let response = ui.menu_button("Version actions", show_commands).response;
                if let Some(widgets) = &mut inputs.widgets {
                    widgets.note(Widget::RecordVersionActions, &response, ui.clip_rect());
                }
            } else {
                ui.horizontal_wrapped(show_commands);
            }
        });
        action
    }
}

fn operation_label(column: &Column, versions: &[RecordVersion]) -> &'static str {
    match column.version.map(|index| versions[index].operation.op) {
        Some(mundus_records::Operation::Put) => "Put",
        Some(mundus_records::Operation::Remove) => "Remove",
        None => "No operation",
    }
}

fn details<'a>(column: &Column, versions: &'a [RecordVersion]) -> (&'static str, String, &'a str) {
    let operation = operation_label(column, versions);
    let Some(index) = column.version else {
        return (operation, String::new(), "");
    };
    let version = &versions[index];
    let filename = std::path::Path::new(version.source.as_ref())
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(version.source.as_ref());
    (
        operation,
        format!("Release {}  /  {filename}", version.release),
        &version.source,
    )
}

fn action_button(
    ui: &mut egui::Ui,
    label: &str,
    widget: Widget,
    widgets: &mut Option<&mut Widgets>,
) -> bool {
    let button = ui.button(label);
    if let Some(widgets) = widgets {
        widgets.note(widget, &button, ui.clip_rect());
        widgets.note_named("record_action", label, &button, ui.clip_rect());
    }
    button.clicked()
}

impl Row {
    fn label(&self) -> String {
        match self {
            Self::EditorId => "Editor ID".into(),
            Self::Component(id, version) => format!("{id} v{version}"),
            Self::Field(path, field) => format!(
                "{}{}  /  {}",
                if path.component.is_some() { "  " } else { "" },
                field.name,
                field.kind.label()
            ),
        }
    }

    fn cell<'a>(&self, column: &Column, versions: &'a [RecordVersion]) -> Cell<'a> {
        let Some(index) = column.version else {
            return Cell::NoOperation;
        };
        let operation = &versions[index].operation;
        let Some(body) = &operation.value else {
            return Cell::Removed;
        };
        let component = |id: &SchemaId| body.get(COMPONENTS_FIELD)?.get(id.as_str());
        match self {
            Self::EditorId => operation
                .editor_id
                .as_deref()
                .map_or(Cell::Omitted, Cell::EditorId),
            Self::Component(id, _) => {
                component(id).map_or(Cell::OmittedComponent, |_| Cell::Component)
            }
            Self::Field(path, _) => {
                let structure = match &path.component {
                    Some(id) => component(id),
                    None => Some(body),
                };
                match structure {
                    None => Cell::OmittedComponent,
                    Some(fields) => fields.get(&path.field).map_or(Cell::Omitted, Cell::Value),
                }
            }
        }
    }

    fn show_value(
        &self,
        ui: &mut egui::Ui,
        column: &Column,
        inputs: &mut Inputs<'_>,
    ) -> Option<CellEdit> {
        let cell = self.cell(column, inputs.versions);
        let (field, path) = match self {
            Row::Field(path, field) => (Some(field), Some(path)),
            _ => (None, None),
        };
        if let Some(path) = path.filter(|_| matches!(cell, Cell::Omitted | Cell::Value(_))) {
            let is_selected = inputs.selected.is_some_and(|selected| {
                selected.key == *inputs.key
                    && selected.package == column.provider
                    && selected.field == *path
            });
            if is_selected && let Some(input) = &mut inputs.field_input {
                ui.spacing_mut().text_edit_width = (ui.available_width() - 42.).max(40.);
                let response = ui
                    .add_enabled_ui(!inputs.busy, |ui| input.show_cell(ui))
                    .inner;
                if let Some(response) = response
                    && let Some(widgets) = &mut inputs.widgets
                {
                    widgets.note_named(
                        "record_input",
                        &format!("{}/{}", column.provider, path.field),
                        &response,
                        ui.clip_rect(),
                    );
                }
            } else {
                let value = cell.label(field, inputs.store);
                let access = (inputs.access)(&column.provider);
                let mut text = egui::RichText::new(&value);
                if matches!(cell, Cell::Value(value) if value.is_number()
                    || value.as_array().is_some_and(|items| items.iter().all(Value::is_number)))
                {
                    text = text.monospace();
                }
                let button = egui::Button::selectable(is_selected, text)
                    .truncate()
                    .min_size(egui::vec2(
                        ui.available_width(),
                        ui.spacing().interact_size.y,
                    ));
                let response = ui.add_enabled(!inputs.busy, button).on_hover_text(format!(
                    "{}\n{}",
                    value,
                    if access.writable {
                        format!("Edit {} / {}", column.provider, path.label())
                    } else {
                        format!("Select {} / {} for copying", column.provider, path.label())
                    }
                ));
                if let Some(widgets) = &mut inputs.widgets {
                    widgets.note_named(
                        "record_presence",
                        &format!("{}/{}: {value}", column.provider, path.field),
                        &response,
                        ui.clip_rect(),
                    );
                    widgets.note_named(
                        "record_cell",
                        &format!("{}/{}", column.provider, path.field),
                        &response,
                        ui.clip_rect(),
                    );
                }
                if response.clicked() && !inputs.busy {
                    return Some(CellEdit {
                        key: inputs.key.clone(),
                        package: column.provider.clone(),
                        field: path.clone(),
                    });
                }
            }
        } else {
            let value = cell.label(field, inputs.store);
            let response = ui
                .add(egui::Label::new(&value).truncate())
                .on_hover_text(&value);
            if let (Some(path), Some(widgets)) = (path, &mut inputs.widgets) {
                widgets.note_named(
                    "record_presence",
                    &format!("{}/{}: {value}", column.provider, path.field),
                    &response,
                    ui.clip_rect(),
                );
            }
        }
        None
    }
}

impl Cell<'_> {
    fn label(self, field: Option<&Field>, store: &RecordStore) -> String {
        match self {
            Self::NoOperation => "No operation".into(),
            Self::Removed => "Remove".into(),
            Self::OmittedComponent => "Component omitted".into(),
            Self::Omitted => match field.and_then(|field| field.default.as_ref()) {
                Some(default) => format!("Omitted / default {default}"),
                None => "Omitted".into(),
            },
            Self::Component => "Present".into(),
            Self::EditorId(id) => id.to_owned(),
            Self::Value(value) => {
                let authored = if field
                    .is_some_and(|field| matches!(field.kind, FieldKind::Reference(_)))
                    && let Some(key) = value.as_str().and_then(|key| key.parse::<RecordKey>().ok())
                {
                    match store.snapshot().outcome(&key) {
                        Lookup::Found(_) => key.to_string(),
                        Lookup::Removed(_) => format!("{key} / target removed"),
                        Lookup::Missing => format!("{key} / target missing"),
                    }
                } else {
                    value.to_string()
                };
                if field.and_then(|field| field.default.as_ref()) == Some(value) {
                    format!("Authored default {authored}")
                } else {
                    authored
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggested_and_pinned_columns_preserve_profile_order_and_winner() {
        let ids: Vec<PackageId> = (0..60)
            .map(|i| format!("test.mod{i:02}").parse().unwrap())
            .collect();
        let columns = Column::ordered(
            &ids,
            [&ids[1], &ids[29], &ids[40], &ids[53]],
            Some(&ids[40]),
        );
        let mut checked = Columns::Suggested;
        assert_eq!(checked.indices(&columns), vec![0, 2, 3]);
        assert_eq!(Columns::All.indices(&columns), vec![0, 1, 2, 3]);
        checked.toggle(&columns, &ids[29]);
        checked.toggle(&columns, &ids[40]);
        checked.toggle(&columns, &ids[53]);
        assert_eq!(checked.indices(&columns), vec![0, 1]);
        assert!(columns[3].winner());
    }
}
