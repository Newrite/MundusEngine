use bevy_egui::egui;

use super::*;

#[derive(Default)]
pub(super) struct View {
    pub(super) catalog: catalog::Catalog,
    pub(super) history: comparison::HistoryView,
    pub(super) placement: Option<placement_records::Selection>,
    pub(super) edit_active: bool,
}

impl Workspace {
    pub(super) fn select_placement_for_records(&mut self, key: PlacementKey) {
        let Some(browser) = &self.placement_browser else {
            return;
        };
        self.records_view.placement = placement_records::Selection::new(
            key,
            browser.history(),
            &self.visible,
            self.active.as_ref(),
        );
    }

    pub(super) fn show_records_workspace(
        &mut self,
        ui: &mut egui::Ui,
        busy: bool,
        mut widgets: Option<&mut Widgets>,
    ) -> Option<UiAction> {
        let rect = ui.max_rect();
        let width = (rect.width() * 0.26).clamp(205., 365.);
        let divide = rect.left() + width + 10.;
        let left = egui::Rect::from_min_max(rect.min, egui::pos2(divide - 10., rect.bottom()));
        let right = egui::Rect::from_min_max(egui::pos2(divide + 13., rect.top()), rect.max);
        ui.painter().rect_filled(
            left.expand2(egui::vec2(6., 4.)),
            0.,
            egui::Color32::from_rgb(27, 38, 42),
        );
        ui.painter().vline(
            divide,
            rect.y_range(),
            (1., egui::Color32::from_rgb(69, 84, 86)),
        );
        let selected = self
            .records_view
            .placement
            .as_ref()
            .map(|selection| catalog::Key::Placement(selection.key.clone()))
            .or_else(|| self.selected_key().map(catalog::Key::Record));
        let current = ui
            .scope_builder(
                egui::UiBuilder::new()
                    .id_salt("records navigator")
                    .max_rect(left),
                |ui| {
                    ui.set_clip_rect(left);
                    self.records_view.catalog.show(
                        ui,
                        &self.visible,
                        self.placement_browser
                            .as_ref()
                            .map(placements::Browser::history),
                        self.active.as_ref(),
                        selected.as_ref(),
                        widgets.as_deref_mut(),
                    )
                },
            )
            .inner;
        if let Some(key) = current.filter(|key| Some(key) != selected.as_ref()) {
            match key {
                catalog::Key::Record(key) => return Some(UiAction::Select(key)),
                catalog::Key::Placement(key) => self.select_placement_for_records(key),
            }
        }
        ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt("selected record")
                .max_rect(right),
            |ui| {
                ui.set_clip_rect(right);
                self.show_records_selection(ui, busy, widgets)
            },
        )
        .inner
    }

    fn show_records_selection(
        &mut self,
        ui: &mut egui::Ui,
        busy: bool,
        mut widgets: Option<&mut Widgets>,
    ) -> Option<UiAction> {
        let mut action = self.show_records_actions(ui, busy, widgets.as_deref_mut());
        if !self.status.is_empty() {
            ui.add(egui::Label::new(&self.status).truncate())
                .on_hover_text(&self.status);
        }
        ui.separator();
        let height = (ui.available_height() - 150.).max(56.);
        if let Some(placement) = &mut self.records_view.placement
            && let Some(browser) = &self.placement_browser
        {
            return placement
                .show(ui, height, browser.history(), widgets)
                .or(action);
        }
        if self.records_view.edit_active {
            let store = self.visible.clone();
            egui::ScrollArea::vertical()
                .id_salt("active record editor")
                .max_height(ui.available_height())
                .show(ui, |ui| {
                    ui.spacing_mut().text_edit_width =
                        (ui.available_width() - 160.).clamp(100., 500.);
                    if let Some(id) = &self.active {
                        ui.strong(format!("Editing {id}"));
                    }
                    if let Some(selection) = &self.selection {
                        show_selected_asset(
                            ui,
                            self.resource_inputs.as_ref(),
                            &selection.key,
                            widgets.as_deref_mut(),
                        );
                    }
                    if let Some(selection) = &mut self.selection
                        && let Some(detail) = &mut selection.detail
                    {
                        show_detail(
                            ui,
                            detail,
                            self.active.as_ref(),
                            store.snapshot(),
                            selection.applied_draft,
                            busy,
                            &mut action,
                        );
                    }
                    show_interchange(ui, self, busy, &mut action);
                });
            return action;
        }
        let Self {
            visible,
            active,
            selection,
            viewed_version,
            cell,
            field_drafts,
            records_view,
            packages,
            installed,
            resource_inputs,
            ..
        } = self;
        let Some(selection) = selection else {
            ui.heading("Select a record");
            return action;
        };
        let (Some(detail), Some(comparison)) = (&mut selection.detail, &mut selection.comparison)
        else {
            ui.heading(selection.key.to_string());
            if selection.pending.is_some() {
                ui.spinner();
            }
            return action;
        };
        let Some(winner) = detail.effective() else {
            ui.heading(selection.key.to_string());
            ui.label("No record for this key in the profile.");
            return action;
        };
        ui.horizontal_wrapped(|ui| {
            ui.heading(
                detail
                    .display_name
                    .as_deref()
                    .unwrap_or(winner.operation.schema.as_str()),
            );
            ui.monospace(selection.key.to_string());
        });
        ui.add(
            egui::Label::new(format!(
                "{} v{}  /  Profile winner {}  /  {:?}",
                winner.operation.schema,
                winner.operation.version,
                winner.provider,
                winner.operation.op,
            ))
            .truncate(),
        );
        show_selected_asset(
            ui,
            resource_inputs.as_ref(),
            &selection.key,
            widgets.as_deref_mut(),
        );
        let active_dirty = detail.changed();
        let drafts: BTreeSet<_> = field_drafts
            .iter()
            .filter_map(|((id, key), fields)| {
                (key == &selection.key && fields.changed())
                    .then_some(id.as_ref())
                    .flatten()
                    .cloned()
            })
            .collect();
        let mut visible_access = BTreeMap::new();
        let mut access = |provider: &PackageId| {
            *visible_access.entry(provider.clone()).or_insert_with(|| {
                let package = packages.get(provider);
                commands::ColumnAccess {
                    writable: package.is_some()
                        || installed
                            .as_ref()
                            .is_some_and(|targets| targets.available.contains_key(provider)),
                    dirty: (active.as_ref() == Some(provider) && active_dirty)
                        || drafts.contains(provider)
                        || package.is_some_and(|package| package.record_dirty(&selection.key)),
                }
            })
        };
        let field = cell.as_ref().and_then(|cell| {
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
            access: &mut access,
            selected: cell.as_ref(),
            field_input: field,
            busy,
            installed: installed.is_some(),
            widgets,
        };
        comparison
            .docked(ui, height, &mut records_view.history, &mut inputs)
            .or(action)
    }

    fn show_records_actions(
        &mut self,
        ui: &mut egui::Ui,
        busy: bool,
        widgets: Option<&mut Widgets>,
    ) -> Option<UiAction> {
        let mut action = None;
        ui.horizontal_wrapped(|ui| {
            let editing = &mut self.records_view.edit_active;
            if self.records_view.placement.is_none()
                && ui.selectable_label(*editing, "Active mod editor").clicked()
            {
                *editing = !*editing;
            }
            if ui
                .add_enabled(!busy && !self.undo.is_empty(), egui::Button::new("Undo"))
                .clicked()
            {
                action = Some(UiAction::Undo);
            }
            if ui
                .add_enabled(!busy && !self.redo.is_empty(), egui::Button::new("Redo"))
                .clicked()
            {
                action = Some(UiAction::Redo);
            }
            let save = ui.add_enabled(
                !busy && (self.dirty || self.has_field_draft()),
                egui::Button::new("Review & save packages"),
            );
            if let Some(widgets) = widgets {
                widgets.note(Widget::Save, &save, ui.clip_rect());
            }
            if save.clicked() {
                action = Some(UiAction::Save);
            }
        });
        action
    }

    pub(in crate::editor) fn records_observation(&self) -> serde_json::Value {
        let catalogue = self.records_view.catalog.observation();
        let world_placement_revision = self.placement_selection_revision();
        if let Some(placement) = &self.records_view.placement {
            return serde_json::json!({
                "selected": placement.key,
                "placement": true,
                "placement_version": self.placement_browser.as_ref()
                    .and_then(|browser| placement.observation(browser.history())),
                "catalogue": catalogue,
                "world_placement_revision": world_placement_revision,
            });
        }
        let selection = self.selection.as_ref();
        let asset = selection.and_then(|selection| {
            let resources = self.resource_inputs.as_ref()?.resources.as_ref();
            let source = selected_asset_source(Some(resources), &selection.key)?;
            Some(serde_json::json!({"provider": source.provider, "path": source.path}))
        });
        serde_json::json!({
            "selected": selection.map(|selection| &selection.key),
            "placement": false,
            "asset": asset,
            "viewed": self.viewed_version,
            "history": self.records_view.history.history,
            "differences_only": self.records_view.history.differences_only,
            "catalogue": catalogue,
            "shown": selection.and_then(|selection| selection.comparison.as_ref()).map(|table| table.displayed()),
            "world_placement_revision": world_placement_revision,
        })
    }
}

fn show_selected_asset(
    ui: &mut egui::Ui,
    resources: Option<&ResourceInputs>,
    key: &RecordKey,
    widgets: Option<&mut Widgets>,
) {
    if let Some(source) =
        selected_asset_source(resources.map(|inputs| inputs.resources.as_ref()), key)
    {
        let response = show_asset_source(ui, source);
        if let Some(widgets) = widgets {
            widgets.note_named("asset_source", &key.to_string(), &response, ui.clip_rect());
        }
    }
}
