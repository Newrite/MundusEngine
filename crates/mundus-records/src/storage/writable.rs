use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use mundus_vfs::{Mount, ResourceFingerprint, Vfs};

use crate::{Operation, PackageId, Registry};

use super::{PACKAGE_KEY, PackageDocument, StorageError, decode_doc, invalid, optional_resource};

/// An editor-owned sparse package. The predecessor receipt rejects another
/// writer's update between preview and Save.
#[derive(Clone, Debug)]
pub struct WritablePackage {
    root: PathBuf,
    document: PackageDocument,
    predecessor: Option<ResourceFingerprint>,
}

impl WritablePackage {
    pub fn open(root: &Path, id: PackageId) -> Result<Self, StorageError> {
        let bytes = read_document(root)?;
        let (document, predecessor) = match bytes {
            Some(bytes) => {
                let document = decode_doc(&bytes)?;
                if document.id != id {
                    return Err(invalid(format!(
                        "writable records package is {}, expected {id}",
                        document.id
                    )));
                }
                (document, Some(ResourceFingerprint::from_bytes(&bytes)))
            }
            None => (PackageDocument::empty(id), None),
        };
        Ok(Self {
            root: root.into(),
            document,
            predecessor,
        })
    }

    pub fn document(&self) -> &PackageDocument {
        &self.document
    }

    pub fn predecessor(&self) -> Option<ResourceFingerprint> {
        self.predecessor
    }

    pub fn save(
        &mut self,
        document: &PackageDocument,
        registry: &Registry,
    ) -> Result<(), StorageError> {
        self.save_checked(document, registry, || Ok(()))
    }

    /// The caller can recheck the read-only profile under the writer lock,
    /// immediately before committing the new writable package.
    pub fn save_checked(
        &mut self,
        document: &PackageDocument,
        registry: &Registry,
        current: impl FnOnce() -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        if self.document.id != document.id {
            return Err(invalid(
                "a writable records package cannot change its PackageId",
            ));
        }
        check_history(&self.document, document)?;
        let bytes = serde_json::to_vec_pretty(document)
            .map_err(|error| StorageError::json(PACKAGE_KEY, error))?;
        let fingerprint = ResourceFingerprint::from_bytes(&bytes);
        document.clone().layer(registry, fingerprint)?;
        let path = self.root.join(PACKAGE_KEY);
        let parent = path
            .parent()
            .ok_or_else(|| invalid("writable records package has no parent"))?;
        fs::create_dir_all(parent).map_err(|error| StorageError::io(PACKAGE_KEY, error))?;
        // Keep the lock at the root, out of the records resource namespace.
        let lock_path = self.root.join("records-save.lock");
        let lock_key = "records-save.lock";
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|e| StorageError::io(lock_key, e))?;
        lock.lock().map_err(|e| StorageError::io(lock_key, e))?;
        let actual = read_document(&self.root)?
            .as_deref()
            .map(ResourceFingerprint::from_bytes);
        if actual != self.predecessor {
            return Err(invalid("writable records predecessor changed before Save"));
        }
        if actual == Some(fingerprint) {
            current()?;
            return Ok(());
        }
        let mut staged = tempfile::NamedTempFile::new_in(parent)
            .map_err(|e| StorageError::io(PACKAGE_KEY, e))?;
        staged
            .write_all(&bytes)
            .map_err(|e| StorageError::io(PACKAGE_KEY, e))?;
        staged
            .as_file()
            .sync_all()
            .map_err(|e| StorageError::io(PACKAGE_KEY, e))?;
        current()?;
        staged
            .persist(&path)
            .map_err(|e| StorageError::io(PACKAGE_KEY, e.error))?;
        self.document = document.clone();
        self.predecessor = Some(fingerprint);
        Ok(())
    }
}

fn read_document(root: &Path) -> Result<Option<Vec<u8>>, StorageError> {
    match Mount::loose(root) {
        Ok(mount) => optional_resource(&Vfs::new(vec![mount]), PACKAGE_KEY),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(StorageError::io(PACKAGE_KEY, error)),
    }
}

fn check_history(old: &PackageDocument, new: &PackageDocument) -> Result<(), StorageError> {
    old.ledger.check_successor(&new.ledger)?;
    let records: BTreeMap<_, _> = new
        .records
        .iter()
        .map(|record| (&record.key, record))
        .collect();
    for record in &old.records {
        if record.key.origin() != &old.id {
            continue;
        }
        if let Some(replacement) = records.get(&record.key) {
            if replacement.op != Operation::Put || replacement.schema != record.schema {
                return Err(invalid(format!(
                    "published {} cannot change record type or operation",
                    record.key
                )));
            }
        } else if !new.ledger.is_retired(record.key.local()) {
            return Err(invalid(format!(
                "retire {} in its ledger before removing the definition",
                record.key
            )));
        }
    }
    let old_keys: BTreeMap<_, _> = old
        .records
        .iter()
        .map(|record| (&record.key, record))
        .collect();
    for record in &new.records {
        let key = &record.key;
        if key.origin() == &new.id
            && !old_keys.contains_key(key)
            && (old.ledger.validate_live(key.local()).is_ok() || old.ledger.is_retired(key.local()))
        {
            return Err(invalid(format!(
                "published local ID {key} cannot be assigned again"
            )));
        }
    }
    Ok(())
}
