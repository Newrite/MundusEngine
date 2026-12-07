use std::collections::BTreeMap;

use bevy_egui::egui;
use mundus_cook::placement_input::{PlacementHistory, PlacementOperation, PlacementVersion};
use mundus_records::{
    Operation, PackageId, PlacementKey, RecordKey, SpaceKey, ValueView, storage::RecordStore,
};

use super::{
    UiAction, Widget, Widgets,
    comparison::{Column, Columns, HistoryView},
    pinned_grid::{self, Cell},
};

const FIELDS: [&str; 9] = [
    "World",
    "Space",
    "Base object",
    "Translation XYZ",
    "Rotation XYZW",
    "Marker",
    "Base alias",
    "Origin label",
    "Canonical source",
];

pub(super) struct Selection {
    pub(super) key: PlacementKey,
    viewed: PackageId,
    columns: Vec<Column>,
    displayed: Vec<usize>,
    mode: Option<Columns>,
    difference_rows: Option<Vec<usize>>,
    name: String,
    locations: Vec<Location>,
    source: Option<String>,
    view: HistoryView,
    grid: pinned_grid::Grid,
}

#[derive(Default)]
struct Location {
    world: String,
    space: String,
}

impl Selection {
    pub(super) fn new(
        key: PlacementKey,
        history: &PlacementHistory,
        store: &RecordStore,
        active: Option<&PackageId>,
    ) -> Option<Self> {
        let entry = history.entry(&key)?;
        let columns = Column::ordered(
            history.order(),
            entry.versions.iter().map(|version| &version.provider),
            active,
        );
        let viewed = active
            .and_then(|id| {
                entry
                    .versions
                    .iter()
                    .find(|version| &version.provider == id)
            })
            .or_else(|| entry.versions.last())?
            .provider
            .clone();
        let package_order: BTreeMap<_, _> = history
            .order()
            .iter()
            .enumerate()
            .map(|(i, id)| (id, i))
            .collect();
        let mut places = BTreeMap::new();
        let mut last_put = None;
        let locations = entry
            .versions
            .iter()
            .map(|version| {
                if let PlacementOperation::Put { space, .. } = &version.operation {
                    last_put = Some((space, package_order[&version.provider]));
                }
                last_put.map_or_else(Location::default, |(space, layer)| {
                    location(space, layer, store, &package_order, &mut places)
                })
            })
            .collect();
        let name = entry
            .source
            .as_ref()
            .map(|source| source.id.as_str())
            .or_else(|| {
                entry
                    .versions
                    .iter()
                    .rev()
                    .find_map(|version| match &version.operation {
                        PlacementOperation::Put { put, .. } => {
                            put.base_alias.as_deref().or(put.origin.as_deref())
                        }
                        PlacementOperation::Remove => None,
                    })
            })
            .unwrap_or("Placement")
            .to_owned();
        let source = entry
            .source
            .as_ref()
            .map(|row| format!("{} / {}", row.id, row.space));
        Some(Self {
            key,
            viewed,
            columns,
            displayed: Vec::new(),
            mode: None,
            difference_rows: None,
            name,
            locations,
            source,
            view: HistoryView::default(),
            grid: pinned_grid::Grid::default(),
        })
    }

    pub(super) fn observation(&self, authority: &PlacementHistory) -> Option<serde_json::Value> {
        let entry = authority.entry(&self.key)?;
        let column = self
            .columns
            .iter()
            .find(|column| column.provider == self.viewed)?;
        let (version, place) = self.column(column, &entry.versions);
        Some(serde_json::json!({
            "viewed": self.viewed,
            "winner": entry.versions.last()?.provider,
            "operation": operation(version),
            "history": self.view.history,
            "differences_only": self.view.differences_only,
            "columns": self.displayed.iter().map(|&index| &self.columns[index].provider).collect::<Vec<_>>(),
            "world": place.map(|place| &place.world),
            "space": place.map(|place| &place.space),
        }))
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        height: f32,
        authority: &PlacementHistory,
        mut widgets: Option<&mut Widgets>,
    ) -> Option<UiAction> {
        let entry = authority.entry(&self.key)?;
        let winner = entry.versions.last()?;
        ui.horizontal_wrapped(|ui| {
            ui.heading(&self.name);
            ui.monospace(self.key.to_string());
        });
        ui.label(format!(
            "Placement  /  Profile winner {}  /  {}",
            winner.provider,
            operation(Some(winner))
        ));
        self.update_columns();
        self.view.toolbar(
            ui,
            entry.versions.len(),
            self.displayed.len(),
            widgets.as_deref_mut(),
        );
        ui.separator();
        let action = if self.view.history {
            if let Some(viewed) = self.view.show_history(
                ui,
                height,
                &self.columns,
                Some(&self.viewed),
                |ui, column| {
                    let (version, place) = column.version.map_or((None, None), |i| {
                        (Some(&entry.versions[i]), Some(&self.locations[i]))
                    });
                    ui.add(egui::Label::new(place_label(version, place)).truncate());
                },
                &mut widgets,
            ) {
                self.viewed = viewed;
            }
            None
        } else {
            self.update_columns();
            self.fields(ui, height, &entry.versions, &mut widgets)
        };
        if let Some(column) = self
            .columns
            .iter()
            .find(|column| column.provider == self.viewed)
        {
            let (version, place) = self.column(column, &entry.versions);
            let line = format!(
                "Viewing {}  /  {}",
                self.viewed,
                place_label(version, place)
            );
            ui.add(egui::Label::new(&line).truncate())
                .on_hover_text(line);
        }
        action
    }

    fn update_columns(&mut self) {
        if self.mode.as_ref() != Some(&self.view.columns) {
            self.displayed = self.view.columns.indices(&self.columns);
            self.mode = Some(self.view.columns.clone());
            self.difference_rows = None;
        }
    }

    fn column<'a>(
        &'a self,
        column: &Column,
        versions: &'a [PlacementVersion],
    ) -> (Option<&'a PlacementVersion>, Option<&'a Location>) {
        column.version.map_or((None, None), |i| {
            (Some(&versions[i]), Some(&self.locations[i]))
        })
    }

    fn fields(
        &mut self,
        ui: &mut egui::Ui,
        height: f32,
        versions: &[PlacementVersion],
        widgets: &mut Option<&mut Widgets>,
    ) -> Option<UiAction> {
        if self.displayed.is_empty() {
            ui.label("Choose versions in History or restore Suggested.");
            return None;
        }
        if self.view.differences_only && self.difference_rows.is_none() {
            self.difference_rows = Some(
                (0..FIELDS.len())
                    .filter(|&row| {
                        let mut values = self.displayed.iter().filter_map(|&i| {
                            let (version, place) = self.column(&self.columns[i], versions);
                            value(row, version?, place, self.source.as_deref())
                        });
                        values
                            .next()
                            .is_some_and(|first| values.any(|value| value != first))
                    })
                    .collect(),
            );
        }
        let differences = self
            .difference_rows
            .as_deref()
            .filter(|_| self.view.differences_only);
        let row_count = differences.map_or(FIELDS.len(), <[usize]>::len);
        let row_at = |row| differences.map_or(row, |rows| rows[row]);
        let mut action = None;
        let mut viewed = None;
        let mut grid = std::mem::take(&mut self.grid);
        ui.push_id(("placement", &self.key), |ui| {
            grid.show(
                ui,
                height,
                row_count,
                self.displayed.iter().map(|&i| &self.columns[i].provider),
                |ui, cell| match cell {
                    Cell::Corner => {
                        ui.strong("Field");
                    }
                    Cell::Header(i) => {
                        let column = &self.columns[self.displayed[i]];
                        let (version, _) = self.column(column, versions);
                        if column.show_header(
                            ui,
                            Some(&self.viewed),
                            false,
                            None,
                            operation(version),
                            widgets,
                        ) {
                            viewed = Some(column.provider.clone());
                        }
                    }
                    Cell::Label(row) => {
                        ui.strong(FIELDS[row_at(row)]);
                    }
                    Cell::Value { row, column } => {
                        let row = row_at(row);
                        let column = &self.columns[self.displayed[column]];
                        let (version, place) = self.column(column, versions);
                        if row == 2
                            && let Some(PlacementVersion {
                                operation: PlacementOperation::Put { put, .. },
                                ..
                            }) = version
                        {
                            let label = put.definition.to_string();
                            let response = ui.link(&label).on_hover_text(label);
                            if column.winner()
                                && let Some(widgets) = widgets
                            {
                                widgets.note(
                                    Widget::WinningPlacementBase,
                                    &response,
                                    ui.clip_rect(),
                                );
                            }
                            if response.clicked() {
                                action = Some(UiAction::Select(put.definition.clone()));
                            }
                        } else {
                            let text = version
                                .and_then(|version| {
                                    value(row, version, place, self.source.as_deref())
                                })
                                .unwrap_or_else(|| {
                                    if version.is_some() {
                                        "No body".into()
                                    } else {
                                        "No operation".into()
                                    }
                                });
                            ui.add(egui::Label::new(&text).truncate())
                                .on_hover_text(text);
                        }
                    }
                },
            )
        });
        self.grid = grid;
        if row_count == 0 {
            ui.label("No field differences");
        }
        if let Some(viewed) = viewed {
            self.viewed = viewed;
        }
        action
    }
}

fn operation(version: Option<&PlacementVersion>) -> &'static str {
    match version.map(|version| &version.operation) {
        Some(PlacementOperation::Put { .. }) => "Put",
        Some(PlacementOperation::Remove) => "Remove",
        None => "No operation",
    }
}

fn place_label(version: Option<&PlacementVersion>, place: Option<&Location>) -> String {
    let Some(place) = place else {
        return "No operation".into();
    };
    let operation = operation(version);
    let at = if operation == "Remove" {
        "Last location"
    } else {
        "Location"
    };
    format!("{operation}  /  {at} {}  /  {}", place.world, place.space)
}

fn value(
    row: usize,
    version: &PlacementVersion,
    location: Option<&Location>,
    source: Option<&str>,
) -> Option<String> {
    let PlacementOperation::Put { put, .. } = &version.operation else {
        return None;
    };
    Some(match row {
        0 => location?.world.clone(),
        1 => location?.space.clone(),
        2 => put.definition.to_string(),
        3 => format!("{:?}", put.pose.translation),
        4 => format!("{:?}", put.pose.rotation),
        5 => put
            .marker
            .as_ref()
            .map_or_else(|| "Omitted".into(), |marker| format!("{marker:?}")),
        6 => put.base_alias.clone().unwrap_or_else(|| "Omitted".into()),
        7 => put.origin.clone().unwrap_or_else(|| "Omitted".into()),
        8 => source.unwrap_or("Standalone placement").to_string(),
        _ => unreachable!("checked placement field"),
    })
}

// Resolve a version's own Space link against the package order that authored it.
// A Remove retains the preceding Put's location for history only.
fn location(
    space: &SpaceKey,
    layer: usize,
    store: &RecordStore,
    order: &BTreeMap<&PackageId, usize>,
    historical: &mut BTreeMap<RecordKey, Vec<mundus_records::storage::RecordVersion>>,
) -> Location {
    let mut place = Location {
        space: space.to_string(),
        world: "World unavailable".into(),
    };
    let key = space.as_record_key();
    let snapshot = store.snapshot();
    let winner_here = snapshot
        .packed_key(key)
        .and_then(|key| snapshot.chain(key))
        .and_then(|chain| chain.last())
        .and_then(|winner| snapshot.package(winner.provider))
        .and_then(|id| order.get(id))
        .is_some_and(|&rank| rank <= layer);
    let (name, world) = if winner_here {
        let fields = store.view(key).map(|view| view.fields());
        let name = fields
            .and_then(|fields| fields.get("id").and_then(ValueView::as_str))
            .map(str::to_owned);
        let world = fields
            .and_then(|fields| fields.get("world").and_then(ValueView::as_reference))
            .map(|reference| reference.key());
        (name, world)
    } else {
        let versions = historical
            .entry(key.clone())
            .or_insert_with(|| store.record_versions(key).unwrap_or_default());
        let body = versions
            .iter()
            .rev()
            .find(|version| {
                order
                    .get(&version.provider)
                    .is_some_and(|&rank| rank <= layer)
            })
            .and_then(|version| {
                (version.operation.op == Operation::Put)
                    .then_some(version.operation.value.as_ref())
                    .flatten()
            });
        let name = body
            .and_then(|body| body.get("id")?.as_str())
            .map(str::to_owned);
        let world = body.and_then(|body| body.get("world")?.as_str()?.parse().ok());
        (name, world)
    };
    if let Some(name) = name {
        place.space = format!("{name} / {space}");
    }
    if let Some(world) = world {
        // The stable World key is the authored provenance. Its current title is
        // only a readable label for that same identity.
        place.world = store
            .view(&world)
            .and_then(|view| view.fields().get("id"))
            .and_then(ValueView::as_str)
            .map_or_else(|| world.to_string(), |name| format!("{name} / {world}"));
    }
    place
}
