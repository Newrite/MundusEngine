//! Review the package documents and field input using the Records save transaction.

use std::path::Path;

use super::*;

impl Workspace {
    pub(super) fn show_changes(
        &mut self,
        ui: &mut egui::Ui,
        busy: bool,
        mut widgets: Option<&mut Widgets>,
    ) -> Option<UiAction> {
        if self.save_selection.is_none() {
            self.open_save();
        }
        let mut selection = self.save_selection.take().expect("open package review");
        let mut drafts: BTreeMap<Option<&PackageId>, BTreeMap<&RecordKey, &DraftFields>> =
            BTreeMap::new();
        for (owner, key, fields) in self.unapplied_fields() {
            drafts.entry(owner).or_default().insert(key, fields);
        }
        let untargeted = drafts.remove(&None);
        let has_untargeted = untargeted.is_some();
        let ids: BTreeSet<&PackageId> = self
            .packages
            .iter()
            .filter(|(_, package)| package.dirty())
            .map(|(id, _)| id)
            .chain(drafts.keys().filter_map(|id| *id))
            .chain(selection.results.keys())
            .collect();
        selection
            .selected
            .retain(|id| self.packages.get(id).is_some_and(PackageEdit::dirty));

        let mut action = None;
        ui.separator();
        ui.strong("Record packages");
        if !self.status.is_empty() {
            ui.add(egui::Label::new(&self.status).truncate())
                .on_hover_text(&self.status);
        }
        egui::ScrollArea::vertical()
            .id_salt("records package changes")
            .max_height((ui.available_height() - 48.).max(60.))
            .show(ui, |ui| {
                if ids.is_empty() && untargeted.is_none() {
                    ui.label("No record changes.");
                }
                for id in ids {
                    let package = self.packages.get(id);
                    let input = drafts.get(&Some(id));
                    let applied = package.is_some_and(PackageEdit::dirty);
                    let pending = input.is_some();
                    ui.push_id(id, |ui| {
                        let mut checked = applied && !pending && selection.selected.contains(id);
                        ui.horizontal_wrapped(|ui| {
                            let checkbox = ui.add_enabled(
                                !busy && applied && !pending,
                                egui::Checkbox::new(
                                    &mut checked,
                                    egui::RichText::new(id.as_str()).strong(),
                                ),
                            );
                            if let Some(widgets) = &mut widgets {
                                widgets.note_named(
                                    "save_package",
                                    id.as_str(),
                                    &checkbox,
                                    ui.clip_rect(),
                                );
                            }
                            if checkbox.changed() {
                                if checked {
                                    selection.selected.insert(id.clone());
                                } else {
                                    selection.selected.remove(id);
                                }
                            }
                            if let Some(status) = match (applied, pending, checked) {
                                (_, true, _) => Some("Apply field input before saving"),
                                (true, false, true) => Some("Selected for publishing"),
                                (true, false, false) => Some("Applied · unsaved"),
                                _ => None,
                            } {
                                let response = ui.label(status);
                                if let Some(widgets) = &mut widgets {
                                    widgets.note_named(
                                        "package_status",
                                        &format!("{id}/{status}"),
                                        &response,
                                        ui.clip_rect(),
                                    );
                                }
                            }
                        });
                        if let Some(path) = self.publication_path(id, package) {
                            ui.label(path.display().to_string());
                        }
                        if let Some(installed) = &self.installed
                            && let Some(target) = installed.available.get(id)
                            && let Ok(folder) = target
                                .directory()
                                .strip_prefix(installed.session.root.path())
                            && !installed
                                .disk
                                .installed()
                                .profile
                                .packages
                                .iter()
                                .any(|enabled| enabled == folder)
                        {
                            ui.label("Disabled in saved Game profile");
                        }
                        if let Some(outcome) = selection.results.get(id) {
                            let response = match outcome {
                                Ok(()) => ui.label("Last save · Published"),
                                Err(error) => ui.colored_label(ui.visuals().error_fg_color, error),
                            };
                            if let Some(widgets) = &mut widgets {
                                widgets.note_named(
                                    "package_outcome",
                                    &format!(
                                        "{id}/{}",
                                        if outcome.is_ok() {
                                            "published"
                                        } else {
                                            "failed"
                                        }
                                    ),
                                    &response,
                                    ui.clip_rect(),
                                );
                            }
                        }
                        if let Some(package) = package.filter(|package| package.dirty()) {
                            show_applied(ui, package);
                        }
                        if let Some(input) = input {
                            show_unapplied(ui, input);
                        }
                        ui.separator();
                    });
                }
                if let Some(input) = untargeted {
                    ui.strong("Choose a destination mod for this input");
                    show_unapplied(ui, &input);
                }
            });
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            let count = selection
                .selected
                .iter()
                .filter(|id| !drafts.contains_key(&Some(*id)))
                .count();
            let can_save = !busy && count != 0;
            let mut save = egui::Button::new("Save selected packages");
            if can_save {
                save = save.fill(ui.visuals().selection.bg_fill);
            }
            let save = ui.add_enabled(can_save, save);
            if let Some(widgets) = &mut widgets {
                widgets.note(Widget::SaveSelected, &save, ui.clip_rect());
            }
            if save.clicked() {
                // Rows with unapplied input are blocked even if previously selected.
                selection
                    .selected
                    .retain(|id| !drafts.contains_key(&Some(id)));
                action = Some(UiAction::SaveSelected);
            }
            ui.label(match count {
                0 if self.packages.values().any(PackageEdit::dirty) => {
                    "Select an applied package to save.".into()
                }
                0 if !drafts.is_empty() || has_untargeted => {
                    "Apply field input in Records to enable saving.".into()
                }
                0 => "Apply an edit in Records to add a package here.".into(),
                1 => "1 package selected".into(),
                count => format!("{count} packages selected"),
            });
            if busy {
                ui.spinner();
            }
        });
        self.save_selection = Some(selection);
        action
    }

    fn publication_path<'a>(
        &'a self,
        id: &PackageId,
        package: Option<&'a PackageEdit>,
    ) -> Option<&'a Path> {
        let installed = self.installed.as_ref();
        let path = package
            .map(|package| package.writable.path())
            .or_else(|| installed?.available.get(id).map(RecordTarget::records_path))?;
        Some(
            installed
                .and_then(|installed| path.strip_prefix(installed.session.root.path()).ok())
                .unwrap_or(path),
        )
    }

    pub(super) fn show_save(
        &mut self,
        context: &egui::Context,
        widgets: Option<&mut Widgets>,
    ) -> Option<UiAction> {
        self.save_selection.as_ref()?;
        let mut open = true;
        let mut action = None;
        let busy = self.busy();
        egui::Window::new("Save packages")
            .collapsible(false)
            .open(&mut open)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(context, |ui| action = self.show_changes(ui, busy, widgets));
        if !open && !busy {
            self.save_selection = None;
        }
        action
    }
}

fn show_applied(ui: &mut egui::Ui, package: &PackageEdit) {
    let saved = package.writable.document();
    let draft = &package.document;
    let count = package.changed_records.len();
    ui.label(if count == 1 {
        "Applied · 1 record change".into()
    } else {
        format!("Applied · {count} record changes")
    });
    for key in package.changed_records.iter() {
        let before = operation_for(saved, key);
        let after = operation_for(draft, key);
        let previous = operation_label(before);
        let next = operation_label(after);
        let summary = if previous == next {
            format!("{key} · {next}")
        } else {
            format!("{key} · {previous} to {next}")
        };
        egui::CollapsingHeader::new(summary)
            .default_open(package.changed_records.len() <= 4)
            .show(ui, |ui| {
                let editor_id = |operation: Option<&OperationDocument>| {
                    operation
                        .and_then(|op| op.editor_id.as_deref())
                        .map(str::to_owned)
                };
                let old_id = editor_id(before);
                let new_id = editor_id(after);
                if old_id != new_id {
                    ui.label(format!(
                        "Editor ID · {} to {}",
                        old_id.as_deref().unwrap_or("Omitted"),
                        new_id.as_deref().unwrap_or("Omitted")
                    ));
                }
                show_value_changes(
                    ui,
                    "",
                    before.and_then(|op| op.value.as_ref()),
                    after.and_then(|op| op.value.as_ref()),
                );
            });
    }
    for (id, release) in &draft.requires {
        if saved.requires.get(id) != Some(release) {
            ui.label(format!("Dependency · {id} release {release}"));
        }
    }
    if saved.ledger != draft.ledger {
        ui.label("Publishes an updated local key ledger");
    }
}

fn operation_label(operation: Option<&OperationDocument>) -> &'static str {
    match operation.map(|op| op.op) {
        None => "No operation",
        Some(mundus_records::Operation::Remove) => "Remove",
        Some(mundus_records::Operation::Put) => "Put",
    }
}

fn show_value_changes(
    ui: &mut egui::Ui,
    path: &str,
    before: Option<&Value>,
    after: Option<&Value>,
) {
    if before == after {
        return;
    }
    let old = before.and_then(Value::as_object);
    let new = after.and_then(Value::as_object);
    if (old.is_some() || new.is_some())
        && (before.is_none() || old.is_some())
        && (after.is_none() || new.is_some())
    {
        let keys: BTreeSet<_> = old
            .into_iter()
            .chain(new)
            .flat_map(|object| object.keys())
            .collect();
        if !keys.is_empty() {
            for key in keys {
                let field = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path} / {key}")
                };
                show_value_changes(
                    ui,
                    &field,
                    old.and_then(|object| object.get(key)),
                    new.and_then(|object| object.get(key)),
                );
            }
            return;
        }
    }
    let before = before.map_or_else(|| "Omitted".into(), Value::to_string);
    let after = after.map_or_else(|| "Omitted".into(), Value::to_string);
    let label = format!("{path} · {before} to {after}");
    ui.add(egui::Label::new(&label).truncate())
        .on_hover_text(label);
}

fn show_unapplied(ui: &mut egui::Ui, drafts: &BTreeMap<&RecordKey, &DraftFields>) {
    ui.strong("Unapplied input");
    for (key, fields) in drafts {
        ui.monospace(key.to_string());
        for input in fields.inputs() {
            let value = if !input.included {
                "Omit field".into()
            } else if input.text.is_empty() {
                "Empty input".into()
            } else {
                input.text
            };
            let label = format!("{} · {value}", input.path.label());
            ui.add(egui::Label::new(&label).truncate())
                .on_hover_text(label);
        }
    }
}
