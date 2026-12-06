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
};

pub(super) struct Table {
    pub(super) columns: Vec<Column>,
    rows: Vec<Row>,
}

pub(super) struct Column {
    pub(super) provider: PackageId,
    pub(super) version: Option<usize>,
    active: bool,
    effective: bool,
}

struct Row {
    label: String,
    kind: &'static str,
    cells: Vec<String>,
    different: bool,
    field: Option<FieldPath>,
    editable_cells: Vec<bool>,
}

#[derive(Clone, Copy, PartialEq)]
enum Cell<'a> {
    NoOperation,
    Removed,
    OmittedComponent,
    Omitted,
    Component,
    Value(&'a Value),
}

impl Table {
    pub(super) fn new(
        store: &RecordStore,
        versions: &[RecordVersion],
        active: Option<&PackageId>,
    ) -> Self {
        let version_indexes: BTreeMap<_, _> = versions
            .iter()
            .enumerate()
            .map(|(index, version)| (&version.provider, index))
            .collect();
        let snapshot = store.snapshot();
        let columns = snapshot
            .load_order()
            .iter()
            .filter_map(|&symbol| {
                let provider = snapshot.package(symbol)?;
                let version = version_indexes.get(provider).copied();
                let active = Some(provider) == active;
                (version.is_some() || active).then(|| Column {
                    provider: provider.clone(),
                    version,
                    active,
                    effective: version.is_some() && version == versions.len().checked_sub(1),
                })
            })
            .collect();

        let mut table = Self {
            columns,
            rows: Vec::new(),
        };
        let Some(record) = versions.last() else {
            return table;
        };
        let registry = store.registry();
        let schema = registry
            .get(record.operation.schema.as_str())
            .expect("accepted schema");
        let bodies: Vec<_> = table
            .columns
            .iter()
            .map(|column| match column.version {
                None => Cell::NoOperation,
                Some(index) => versions[index]
                    .operation
                    .value
                    .as_ref()
                    .map_or(Cell::Removed, Cell::Value),
            })
            .collect();

        if versions
            .iter()
            .any(|version| version.operation.editor_id.is_some())
        {
            let names: Vec<_> = table
                .columns
                .iter()
                .map(|column| {
                    column
                        .version
                        .and_then(|index| versions[index].operation.editor_id.as_deref())
                })
                .collect();
            let mut authored = table
                .columns
                .iter()
                .zip(&names)
                .filter_map(|(column, name)| column.version.map(|_| name));
            let different = authored
                .next()
                .is_some_and(|first| authored.any(|name| first != name));
            table.rows.push(Row {
                label: "Editor ID".into(),
                kind: "text",
                cells: names
                    .into_iter()
                    .zip(&bodies)
                    .map(|(name, body)| {
                        name.map(str::to_owned).unwrap_or_else(|| {
                            let cell = match body {
                                Cell::NoOperation => Cell::NoOperation,
                                _ => Cell::Omitted,
                            };
                            cell.label(None, store)
                        })
                    })
                    .collect(),
                different,
                field: None,
                editable_cells: Vec::new(),
            });
        }
        for field in &schema.fields {
            table.rows.push(field_row(field, &bodies, None, store));
        }

        let mut components: BTreeSet<&str> = match &schema.kind {
            SchemaKind::Record { components, .. } => {
                components.keys().map(|id| id.as_str()).collect()
            }
            _ => BTreeSet::new(),
        };
        for body in &bodies {
            if let Cell::Value(body) = body
                && let Some(authored) = body.get(COMPONENTS_FIELD).and_then(Value::as_object)
            {
                components.extend(authored.keys().map(String::as_str));
            }
        }
        for id in components {
            let component = registry.get(id).expect("accepted component");
            let bodies: Vec<_> = bodies
                .iter()
                .map(|body| match body {
                    Cell::Value(body) => body
                        .get(COMPONENTS_FIELD)
                        .and_then(|values| values.get(id))
                        .map_or(Cell::OmittedComponent, Cell::Value),
                    other => *other,
                })
                .collect();
            let presence: Vec<_> = bodies
                .iter()
                .map(|body| match body {
                    Cell::Value(_) => Cell::Component,
                    other => *other,
                })
                .collect();
            table.rows.push(Row::new(
                format!("{id} v{}", component.version),
                "component",
                &presence,
                None,
                store,
            ));
            for field in &component.fields {
                table
                    .rows
                    .push(field_row(field, &bodies, Some(&component.id), store));
            }
        }
        table
    }

    pub(super) fn default_view(&self) -> Option<PackageId> {
        self.columns
            .iter()
            .find(|column| column.active)
            .or_else(|| self.columns.iter().find(|column| column.effective))
            .map(|column| column.provider.clone())
    }

    pub(super) fn show(
        &self,
        context: &egui::Context,
        key: &RecordKey,
        versions: &[RecordVersion],
        viewed: Option<&PackageId>,
        differences_only: &mut bool,
        width: f32,
        height: f32,
        access: &BTreeMap<PackageId, ColumnAccess>,
        selected: Option<&CellEdit>,
        mut input: Option<&mut FieldDraft>,
        busy: bool,
        mut widgets: Option<&mut Widgets>,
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
                        ui.monospace(key.to_string());
                        ui.checkbox(differences_only, "Differences only");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            close = ui.button("Close").clicked();
                        });
                    });
                    ui.separator();
                    let column_width =
                        ((width - 195.) / self.columns.len().max(1) as f32 - 9.).clamp(108., 260.);
                    egui::ScrollArea::both()
                        .id_salt(key)
                        .max_height(height)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            egui::Grid::new("record versions")
                                .striped(true)
                                .spacing([9., 4.])
                                .show(ui, |ui| {
                                    ui.add_sized(
                                        [182., 22.],
                                        egui::Label::new(egui::RichText::new("Field").strong()),
                                    );
                                    for column in &self.columns {
                                        let selected = viewed == Some(&column.provider);
                                        let label =
                                            selectable_column(ui, column, selected, column_width);
                                        if label.clicked() {
                                            action = Some(UiAction::ViewVersion(
                                                column.provider.clone(),
                                            ));
                                        }
                                    }
                                    ui.end_row();
                                    table_cell(ui, "Operation", 182., true);
                                    for column in &self.columns {
                                        let label = column.version.map_or_else(
                                            || "No operation".to_owned(),
                                            |index| {
                                                let operation = &versions[index].operation;
                                                format!(
                                                    "{:?} · schema v{}",
                                                    operation.op, operation.version
                                                )
                                            },
                                        );
                                        table_cell(ui, &label, column_width, false);
                                    }
                                    ui.end_row();
                                    table_cell(ui, "Profile", 182., true);
                                    for column in &self.columns {
                                        let dirty = access
                                            .get(&column.provider)
                                            .is_some_and(|access| access.dirty);
                                        let label = match (column.active, column.effective, dirty) {
                                            (true, true, true) => "Active draft · Effective",
                                            (true, true, false) => "Active · Effective",
                                            (true, false, true) => "Active draft",
                                            (true, false, false) => "Active",
                                            (false, true, true) => "Draft · Effective",
                                            (false, true, false) => "Effective",
                                            (false, false, true) => "Draft",
                                            _ => "",
                                        };
                                        table_cell(ui, label, column_width, true);
                                    }
                                    ui.end_row();
                                    for row in self
                                        .rows
                                        .iter()
                                        .filter(|row| !*differences_only || row.different)
                                    {
                                        let label = format!("{} · {}", row.label, row.kind);
                                        table_cell(ui, &label, 182., row.kind == "component");
                                        for (index, value) in row.cells.iter().enumerate() {
                                            let column = &self.columns[index];
                                            let path = row
                                                .field
                                                .as_ref()
                                                .filter(|_| row.editable_cells[index]);
                                            let is_selected = path.zip(selected).is_some_and(
                                                |(path, selected)| {
                                                    selected.key == *key
                                                        && selected.package == column.provider
                                                        && selected.field == *path
                                                },
                                            );
                                            if is_selected && let Some(input) = input.as_deref_mut()
                                            {
                                                ui.push_id(
                                                    (&column.provider, &row.label, "cell editor"),
                                                    |ui| {
                                                        ui.allocate_ui_with_layout(
                                                            [column_width, 18.].into(),
                                                            egui::Layout::left_to_right(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                ui.spacing_mut().text_edit_width =
                                                                    (column_width - 47.).max(40.);
                                                                ui.add_enabled_ui(!busy, |ui| {
                                                                    input.show_input(ui, false)
                                                                });
                                                            },
                                                        );
                                                    },
                                                );
                                            } else if let Some(path) = path {
                                                let writable = access
                                                    .get(&column.provider)
                                                    .is_some_and(|access| access.writable);
                                                let response = ui
                                                    .add_sized(
                                                        [column_width, 18.],
                                                        egui::Button::selectable(
                                                            is_selected,
                                                            value,
                                                        )
                                                        .truncate(),
                                                    )
                                                    .on_hover_text(if writable {
                                                        "Edit this package's field"
                                                    } else {
                                                        "Select a field for copying"
                                                    });
                                                if response.clicked() && !busy {
                                                    action = Some(UiAction::SelectCell(CellEdit {
                                                        key: key.clone(),
                                                        package: column.provider.clone(),
                                                        field: path.clone(),
                                                    }));
                                                }
                                            } else {
                                                table_cell(ui, value, column_width, false);
                                            }
                                        }
                                        ui.end_row();
                                    }
                                    if *differences_only
                                        && !self.rows.iter().any(|row| row.different)
                                    {
                                        ui.label("No field or component differences");
                                        ui.end_row();
                                    }
                                });
                        });
                    if let Some(column) = viewed.and_then(|provider| {
                        self.columns
                            .iter()
                            .find(|column| &column.provider == provider)
                    }) {
                        let provenance = column.version.map_or_else(
                            || "No operation".into(),
                            |index| {
                                let version = &versions[index];
                                let filename = std::path::Path::new(version.source.as_ref())
                                    .file_name()
                                    .and_then(|name| name.to_str())
                                    .unwrap_or(&version.source);
                                format!("release {} · {filename}", version.release)
                            },
                        );
                        let hint = column
                            .version
                            .map_or(provenance.as_str(), |index| versions[index].source.as_ref());
                        ui.add(
                            egui::Label::new(format!("Viewing {} · {provenance}", column.provider))
                                .truncate(),
                        )
                        .on_hover_text(hint);
                        if column
                            .version
                            .is_some_and(|index| versions[index].operation.value.is_some())
                        {
                            ui.add_enabled_ui(!busy, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    if let Some(cell) =
                                        selected.filter(|cell| cell.package == column.provider)
                                    {
                                        ui.label(format!(
                                            "{} · {}",
                                            cell.package, cell.field.field
                                        ));
                                        if input.is_some() && ui.button("Apply draft").clicked() {
                                            action = Some(UiAction::ApplyCell);
                                        }
                                        let copy = ui.button("Copy field…");
                                        if let Some(widgets) = &mut widgets {
                                            widgets.note(Widget::CopyField, &copy, ui.clip_rect());
                                        }
                                        if copy.clicked() {
                                            action = Some(UiAction::OpenCopy(CopyKind::Field));
                                        }
                                    }
                                    let copy = ui.button("Copy as override…");
                                    if let Some(widgets) = &mut widgets {
                                        widgets.note(Widget::CopyOverride, &copy, ui.clip_rect());
                                    }
                                    if copy.clicked() {
                                        action = Some(UiAction::OpenCopy(CopyKind::Override));
                                    }
                                    let copy = ui.button("Copy as new record…");
                                    if let Some(widgets) = &mut widgets {
                                        widgets.note(Widget::CopyNew, &copy, ui.clip_rect());
                                    }
                                    if copy.clicked() {
                                        action = Some(UiAction::OpenCopy(CopyKind::NewRecord));
                                    }
                                });
                            });
                        }
                    }
                });
            });
        (close, action)
    }
}

fn selectable_column(
    ui: &mut egui::Ui,
    column: &Column,
    selected: bool,
    width: f32,
) -> egui::Response {
    let mut name = column.provider.to_string();
    if selected {
        name.push_str(" · Viewed");
    }
    ui.add_sized(
        [width, 22.],
        egui::Button::selectable(selected, &name).truncate(),
    )
    .on_hover_text(name)
}

pub(super) fn table_cell(ui: &mut egui::Ui, value: &str, width: f32, strong: bool) {
    let text = if strong {
        egui::RichText::new(value).strong()
    } else {
        egui::RichText::new(value)
    };
    ui.add_sized([width, 18.], egui::Label::new(text).truncate())
        .on_hover_text(value);
}

fn field_row(
    field: &Field,
    bodies: &[Cell<'_>],
    component: Option<&SchemaId>,
    store: &RecordStore,
) -> Row {
    let values: Vec<_> = bodies
        .iter()
        .map(|body| match body {
            Cell::Value(body) => body
                .get(field.name.as_ref())
                .map_or(Cell::Omitted, Cell::Value),
            other => *other,
        })
        .collect();
    let name = if component.is_some() {
        format!("  {}", field.name)
    } else {
        field.name.to_string()
    };
    let mut row = Row::new(name, field.kind.label(), &values, Some(field), store);
    row.field = Some(FieldPath {
        component: component.cloned(),
        field: field.name.to_string(),
    });
    row.editable_cells = values
        .iter()
        .map(|value| matches!(value, Cell::Value(_) | Cell::Omitted))
        .collect();
    row
}

impl Row {
    fn new(
        label: String,
        kind: &'static str,
        cells: &[Cell<'_>],
        field: Option<&Field>,
        store: &RecordStore,
    ) -> Self {
        let mut puts = cells
            .iter()
            .filter(|cell| !matches!(cell, Cell::NoOperation | Cell::Removed));
        let different = puts
            .next()
            .is_some_and(|first| puts.any(|cell| cell != first));
        Self {
            label,
            kind,
            cells: cells.iter().map(|cell| cell.label(field, store)).collect(),
            different,
            field: None,
            editable_cells: Vec::new(),
        }
    }
}

impl Cell<'_> {
    fn label(self, field: Option<&Field>, store: &RecordStore) -> String {
        match self {
            Self::NoOperation => "No operation".into(),
            Self::Removed => "No body".into(),
            Self::OmittedComponent => "Component omitted".into(),
            Self::Omitted => match field.and_then(|field| field.default.as_ref()) {
                Some(default) => format!("Omitted · default {default}"),
                None => "Omitted".into(),
            },
            Self::Component => "Present".into(),
            Self::Value(value) => {
                if field.is_some_and(|field| matches!(field.kind, FieldKind::Reference(_)))
                    && let Some(key) = value.as_str().and_then(|key| key.parse::<RecordKey>().ok())
                {
                    return match store.snapshot().outcome(&key) {
                        Lookup::Found(_) => key.to_string(),
                        Lookup::Removed(_) => format!("{key} · target removed"),
                        Lookup::Missing => format!("{key} · target missing"),
                    };
                }
                value.to_string()
            }
        }
    }
}
