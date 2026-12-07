use std::collections::{BTreeMap, BTreeSet};

use bevy_egui::egui;
use mundus_records::{
    COMPONENTS_FIELD, Field, PackageId, RecordKey, SchemaId, SchemaKind,
    storage::{RecordStore, RecordVersion},
};
use serde_json::Value;

use super::{
    UiAction, Widget, Widgets,
    commands::{CellEdit, ColumnAccess, CopyKind},
    draft::{FieldDraft, FieldPath},
    pinned_grid::{self, Cell as GridCell},
};

mod value;

pub(super) struct Table {
    pub(super) columns: Vec<Column>,
    rows: Vec<Row>,
    display: Display,
    grid: pinned_grid::Grid,
    inspector: Option<Inspection>,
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
            roles.push("Source");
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
        edit_role: Option<&str>,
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
        if !role.is_empty() {
            ui.add(egui::Label::new(&role).truncate())
                .on_hover_text(&role);
        }
        let status = edit_role.map_or_else(
            || operation.to_owned(),
            |edit| format!("{operation} / {edit}"),
        );
        ui.add(egui::Label::new(egui::RichText::new(&status).weak()).truncate())
            .on_hover_text(&status);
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

struct Inspection {
    provider: usize,
    row: usize,
    value: value::Inspector,
}

enum CellAction {
    Select(CellEdit),
    Inspect,
    Follow(RecordKey),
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
            grid: pinned_grid::Grid::default(),
            inspector: None,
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
            (ui.available_height() - 57.).max(40.).min(height)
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
        let controls = if compact {
            compact_action
        } else {
            self.version_controls(ui, inputs, false)
        };
        self.inspect_value(ui.ctx(), inputs).or(controls).or(action)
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
        let action = self.inspect_value(context, inputs).or(action);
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
        &mut self,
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
        let mut inspect = None;
        let row_at = |row| differences.map_or(row, |rows| rows[row]);
        let column_at = |column| self.display.columns[column];
        let schema = inputs
            .versions
            .last()
            .map(|version| version.operation.schema.as_str());
        ui.push_id(("record", inputs.key), |ui| {
            self.grid.show(
                ui,
                height,
                row_count,
                self.display
                    .columns
                    .iter()
                    .map(|&i| &self.columns[i].provider),
                |ui, cell| match cell {
                    GridCell::Corner => {
                        ui.strong("Field");
                    }
                    GridCell::Header(column) => {
                        let column = &self.columns[column_at(column)];
                        let operation = operation_label(column, inputs.versions);
                        let access = (inputs.access)(&column.provider);
                        let edit_role = if inputs.field_input.is_some()
                            && inputs
                                .selected
                                .is_some_and(|cell| cell.package == column.provider)
                        {
                            Some("Editing")
                        } else if access.writable && operation == "Put" {
                            Some("Editable")
                        } else {
                            None
                        };
                        if column.show_header(
                            ui,
                            inputs.viewed,
                            access.dirty,
                            edit_role,
                            operation,
                            &mut inputs.widgets,
                        ) {
                            action = Some(UiAction::ViewVersion(column.provider.clone()));
                        }
                    }
                    GridCell::Label(row) => {
                        let label = self.rows[row_at(row)].label();
                        let response = ui
                            .add(egui::Label::new(egui::RichText::new(&label).strong()).truncate())
                            .on_hover_text(&label);
                        if let Some(widgets) = &mut inputs.widgets {
                            widgets.note_named("record_field", &label, &response, ui.clip_rect());
                        }
                    }
                    GridCell::Value { row, column } => {
                        let row = row_at(row);
                        let column = column_at(column);
                        match self.rows[row].show_value(ui, &self.columns[column], schema, inputs) {
                            Some(CellAction::Select(cell)) => {
                                action = Some(UiAction::SelectCell(cell))
                            }
                            Some(CellAction::Follow(key)) => {
                                action = Some(UiAction::FollowReference(key))
                            }
                            Some(CellAction::Inspect) => inspect = Some((column, row)),
                            None => {}
                        }
                    }
                },
            )
        });
        if let Some((provider, row)) = inspect {
            self.open_inspector(provider, row);
        }
        if differences_only && row_count == 0 {
            ui.label("No field or component differences");
        }
        action
    }

    fn open_inspector(&mut self, provider: usize, row: usize) {
        self.inspector = Some(Inspection {
            provider,
            row,
            value: value::Inspector::default(),
        });
    }

    fn inspect_value(&mut self, ctx: &egui::Context, inputs: &Inputs<'_>) -> Option<UiAction> {
        let inspect = self.inspector.as_mut()?;
        let row = &self.rows[inspect.row];
        let column = &self.columns[inspect.provider];
        let cell = row.cell(column, inputs.versions);
        let field = match row {
            Row::Field(_, field) => Some(field),
            _ => None,
        };
        let schema = inputs
            .versions
            .last()
            .map(|version| version.operation.schema.as_str());
        let (open, follow) = inspect.value.show(
            ctx,
            &row.label(),
            &column.provider,
            cell,
            field,
            schema,
            inputs.store,
        );
        if !open || follow.is_some() {
            self.inspector = None;
        }
        follow.map(UiAction::FollowReference)
    }

    fn version_controls(
        &mut self,
        ui: &mut egui::Ui,
        inputs: &mut Inputs<'_>,
        menu: bool,
    ) -> Option<UiAction> {
        let provider = self
            .columns
            .iter()
            .position(|column| Some(&column.provider) == inputs.viewed)?;
        let column = &self.columns[provider];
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
        let mut inspect = None;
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
                    if ui.button("Inspect value").clicked() {
                        inspect = self.rows.iter().position(
                            |row| matches!(row, Row::Field(path, _) if path == &cell.field),
                        );
                        if menu {
                            ui.close();
                        }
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
        if let Some(row) = inspect {
            self.open_inspector(provider, row);
        }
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
        schema: Option<&str>,
        inputs: &mut Inputs<'_>,
    ) -> Option<CellAction> {
        let cell = self.cell(column, inputs.versions);
        let (field, path) = match self {
            Self::Field(path, field) => (Some(field), Some(path)),
            _ => (None, None),
        };
        let is_selected = path.is_some_and(|path| {
            inputs.selected.is_some_and(|selected| {
                selected.key == *inputs.key
                    && selected.package == column.provider
                    && selected.field == *path
            })
        });
        if is_selected
            && let Some(input) = &mut inputs.field_input
            && let Some(path) = path
        {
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
            return None;
        }
        let preview = value::Preview::new(cell, field, schema, inputs.store);
        let mut action = None;
        let selectable = path.filter(|_| matches!(cell, Cell::Omitted | Cell::Value(_)));
        let response = ui
            .horizontal(|ui| {
                let accessory = if preview.link.is_some() || preview.expand {
                    25.
                } else {
                    0.
                };
                if let Some(color) = preview.swatch {
                    let (_, rect) = ui.allocate_space(egui::vec2(16., 16.));
                    ui.painter().rect_filled(rect.shrink(1.), 3., color);
                }
                let width = (ui.available_width() - accessory).max(5.);
                let text = if preview.numeric {
                    egui::RichText::new(&preview.text).monospace()
                } else if preview.muted {
                    egui::RichText::new(&preview.text).weak()
                } else {
                    egui::RichText::new(&preview.text)
                };
                let response = if let Some(path) = selectable {
                    let response = ui.add_enabled(
                        !inputs.busy,
                        egui::Button::selectable(is_selected, text)
                            .truncate()
                            .min_size(egui::vec2(width, ui.spacing().interact_size.y)),
                    );
                    if response.clicked() {
                        action = Some(CellAction::Select(CellEdit {
                            key: inputs.key.clone(),
                            package: column.provider.clone(),
                            field: path.clone(),
                        }));
                    }
                    response
                } else {
                    ui.add(egui::Label::new(text).truncate())
                };
                if let Some(key) = &preview.link {
                    let open = value::accessory(ui, value::Accessory::Follow)
                        .on_hover_text(format!("Open {key}"));
                    if let Some(widgets) = &mut inputs.widgets {
                        widgets.note_named(
                            "record_reference",
                            &key.to_string(),
                            &open,
                            ui.clip_rect(),
                        );
                    }
                    if open.clicked() {
                        action = Some(CellAction::Follow(key.clone()));
                    }
                } else if preview.expand {
                    let open = value::accessory(ui, value::Accessory::Inspect)
                        .on_hover_text("Inspect components and exact values");
                    if let (Some(widgets), Some(path)) = (&mut inputs.widgets, path) {
                        widgets.note_named(
                            "record_inspect",
                            &format!("{}/{}", column.provider, path.field),
                            &open,
                            ui.clip_rect(),
                        );
                    }
                    if open.clicked() {
                        action = Some(CellAction::Inspect);
                    }
                }
                response
            })
            .inner;
        if let (Some(widgets), Some(path)) = (&mut inputs.widgets, path) {
            widgets.note_named(
                "record_presence",
                &format!("{}/{}: {}", column.provider, path.field, preview.text),
                &response,
                ui.clip_rect(),
            );
            if selectable.is_some() {
                widgets.note_named(
                    "record_cell",
                    &format!("{}/{}", column.provider, path.field),
                    &response,
                    ui.clip_rect(),
                );
            }
        }
        if cell.has_value(field) {
            response.context_menu(|ui| {
                if ui.button("Inspect value").clicked() {
                    action = Some(CellAction::Inspect);
                    ui.close();
                }
                if ui.button("Copy exact value").clicked() {
                    if let Some(text) = cell.exact(field) {
                        ui.ctx().copy_text(text);
                    }
                    ui.close();
                }
            });
        }
        response.on_hover_ui(|ui| {
            ui.label(&preview.text);
            if let Some(key) = &preview.link {
                ui.monospace(key.to_string());
            }
            if let Some(path) = selectable {
                let access = (inputs.access)(&column.provider);
                let verb = if access.writable {
                    "Edit"
                } else {
                    "Select for copying"
                };
                ui.label(format!("{verb} / {} / {}", column.provider, path.label()));
            }
        });
        action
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
