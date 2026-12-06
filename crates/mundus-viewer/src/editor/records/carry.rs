use std::path::Path;

use mundus_cook::records::installation::RecordsCheckpoint;
use serde::{Deserialize, Serialize};

use super::*;

#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct Carry {
    pub(crate) folders: Vec<PathBuf>,
    pub(crate) checkpoint: RecordsCheckpoint,
    pub(crate) placement: Option<placements::Carry>,
    documents: Vec<PackageDocument>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    fields: Vec<(Option<PackageId>, RecordKey, Vec<draft::FieldInput>)>,
}

impl std::fmt::Debug for Carry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter
            .debug_struct("RecordsContinuation")
            .field("folders", &self.folders)
            .field("dirty_documents", &self.documents.len())
            .field("field_drafts", &self.fields.len())
            .finish()
    }
}

impl Workspace {
    pub(in crate::editor) fn carry(&self, discard: bool) -> Result<Carry, String> {
        let Some(installed) = &self.installed else {
            return Ok(Carry::default());
        };
        let discarded = self.active.as_ref().filter(|_| discard);
        let discard_path = discarded
            .and_then(|id| installed.available.get(id))
            .map(RecordTarget::directory);
        let accepts = |owner: Option<&PackageId>| !discard || owner != discarded;
        let checkpoint = installed
            .receipts
            .checkpoint(
                discard_path,
                self.placement_browser.as_ref().is_some_and(|browser| {
                    browser.has_placement_drafts() && !browser.edit.carry.rebase()
                }),
            )
            .map_err(|error| error.to_string())?;
        let documents = self
            .packages
            .values()
            .filter(|package| package.dirty() && accepts(Some(&package.document.id)))
            .map(|package| (*package.document).clone())
            .collect();
        let mut fields: Vec<_> = self
            .field_drafts
            .iter()
            .filter_map(|((id, key), draft)| {
                (draft.changed() && accepts(id.as_ref()))
                    .then(|| (id.clone(), key.clone(), draft.inputs()))
            })
            .collect();
        if accepts(self.active.as_ref())
            && let Some(selection) = &self.selection
            && let Some(detail) = &selection.detail
            && detail.changed()
        {
            fields.push((
                self.active.clone(),
                selection.key.clone(),
                detail.draft.inputs(),
            ));
        }
        let root = installed.session.root.path();
        let snapshot = self.visible.snapshot();
        let mut folders = installed.retained_folders.clone();
        let additions: Vec<_> = snapshot
            .load_order()
            .iter()
            .filter_map(|&symbol| snapshot.package(symbol))
            .filter(|id| accepts(Some(id)))
            .filter(|id| {
                self.packages.get(*id).is_some_and(PackageEdit::dirty)
                    || self
                        .placement_browser
                        .as_ref()
                        .is_some_and(|browser| browser.placement_drafts_for(id))
                    || fields
                        .iter()
                        .any(|(owner, _, _)| owner.as_ref() == Some(id))
                    || self
                        .undo
                        .iter()
                        .chain(&self.redo)
                        .any(|edit| &edit.package == *id)
                    || !installed.session.profile.packages.iter().any(|folder| {
                        installed
                            .available
                            .get(*id)
                            .is_some_and(|target| root.join(folder) == target.directory())
                    })
            })
            .filter_map(|id| installed.available.get(id))
            .filter_map(|target| {
                target
                    .directory()
                    .strip_prefix(root)
                    .ok()
                    .map(Path::to_owned)
            })
            .collect();
        for folder in additions {
            if !folders.contains(&folder) {
                folders.push(folder);
            }
        }
        Ok(Carry {
            folders,
            documents,
            fields,
            checkpoint,
            placement: self
                .placement_browser
                .as_ref()
                .map(placements::Browser::carry),
            undo: self
                .undo
                .iter()
                .filter(|edit| accepts(Some(&edit.package)))
                .cloned()
                .collect(),
            redo: self
                .redo
                .iter()
                .filter(|edit| accepts(Some(&edit.package)))
                .cloned()
                .collect(),
        })
    }

    pub(crate) fn restore(&mut self, carry: Carry) -> Result<(), String> {
        let Carry {
            folders,
            documents,
            fields,
            undo,
            redo,
            ..
        } = carry;
        let installed = self
            .installed
            .as_mut()
            .ok_or("Missing installed Records targets")?;
        installed.retained_folders = folders;
        for document in documents {
            let id = document.id.clone();
            if !self.packages.contains_key(&id) {
                let entry = installed
                    .available
                    .get(&id)
                    .ok_or_else(|| format!("{id} is no longer installed"))?;
                let (target, writable) = entry
                    .open(
                        installed.disk.clone(),
                        installed.session.clone(),
                        self.registry.clone(),
                        installed.receipts.clone(),
                    )
                    .map_err(|error| error.to_string())?;
                self.packages.insert(
                    id.clone(),
                    PackageEdit::new(writable, Some(Arc::new(target))),
                );
            }
            self.packages
                .get_mut(&id)
                .expect("opened package")
                .set_document(document, None);
        }
        if self.packages.values().any(PackageEdit::dirty) {
            self.visible = Arc::new(
                self.visible
                    .with_writable_sources(
                        self.packages
                            .values()
                            .filter(|package| package.dirty())
                            .map(|package| {
                                (
                                    package.document.as_ref(),
                                    Arc::from(package.writable.path().display().to_string()),
                                )
                            }),
                    )
                    .map_err(|error| error.to_string())?,
            );
            self.dirty = true;
        }
        for (id, key, inputs) in fields {
            let mut record = RecordDetail::open(&self.visible, &key, id.as_ref())?;
            record.draft.restore_inputs(&inputs)?;
            self.field_drafts.insert((id, key), record.draft);
        }
        for edit in undo.iter().chain(&redo) {
            if let Some(entry) = installed.available.get(&edit.package)
                && !self.packages.contains_key(&edit.package)
            {
                let (target, writable) = entry
                    .open(
                        installed.disk.clone(),
                        installed.session.clone(),
                        self.registry.clone(),
                        installed.receipts.clone(),
                    )
                    .map_err(|error| error.to_string())?;
                self.packages.insert(
                    edit.package.clone(),
                    PackageEdit::new(writable, Some(Arc::new(target))),
                );
            }
        }
        self.undo = undo;
        self.redo = redo;
        Ok(())
    }
}
