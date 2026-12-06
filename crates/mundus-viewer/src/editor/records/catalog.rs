use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
};

use bevy::tasks::{IoTaskPool, Task, block_on, poll_once};
use bevy_egui::egui;
use mundus_cook::placement_input::{PlacementHistory, PlacementOperation};
use mundus_records::{
    Operation, PackageId, PlacementKey, RecordKey, SchemaId, storage::RecordStore,
};
use mundus_world::records_native::BASE_OBJECT_SCHEMA;

use super::{Widget, Widgets};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Key {
    Record(RecordKey),
    Placement(PlacementKey),
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
enum Kind {
    Record(SchemaId),
    Placement,
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
struct Group {
    kind: Kind,
    subtype: Option<&'static str>,
}

struct Entry {
    key: Key,
    group: Group,
    name: String,
    editor_id: Option<String>,
    address: String,
    search: String,
    providers: Vec<usize>,
    removed: bool,
}

struct Index {
    entries: Vec<Entry>,
    packages: Vec<PackageId>,
}

#[derive(Default)]
pub(super) struct Catalog {
    source: Option<Weak<RecordStore>>,
    pending: Option<Task<Index>>,
    index: Option<Index>,
    query: String,
    package: Option<PackageId>,
    active_only: bool,
    removed_only: bool,
    collapsed: BTreeSet<Group>,
    rows: Vec<Row>,
    matches: usize,
}

enum Row {
    Branch(Group, usize),
    Entry(usize),
}

impl Catalog {
    pub(super) fn observation(&self) -> serde_json::Value {
        serde_json::json!({
            "query": self.query,
            "package": self.package,
            "active_only": self.active_only,
            "removed_only": self.removed_only,
            "matches": self.matches,
            "keys": self.index.as_ref().map(|index| index.entries.len()),
            "packages": self.index.as_ref().map(|index| index.packages.len()),
        })
    }

    pub(super) fn invalidate(&mut self) {
        self.source = None;
    }

    fn refresh(
        &mut self,
        store: &Arc<RecordStore>,
        placements: Option<&Arc<PlacementHistory>>,
    ) -> bool {
        let current = Arc::downgrade(store);
        if self.source.as_ref().is_none_or(|old| !old.ptr_eq(&current)) {
            self.source = Some(current);
            let store = Arc::clone(store);
            let placements = placements.cloned();
            self.pending = Some(
                IoTaskPool::get().spawn(async move { Index::new(&store, placements.as_deref()) }),
            );
            self.index = None;
        }
        let Some(index) = self
            .pending
            .as_mut()
            .and_then(|task| block_on(poll_once(task)))
        else {
            return false;
        };
        self.pending = None;
        if self
            .package
            .as_ref()
            .is_some_and(|id| !index.packages.contains(id))
        {
            self.package = None;
        }
        self.index = Some(index);
        true
    }

    fn filter(&mut self, active: Option<&PackageId>) {
        self.rows.clear();
        self.matches = 0;
        let Some(index) = &self.index else { return };
        let package = self
            .package
            .as_ref()
            .map(|id| index.packages.iter().position(|p| p == id));
        let active = self
            .active_only
            .then(|| active.and_then(|id| index.packages.iter().position(|p| p == id)));
        let query = self.query.trim().to_lowercase();
        let address = query.parse::<RecordKey>().ok().map(|key| key.to_string());
        let mut groups = BTreeMap::<_, BTreeMap<_, Vec<_>>>::new();
        for (i, entry) in index.entries.iter().enumerate() {
            if (self.removed_only && !entry.removed)
                || [package, active]
                    .into_iter()
                    .flatten()
                    .any(|id| id.is_none_or(|id| entry.providers.binary_search(&id).is_err()))
                || address.as_ref().map_or_else(
                    || !entry.search.contains(&query),
                    |address| &entry.address != address,
                )
            {
                continue;
            }
            groups
                .entry(&entry.group.kind)
                .or_default()
                .entry(entry.group.subtype)
                .or_default()
                .push(i);
            self.matches += 1;
        }
        for (kind, subtypes) in groups {
            let group = Group {
                kind: kind.clone(),
                subtype: None,
            };
            self.rows.push(Row::Branch(
                group.clone(),
                subtypes.values().map(Vec::len).sum(),
            ));
            if self.collapsed.contains(&group) {
                continue;
            }
            for (subtype, entries) in subtypes {
                if subtype.is_some() {
                    let group = Group {
                        kind: kind.clone(),
                        subtype,
                    };
                    let collapsed = self.collapsed.contains(&group);
                    self.rows.push(Row::Branch(group, entries.len()));
                    if collapsed {
                        continue;
                    }
                }
                self.rows.extend(entries.into_iter().map(Row::Entry));
            }
        }
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        store: &Arc<RecordStore>,
        placements: Option<&Arc<PlacementHistory>>,
        active: Option<&PackageId>,
        selected: Option<&Key>,
        mut widgets: Option<&mut Widgets>,
    ) -> Option<Key> {
        let refreshed = self.refresh(store, placements);
        ui.heading(egui::RichText::new("Record types").strong());
        let search = ui.add(
            egui::TextEdit::singleline(&mut self.query)
                .hint_text("Name, Editor ID, or key")
                .desired_width(ui.available_width()),
        );
        if let Some(widgets) = &mut widgets {
            widgets.note(Widget::RecordSearch, &search, ui.clip_rect());
        }
        let mut changed = search.changed();
        let Some(index) = &self.index else {
            ui.spinner();
            ui.ctx().request_repaint();
            return None;
        };
        let package = egui::ComboBox::from_id_salt("records package")
            .selected_text(
                self.package
                    .as_ref()
                    .map_or("All packages", PackageId::as_str),
            )
            .width(ui.available_width() - 10.)
            .show_ui(ui, |ui| {
                let all = ui.selectable_value(&mut self.package, None, "All packages");
                changed |= all.changed();
                if let Some(widgets) = &mut widgets {
                    widgets.note(Widget::RecordAllPackages, &all, ui.clip_rect());
                }
                egui::ScrollArea::vertical().max_height(280.).show_rows(
                    ui,
                    22.,
                    index.packages.len(),
                    |ui, rows| {
                        for id in &index.packages[rows] {
                            let response = ui.selectable_value(
                                &mut self.package,
                                Some(id.clone()),
                                id.as_str(),
                            );
                            changed |= response.changed();
                            if let Some(widgets) = &mut widgets {
                                widgets.note_named(
                                    "record_package",
                                    id.as_str(),
                                    &response,
                                    ui.clip_rect(),
                                );
                            }
                        }
                    },
                );
            });
        if let Some(widgets) = &mut widgets {
            widgets.note(
                Widget::RecordPackageFilter,
                &package.response,
                ui.clip_rect(),
            );
        }
        ui.horizontal_wrapped(|ui| {
            let response = ui.add_enabled(
                active.is_some(),
                egui::Checkbox::new(&mut self.active_only, "Active mod changes"),
            );
            changed |= response.changed();
            if let Some(widgets) = &mut widgets {
                widgets.note(Widget::RecordActiveOnly, &response, ui.clip_rect());
            }
            changed |= ui
                .checkbox(&mut self.removed_only, "Removed only")
                .changed();
        });
        if changed || refreshed {
            self.filter(active);
        }
        ui.small(format!(
            "{} of {} keys  /  {} packages",
            self.matches,
            self.index.as_ref()?.entries.len(),
            self.index.as_ref()?.packages.len()
        ));
        ui.separator();
        let mut selection = None;
        let mut group_toggled = false;
        let index = self.index.as_ref()?;
        if self.matches == 0 {
            ui.label("No matching keys");
        }
        egui::ScrollArea::vertical()
            .id_salt((
                "records tree",
                &self.query,
                &self.package,
                self.active_only,
                self.removed_only,
            ))
            .auto_shrink(false)
            .show_rows(ui, 39., self.rows.len(), |ui, rows| {
                for row in &self.rows[rows] {
                    match row {
                        Row::Branch(group, count) => {
                            let closed = self.collapsed.contains(group);
                            let name = group.subtype.unwrap_or_else(|| group.kind.label());
                            let indent = if group.subtype.is_some() { "    " } else { "" };
                            let label = format!(
                                "{indent}{}  {name}  ({count})",
                                if closed { "+" } else { "-" }
                            );
                            let response = ui.add_sized(
                                [ui.available_width(), 39.],
                                egui::Button::new(egui::RichText::new(label).strong())
                                    .truncate()
                                    .frame(false),
                            );
                            if let Kind::Record(id) = &group.kind {
                                response.clone().on_hover_text(id.as_str());
                            }
                            if response.clicked() {
                                if closed {
                                    self.collapsed.remove(group);
                                } else {
                                    self.collapsed.insert(group.clone());
                                }
                                group_toggled = true;
                            }
                        }
                        Row::Entry(i) => {
                            let entry = &index.entries[*i];
                            let status = if entry.removed {
                                "Removed".to_owned()
                            } else {
                                format!("{} versions", entry.providers.len())
                            };
                            let mut label =
                                format!("{}\n{}  /  {status}", entry.name, entry.address);
                            if let Some(id) =
                                entry.editor_id.as_deref().filter(|id| *id != entry.name)
                            {
                                label = format!(
                                    "{}  /  {id}\n{}  /  {status}",
                                    entry.name, entry.address
                                );
                            }
                            ui.push_id(*i, |ui| {
                                let response = ui
                                    .add_sized(
                                        [ui.available_width(), 39.],
                                        egui::Button::selectable(
                                            selected == Some(&entry.key),
                                            label,
                                        )
                                        .wrap_mode(egui::TextWrapMode::Extend),
                                    )
                                    .on_hover_text(format!("{}\n{}", entry.name, entry.address));
                                if let Some(widgets) = &mut widgets {
                                    widgets.note_named(
                                        match entry.key {
                                            Key::Record(_) => "record_result",
                                            Key::Placement(_) => "placement_result",
                                        },
                                        &entry.address,
                                        &response,
                                        ui.clip_rect(),
                                    );
                                }
                                if response.clicked() {
                                    selection = Some(entry.key.clone());
                                }
                            });
                        }
                    }
                }
            });
        if group_toggled {
            self.filter(active);
        }
        selection
    }
}

impl Index {
    fn new(store: &RecordStore, placements: Option<&PlacementHistory>) -> Self {
        let snapshot = store.snapshot();
        let packages: Vec<_> = snapshot
            .load_order()
            .iter()
            .map(|&symbol| snapshot.package(symbol).expect("accepted package").clone())
            .collect();
        let order: BTreeMap<_, _> = packages.iter().enumerate().map(|(i, id)| (id, i)).collect();
        let mut entries = Vec::with_capacity(
            snapshot.entries().len() + placements.map_or(0, |history| history.keys().len()),
        );
        for winner in snapshot.entries() {
            let key = snapshot.key(winner.key).expect("accepted record key");
            let chain = snapshot.chain(winner.key).expect("accepted chain");
            let put = chain
                .iter()
                .rev()
                .find(|candidate| candidate.op == Operation::Put);
            let fields = store.view_winner(winner).ok().map(|view| view.fields());
            let editor_id = put.and_then(|put| put.editor_id.clone());
            let name = fields.and_then(|fields| {
                fields
                    .get("name")
                    .or_else(|| {
                        matches!(
                            winner.schema.as_str(),
                            "mundus.native.world" | "mundus.native.space" | "mundus.native.portal"
                        )
                        .then(|| fields.get("id"))
                        .flatten()
                    })
                    .and_then(|value| value.as_str())
            });
            let subtype = if winner.schema.as_str() == BASE_OBJECT_SCHEMA {
                fields
                    .and_then(|fields| {
                        fields
                            .get("visual")?
                            .as_struct()?
                            .get("geometry")?
                            .as_struct()?
                            .get("kind")?
                            .as_str()
                    })
                    .and_then(|kind| match kind {
                        "model" => Some("Model geometry"),
                        "mesh" => Some("Mesh geometry"),
                        "box" | "sphere" | "cylinder" => Some("Primitives"),
                        _ => None,
                    })
            } else {
                None
            };
            let address = key.to_string();
            let name = name.or(editor_id.as_deref()).unwrap_or(&address).to_owned();
            let mut search = format!("{address}\n{name}");
            for id in chain
                .iter()
                .filter_map(|candidate| candidate.editor_id.as_ref())
            {
                search.push('\n');
                search.push_str(id);
            }
            entries.push(Entry {
                key: Key::Record(key),
                group: Group {
                    kind: Kind::Record(winner.schema.clone()),
                    subtype,
                },
                name,
                editor_id,
                address,
                search: search.to_lowercase(),
                providers: chain
                    .iter()
                    .map(|candidate| {
                        order[snapshot
                            .package(candidate.provider)
                            .expect("accepted provider")]
                    })
                    .collect(),
                removed: winner.op == Operation::Remove,
            });
        }
        if let Some(history) = placements {
            for key in history.keys() {
                let entry = history.entry(key).expect("indexed placement");
                let Some(winner) = entry.versions.last() else {
                    continue;
                };
                let address = key.to_string();
                let mut name = None;
                let mut search = address.clone();
                for version in &entry.versions {
                    let PlacementOperation::Put { put, .. } = &version.operation else {
                        continue;
                    };
                    for text in [put.base_alias.as_deref(), put.origin.as_deref()]
                        .into_iter()
                        .flatten()
                    {
                        search.push('\n');
                        search.push_str(text);
                        name = Some(text);
                    }
                }
                if let Some(source) = &entry.source {
                    search.push('\n');
                    search.push_str(&source.id);
                    name = Some(&source.id);
                }
                entries.push(Entry {
                    key: Key::Placement(key.clone()),
                    group: Group {
                        kind: Kind::Placement,
                        subtype: None,
                    },
                    name: name.unwrap_or(&address).to_owned(),
                    editor_id: None,
                    address,
                    search: search.to_lowercase(),
                    providers: entry
                        .versions
                        .iter()
                        .filter_map(|version| order.get(&version.provider).copied())
                        .collect(),
                    removed: winner.operation == PlacementOperation::Remove,
                });
            }
        }
        entries
            .sort_by(|a, b| (&a.group, &a.name, &a.address).cmp(&(&b.group, &b.name, &b.address)));
        Self { entries, packages }
    }
}

impl Kind {
    fn label(&self) -> &str {
        match self {
            Self::Placement => "Placements",
            Self::Record(id) => match id.as_str() {
                "mundus.game.weapon-definition" => "Weapons",
                BASE_OBJECT_SCHEMA => "Base objects",
                "mundus.native.material" => "Materials",
                "mundus.native.world" => "Worlds",
                "mundus.native.space" => "Spaces",
                "mundus.native.portal" => "Portals",
                "mundus.native.model" => "Models",
                "mundus.native.image" => "Images",
                "mundus.native.texture" => "Textures",
                _ => id.as_str(),
            },
        }
    }
}
