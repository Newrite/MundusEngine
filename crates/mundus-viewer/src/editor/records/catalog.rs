use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Weak},
};

use bevy::tasks::{IoTaskPool, Task, block_on, poll_once};
use bevy_egui::egui;
use mundus_cook::placement_input::{PlacementHistory, PlacementOperation};
use mundus_records::{
    Operation, PackageId, PlacementKey, RecordKey, SchemaId, StructView, storage::RecordStore,
};
use mundus_world::records_native::BASE_OBJECT_SCHEMA;

use super::{Widget, Widgets};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum Key {
    Record(RecordKey),
    Placement(PlacementKey),
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum Kind {
    Record(SchemaId),
    Placement,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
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
    package_query: String,
    package_matches: Vec<usize>,
    filter_active: Option<PackageId>,
    package: Option<PackageId>,
    active_only: bool,
    removed_only: bool,
    collapsed: BTreeSet<Group>,
    search_collapsed: BTreeSet<Group>,
    filtered: BTreeMap<Kind, BTreeMap<Option<&'static str>, Vec<usize>>>,
    cursor: Option<Node>,
    cursor_row: Option<usize>,
    selected: Option<Key>,
    focus: bool,
    detached: Option<bool>,
    scroll: f32,
    rows: Vec<Row>,
    matches: usize,
}

#[derive(Clone, PartialEq)]
enum Node {
    Branch(Group),
    Entry(Key),
}

const ROW_HEIGHT: f32 = 23.;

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
            "tree_scroll": self.scroll,
            "tree_focused": self.focus,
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
        self.package_matches.clear();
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
        self.filtered.clear();
        self.filter_active = active.cloned();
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
            self.filtered
                .entry(entry.group.kind.clone())
                .or_default()
                .entry(entry.group.subtype)
                .or_default()
                .push(i);
            self.matches += 1;
        }
        self.flatten();
    }

    fn expansion(&self) -> &BTreeSet<Group> {
        if self.query.trim().is_empty() {
            &self.collapsed
        } else {
            &self.search_collapsed
        }
    }

    fn set_expanded(&mut self, group: Group, open: bool) {
        let collapsed = if self.query.trim().is_empty() {
            &mut self.collapsed
        } else {
            &mut self.search_collapsed
        };
        if open {
            collapsed.remove(&group);
        } else {
            collapsed.insert(group);
        }
        self.flatten();
    }

    fn flatten(&mut self) {
        self.rows.clear();
        let collapsed = if self.query.trim().is_empty() {
            &self.collapsed
        } else {
            &self.search_collapsed
        };
        for (kind, subtypes) in &self.filtered {
            let group = Group {
                kind: kind.clone(),
                subtype: None,
            };
            self.rows.push(Row::Branch(
                group.clone(),
                subtypes.values().map(Vec::len).sum(),
            ));
            if collapsed.contains(&group) {
                continue;
            }
            for (subtype, entries) in subtypes {
                if subtype.is_some() {
                    let group = Group {
                        kind: kind.clone(),
                        subtype: *subtype,
                    };
                    let closed = collapsed.contains(&group);
                    self.rows.push(Row::Branch(group, entries.len()));
                    if closed {
                        continue;
                    }
                }
                self.rows.extend(entries.iter().copied().map(Row::Entry));
            }
        }
        self.cursor_row = self.cursor.as_ref().and_then(|node| self.locate(node));
    }

    pub(super) fn reveal_reference(&mut self, key: &RecordKey) {
        let key = Key::Record(key.clone());
        let Some(index) = &self.index else { return };
        let matching = self
            .filtered
            .values()
            .flat_map(BTreeMap::values)
            .flatten()
            .any(|&entry| index.entries[entry].key == key);
        if !matching {
            self.query.clear();
            self.package = None;
            self.active_only = false;
            self.removed_only = false;
            self.filter(self.filter_active.clone().as_ref());
        }
    }

    fn node(&self, row: usize) -> Node {
        match &self.rows[row] {
            Row::Branch(group, _) => Node::Branch(group.clone()),
            Row::Entry(entry) => {
                Node::Entry(self.index.as_ref().unwrap().entries[*entry].key.clone())
            }
        }
    }

    fn locate(&self, node: &Node) -> Option<usize> {
        let index = self.index.as_ref()?;
        self.rows.iter().position(|row| match (row, node) {
            (Row::Branch(group, _), Node::Branch(target)) => group == target,
            (Row::Entry(entry), Node::Entry(key)) => &index.entries[*entry].key == key,
            _ => false,
        })
    }

    fn parent(&self, row: usize) -> Option<usize> {
        let group = match &self.rows[row] {
            Row::Branch(group, _) if group.subtype.is_some() => Group {
                kind: group.kind.clone(),
                subtype: None,
            },
            Row::Entry(entry) => self.index.as_ref()?.entries[*entry].group.clone(),
            _ => return None,
        };
        self.locate(&Node::Branch(group))
    }

    fn reveal_selected(&mut self, selected: &Key) -> Option<usize> {
        let node = Node::Entry(selected.clone());
        if let Some(row) = self.locate(&node) {
            return Some(row);
        }
        let index = self.index.as_ref()?;
        let entry = self
            .filtered
            .values()
            .flat_map(BTreeMap::values)
            .flatten()
            .map(|&entry| &index.entries[entry])
            .find(|entry| &entry.key == selected)?;
        let group = entry.group.clone();
        let root = Group {
            kind: group.kind.clone(),
            subtype: None,
        };
        self.set_expanded(root, true);
        if group.subtype.is_some() {
            self.set_expanded(group, true);
        }
        self.locate(&node)
    }

    fn navigate(&mut self, key: egui::Key, from_search: bool) -> (Option<usize>, Option<Key>) {
        use egui::Key as Press;
        let first = || {
            (!self.query.trim().is_empty() || key == Press::Enter)
                .then(|| {
                    self.rows
                        .iter()
                        .position(|row| matches!(row, Row::Entry(_)))
                })
                .flatten()
                .or_else(|| (!self.rows.is_empty()).then_some(0))
        };
        let current = if from_search {
            first()
        } else {
            self.cursor_row
        };
        let Some(row) = current.or_else(first) else {
            return (None, None);
        };
        let last = self.rows.len() - 1;
        let next = match (key, &self.rows[row]) {
            (Press::ArrowUp, _) => row.saturating_sub(1),
            (Press::ArrowDown, _) if current.is_some() && !from_search => (row + 1).min(last),
            (Press::Home, _) => 0,
            (Press::End, _) => last,
            (Press::ArrowLeft, Row::Branch(group, _)) if !self.expansion().contains(group) => {
                self.set_expanded(group.clone(), false);
                row
            }
            (Press::ArrowLeft, _) => self.parent(row).unwrap_or(row),
            (Press::ArrowRight | Press::Enter | Press::Space, Row::Branch(group, _)) => {
                let closed = self.expansion().contains(group);
                if key == Press::ArrowRight && !closed {
                    (row + 1).min(last)
                } else {
                    self.set_expanded(group.clone(), closed);
                    row
                }
            }
            _ => row,
        };
        let node = self.node(next);
        let selection = match &node {
            Node::Entry(key) => Some(key.clone()),
            Node::Branch(_) => None,
        };
        self.cursor = Some(node);
        self.cursor_row = Some(next);
        (Some(next), selection)
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        store: &Arc<RecordStore>,
        placements: Option<&Arc<PlacementHistory>>,
        active: Option<&PackageId>,
        selected: Option<&Key>,
        detached: bool,
        mut widgets: Option<&mut Widgets>,
    ) -> Option<Key> {
        let refreshed = self.refresh(store, placements);
        let search_id = ui.make_persistent_id("find record");
        if !ui.ctx().any_popup_open()
            && ui.input_mut(|input| {
                input.focused && input.consume_key(egui::Modifiers::COMMAND, egui::Key::F)
            })
        {
            ui.memory_mut(|memory| memory.request_focus(search_id));
        }
        let search_was_focused = ui.memory(|memory| memory.has_focus(search_id));
        let search = ui.add(
            egui::TextEdit::singleline(&mut self.query)
                .id(search_id)
                .hint_text("Find name, Editor ID, or key")
                .desired_width(ui.available_width()),
        );
        if let Some(widgets) = &mut widgets {
            widgets.note(Widget::RecordSearch, &search, ui.clip_rect());
        }
        let Some(index) = &self.index else {
            ui.spinner();
            ui.ctx().request_repaint();
            return None;
        };
        let mut changed = search.changed();
        let package = self.package.clone();
        let package_picker = egui::ComboBox::from_id_salt("records package")
            .selected_text(package.as_ref().map_or("All packages", PackageId::as_str))
            .truncate()
            .width(ui.available_width())
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show_ui(ui, |ui| {
                let filter = ui.add(
                    egui::TextEdit::singleline(&mut self.package_query)
                        .hint_text("Find package")
                        .desired_width(ui.available_width()),
                );
                if filter.changed() || self.package_matches.is_empty() || refreshed {
                    let query = self.package_query.trim().to_ascii_lowercase();
                    self.package_matches = index
                        .packages
                        .iter()
                        .enumerate()
                        .filter_map(|(i, id)| id.as_str().contains(&query).then_some(i))
                        .collect();
                }
                let all = ui.selectable_label(package.is_none(), "All packages");
                if let Some(widgets) = &mut widgets {
                    widgets.note(Widget::RecordAllPackages, &all, ui.clip_rect());
                }
                if all.clicked() {
                    self.package = None;
                    ui.close();
                }
                let area = egui::ScrollArea::vertical()
                    .max_height(280.)
                    .auto_shrink(false);
                let area = if filter.changed() {
                    area.vertical_scroll_offset(0.)
                } else {
                    area
                };
                area.show_rows(ui, 20., self.package_matches.len(), |ui, rows| {
                    for &position in &self.package_matches[rows] {
                        let id = &index.packages[position];
                        let response =
                            ui.selectable_label(package.as_ref() == Some(id), id.as_str());
                        if response.clicked() {
                            self.package = Some(id.clone());
                            ui.close();
                        }
                        if let Some(widgets) = &mut widgets {
                            widgets.note_named(
                                "record_package",
                                id.as_str(),
                                &response,
                                ui.clip_rect(),
                            );
                        }
                    }
                });
                if self.package_matches.is_empty() {
                    ui.weak("No matching packages");
                }
            });
        if let Some(widgets) = &mut widgets {
            widgets.note(
                Widget::RecordPackageFilter,
                &package_picker.response,
                ui.clip_rect(),
            );
        }
        changed |= package != self.package;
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
        if changed || refreshed || self.filter_active.as_ref() != active {
            self.filter(active);
        }
        let index = self.index.as_ref().unwrap();
        ui.small(format!(
            "{} of {} keys  ·  {} packages",
            self.matches,
            index.entries.len(),
            index.packages.len()
        ));
        ui.separator();
        let tree = ui.interact(
            ui.available_rect_before_wrap(),
            ui.make_persistent_id("record tree focus"),
            egui::Sense::focusable_noninteractive(),
        );
        if self
            .detached
            .replace(detached)
            .is_some_and(|previous| previous != detached)
            && self.cursor.is_some()
        {
            tree.request_focus();
        }
        ui.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                tree.id,
                egui::EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    ..Default::default()
                },
            );
        });
        let mut scroll_to = None;
        if selected != self.selected.as_ref() || refreshed {
            self.selected = selected.cloned();
            if let Some(selected) = selected {
                let node = Node::Entry(selected.clone());
                if !tree.has_focus() || self.cursor.as_ref() != Some(&node) {
                    scroll_to = self.reveal_selected(selected);
                    if scroll_to.is_some() {
                        self.cursor = Some(node);
                        self.cursor_row = scroll_to;
                    }
                }
            }
        }
        let mut selection = None;
        if !ui.ctx().any_popup_open() {
            let from_search = search_was_focused || search.has_focus();
            let keys: &[egui::Key] = if from_search {
                &[egui::Key::ArrowDown, egui::Key::Enter]
            } else if tree.has_focus() {
                &[
                    egui::Key::ArrowUp,
                    egui::Key::ArrowDown,
                    egui::Key::ArrowLeft,
                    egui::Key::ArrowRight,
                    egui::Key::Home,
                    egui::Key::End,
                    egui::Key::Enter,
                    egui::Key::Space,
                ]
            } else {
                &[]
            };
            let key = ui.input_mut(|input| {
                if !input.focused {
                    return None;
                }
                keys.iter()
                    .copied()
                    .find(|&key| input.consume_key(egui::Modifiers::NONE, key))
            });
            if let Some(key) = key {
                tree.request_focus();
                (scroll_to, selection) = self.navigate(key, from_search);
            }
        }
        if self.matches == 0 {
            ui.label("No matching keys");
        }
        let height = ui.available_height();
        let stride = ROW_HEIGHT + ui.spacing().item_spacing.y;
        let reveal =
            scroll_to.map(|row| reveal_offset(self.scroll, row as f32 * stride, height, stride));
        let focused = tree.has_focus();
        let mut clicked = None;
        let index = self.index.as_ref().unwrap();
        let collapsed = self.expansion();
        let output = egui::ScrollArea::vertical()
            .id_salt("records tree")
            .auto_shrink(false)
            .vertical_scroll_offset(reveal.unwrap_or(if changed { 0. } else { self.scroll }))
            .show_rows(ui, ROW_HEIGHT, self.rows.len(), |ui, rows| {
                for row_index in rows {
                    match &self.rows[row_index] {
                        Row::Branch(group, count) => {
                            let closed = collapsed.contains(group);
                            let name = group.subtype.unwrap_or_else(|| group.kind.label());
                            let node = Node::Branch(group.clone());
                            let response = tree_row(
                                ui,
                                ui.make_persistent_id(group),
                                RowLabel {
                                    name,
                                    secondary: &count.to_string(),
                                    depth: usize::from(group.subtype.is_some()),
                                    closed: Some(closed),
                                    selected: false,
                                    focused: focused && self.cursor.as_ref() == Some(&node),
                                },
                            );
                            if response.clicked() {
                                clicked = Some((row_index, node));
                            }
                            if let Kind::Record(id) = &group.kind {
                                response.on_hover_text(id.as_str());
                            }
                        }
                        Row::Entry(i) => {
                            let entry = &index.entries[*i];
                            let suffix = if entry.removed {
                                "Removed".to_owned()
                            } else if entry.providers.len() > 1 {
                                format!("{} versions", entry.providers.len())
                            } else {
                                entry
                                    .address
                                    .rsplit(':')
                                    .next()
                                    .unwrap_or(&entry.address)
                                    .to_owned()
                            };
                            let node = Node::Entry(entry.key.clone());
                            let response = tree_row(
                                ui,
                                ui.make_persistent_id(&entry.key),
                                RowLabel {
                                    name: &entry.name,
                                    secondary: &suffix,
                                    depth: if entry.group.subtype.is_some() { 2 } else { 1 },
                                    closed: None,
                                    selected: selected == Some(&entry.key),
                                    focused: focused && self.cursor.as_ref() == Some(&node),
                                },
                            );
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
                                clicked = Some((row_index, node));
                            }
                            response.on_hover_ui(|ui| {
                                ui.strong(&entry.name);
                                if let Some(id) =
                                    entry.editor_id.as_deref().filter(|id| *id != entry.name)
                                {
                                    ui.label(id);
                                }
                                ui.monospace(&entry.address);
                                ui.label(format!("{} operations", entry.providers.len()));
                            });
                        }
                    }
                }
            });
        self.scroll = output.state.offset.y;
        if let Some((row, node)) = clicked {
            tree.request_focus();
            self.cursor = Some(node.clone());
            self.cursor_row = Some(row);
            match node {
                Node::Branch(group) => {
                    let open = self.expansion().contains(&group);
                    self.set_expanded(group, open);
                }
                Node::Entry(key) => selection = Some(key),
            }
        }
        self.focus = tree.has_focus();
        selection
    }
}

fn reveal_offset(current: f32, top: f32, height: f32, stride: f32) -> f32 {
    // When only a partial row fits, keep its leading edge visible.
    current.clamp((top + stride - height).clamp(0., top), top)
}

struct RowLabel<'a> {
    name: &'a str,
    secondary: &'a str,
    depth: usize,
    closed: Option<bool>,
    selected: bool,
    focused: bool,
}

fn tree_row(ui: &mut egui::Ui, id: egui::Id, label: RowLabel<'_>) -> egui::Response {
    let (_, rect) = ui.allocate_space(egui::vec2(ui.available_width(), ROW_HEIGHT));
    let response = ui.interact(rect, id, egui::Sense::CLICK);
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Button,
            ui.is_enabled(),
            label.selected,
            label.name,
        )
    });
    let visual = ui.visuals();
    if label.selected || response.hovered() {
        let fill = if label.selected {
            visual.selection.bg_fill
        } else {
            visual.widgets.hovered.weak_bg_fill
        };
        ui.painter().rect_filled(rect.shrink(1.), 3., fill);
    }
    if label.focused {
        ui.painter().rect_stroke(
            rect.shrink(1.),
            3.,
            visual.selection.stroke,
            egui::StrokeKind::Inside,
        );
    }
    let indent = rect.left() + 6. + label.depth as f32 * 13.;
    if let Some(closed) = label.closed {
        let center = egui::pos2(indent + 4., rect.center().y);
        let points = if closed {
            [
                egui::vec2(-2., -4.),
                egui::vec2(2., 0.),
                egui::vec2(-2., 4.),
            ]
        } else {
            [
                egui::vec2(-4., -2.),
                egui::vec2(0., 2.),
                egui::vec2(4., -2.),
            ]
        };
        ui.painter().add(egui::Shape::line(
            points.into_iter().map(|point| center + point).collect(),
            egui::Stroke::new(1.3, visual.text_color()),
        ));
    }
    let foreground = if label.selected {
        visual.selection.stroke.color
    } else {
        visual.text_color()
    };
    let secondary = ui.painter().layout_no_wrap(
        label.secondary.to_owned(),
        egui::TextStyle::Small.resolve(ui.style()),
        if label.selected {
            foreground
        } else {
            visual.weak_text_color()
        },
    );
    let right = rect.right() - secondary.size().x - 6.;
    if right - indent > 90. || label.closed.is_some() {
        ui.painter().galley(
            egui::pos2(right, rect.center().y - secondary.size().y / 2.),
            secondary,
            foreground,
        );
    }
    let left = indent + 13.;
    let right = if right - indent > 90. || label.closed.is_some() {
        right - 6.
    } else {
        rect.right() - 6.
    };
    let name = egui::Rect::from_min_max(
        egui::pos2(left, rect.top()),
        egui::pos2(right.max(left), rect.bottom()),
    );
    ui.scope_builder(
        egui::UiBuilder::new()
            .id_salt(id)
            .max_rect(name)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| {
            ui.add(
                egui::Label::new(egui::RichText::new(label.name).color(foreground))
                    .truncate()
                    .selectable(false),
            );
        },
    );
    response
}

pub(super) fn record_name<'a>(schema: &str, fields: StructView<'a>) -> Option<&'a str> {
    fields
        .get("name")
        .or_else(|| {
            matches!(
                schema,
                "mundus.native.world" | "mundus.native.space" | "mundus.native.portal"
            )
            .then(|| fields.get("id"))
            .flatten()
        })
        .and_then(|value| value.as_str())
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
            let name = fields.and_then(|fields| record_name(winner.schema.as_str(), fields));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_row_click_over_text_goes_to_the_row() {
        let context = egui::Context::default();
        let frame = |events| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320., 120.),
                )),
                events,
                ..Default::default()
            };
            let mut observed = None;
            let _ = context.run_ui(input, |ui| {
                let response = tree_row(
                    ui,
                    egui::Id::new("material"),
                    RowLabel {
                        name: "Courtyard portal material",
                        secondary: "0x32",
                        depth: 1,
                        closed: None,
                        selected: false,
                        focused: false,
                    },
                );
                observed = Some((response.rect, response.clicked()));
            });
            observed.unwrap()
        };
        let row = frame(Vec::new()).0;
        let pos = egui::pos2(row.left() + 55., row.center().y);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![egui::Event::PointerMoved(pos), button(true)]);
        assert!(frame(vec![button(false)]).1);
    }

    #[test]
    fn revealing_a_row_in_a_short_tree_aligns_its_top_edge() {
        assert_eq!(reveal_offset(830., 100., 12., 27.), 100.);
        assert_eq!(reveal_offset(0., 100., 12., 27.), 100.);
        assert_eq!(reveal_offset(35., 100., 80., 27.), 47.);
        assert_eq!(reveal_offset(62., 100., 80., 27.), 62.);
    }

    #[test]
    fn tree_retains_its_keyboard_node_when_filtered_and_rebuilt() {
        let kind = Kind::Record(BASE_OBJECT_SCHEMA.parse().unwrap());
        let subtype = Group {
            kind: kind.clone(),
            subtype: Some("Model geometry"),
        };
        let key = Key::Record("mundus.base:0x1".parse().unwrap());
        let mut catalog = Catalog {
            cursor: Some(Node::Branch(subtype.clone())),
            index: Some(Index {
                entries: vec![Entry {
                    key: key.clone(),
                    group: subtype.clone(),
                    name: "Guard".into(),
                    editor_id: None,
                    address: "mundus.base:0x1".into(),
                    search: "guard".into(),
                    providers: vec![0],
                    removed: false,
                }],
                packages: vec!["mundus.base".parse().unwrap()],
            }),
            ..Default::default()
        };
        catalog.filter(None);
        assert_eq!(catalog.cursor_row, Some(1));
        assert_eq!(
            catalog.navigate(egui::Key::ArrowLeft, false),
            (Some(1), None)
        );
        assert!(catalog.collapsed.contains(&subtype));
        assert_eq!(catalog.rows.len(), 2);
        catalog.query = "guard".into();
        catalog.filter(None);
        assert_eq!(
            catalog.navigate(egui::Key::Enter, true),
            (Some(2), Some(key))
        );
        catalog.query.clear();
        catalog.filter(None);
        assert_eq!(catalog.rows.len(), 2);
        assert_eq!(catalog.cursor_row, None);
    }
}
