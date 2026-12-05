use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use mundus_vfs::ResourceFingerprint;

use crate::{IdLedger, Operation, PackageId, RecordKey, Registry, SchemaId, SchemaImport, mrec};

use super::{PackageDocument, StorageError, VFS_WRITABLE_KEY, WRITABLE_KEY, format, invalid};

/// An editor-owned sparse package. The predecessor receipt rejects another
/// writer's update between preview and Save.
#[derive(Clone, Debug)]
pub struct WritablePackage {
    path: PathBuf,
    document: PackageDocument,
    predecessor: Option<ResourceFingerprint>,
    imports: Vec<SchemaImport>,
}

pub struct WritablePublication {
    bytes: Vec<u8>,
    saved: WritablePackage,
}

impl WritablePublication {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_saved(self) -> WritablePackage {
        self.saved
    }
}

impl WritablePackage {
    pub fn open(root: &Path, id: PackageId) -> Result<Self, StorageError> {
        Self::open_with_registry(root, id, &Registry::default())
    }

    pub fn open_with_registry(
        root: &Path,
        id: PackageId,
        registry: &Registry,
    ) -> Result<Self, StorageError> {
        Self::open_path(root.join(WRITABLE_KEY), id, registry)
    }

    /// Detached world authoring mounts use a canonical lowercase VFS key.
    pub fn open_vfs_overlay(
        root: &Path,
        id: PackageId,
        registry: &Registry,
    ) -> Result<Self, StorageError> {
        Self::open_path(root.join(VFS_WRITABLE_KEY), id, registry)
    }

    fn open_path(path: PathBuf, id: PackageId, registry: &Registry) -> Result<Self, StorageError> {
        Self::open_selected(path, PackageDocument::empty(id), registry, false)
    }

    /// Open a manifest's exact Records path, using its identity and dependencies
    /// for the first Records publication of a package without a file yet.
    pub fn open_at(
        path: PathBuf,
        empty: PackageDocument,
        registry: &Registry,
    ) -> Result<Self, StorageError> {
        Self::open_selected(path, empty, registry, true)
    }

    fn open_selected(
        path: PathBuf,
        empty: PackageDocument,
        registry: &Registry,
        exact_release: bool,
    ) -> Result<Self, StorageError> {
        let bytes = read_document(&path)?;
        let (document, predecessor, imports) = match bytes {
            Some(bytes) => {
                let metadata = mrec::inspect(&bytes)?;
                if metadata.id != empty.id || (exact_release && metadata.release != empty.release) {
                    return Err(invalid(format!(
                        "writable records package is {} release {}, expected {} release {}",
                        metadata.id, metadata.release, empty.id, empty.release
                    )));
                }
                let mut registry = registry.clone();
                for schema in &metadata.schemas {
                    if registry.get(schema.id.as_str()).is_none() {
                        registry.register(schema.clone())?;
                    }
                }
                let document = metadata.decode(&registry)?;
                (
                    document,
                    Some(ResourceFingerprint::from_bytes(&bytes)),
                    metadata.imports,
                )
            }
            None => return Ok(Self::unpublished(path, empty)),
        };
        Ok(Self {
            path,
            document,
            predecessor,
            imports,
        })
    }

    pub fn unpublished(path: PathBuf, document: PackageDocument) -> Self {
        Self {
            path,
            document,
            predecessor: None,
            imports: Vec::new(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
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
        let publication = self.prepare(document, registry)?;
        publish_package_file(&self.path, self.predecessor, publication.bytes(), current)?;
        *self = publication.into_saved();
        Ok(())
    }

    pub fn prepare(
        &self,
        document: &PackageDocument,
        registry: &Registry,
    ) -> Result<WritablePublication, StorageError> {
        check_publication_history(&self.document, document)?;
        let bytes = format::encode_document_with_imports(document, registry, &self.imports)?;
        let imports = mrec::inspect(&bytes)?.imports;
        let saved = Self {
            path: self.path.clone(),
            document: document.clone(),
            predecessor: Some(ResourceFingerprint::from_bytes(&bytes)),
            imports,
        };
        Ok(WritablePublication { bytes, saved })
    }
}

fn read_document(path: &Path) -> Result<Option<Vec<u8>>, StorageError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(StorageError::io(path.display().to_string(), error)),
    }
}

/// Publish validated bytes as one file. A shared lock serializes publishers in
/// this directory and the predecessor receipt catches a competing commit.
pub fn publish_package_file(
    path: &Path,
    expected: Option<ResourceFingerprint>,
    bytes: &[u8],
    current: impl FnOnce() -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let io_error = |error| StorageError::io(path.display().to_string(), error);
    fs::create_dir_all(parent).map_err(io_error)?;
    let lock_path = parent.join("records-save.lock");
    let lock_error = |error| StorageError::io(lock_path.display().to_string(), error);
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(lock_error)?;
    lock.lock().map_err(lock_error)?;
    let previous = read_document(path)?;
    if previous.as_deref().map(ResourceFingerprint::from_bytes) != expected {
        return Err(invalid(format!(
            "{} predecessor changed before publication",
            path.display()
        )));
    }
    if previous.as_deref() == Some(bytes) {
        return current();
    }
    let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
    staged.write_all(bytes).map_err(io_error)?;
    staged.as_file().sync_all().map_err(io_error)?;
    current()?;
    staged
        .persist(path)
        .map_err(|error| io_error(error.error))?;
    Ok(())
}

/// Validate key issuance and permanent retirements against the published ledger.
pub fn check_publication_history(
    old: &PackageDocument,
    new: &PackageDocument,
) -> Result<(), StorageError> {
    check_history(
        &old.id,
        &old.ledger,
        old.records
            .iter()
            .map(|record| (&record.key, &record.schema, record.op)),
        new,
    )
}

/// Validate history from the old index without reopening historical schema imports.
pub fn check_packed_publication_history(
    old: &mrec::Metadata<'_>,
    new: &PackageDocument,
) -> Result<(), StorageError> {
    check_history(&old.id, &old.ledger, old.record_headers(), new)
}

fn check_history<'a>(
    id: &PackageId,
    ledger: &IdLedger,
    old: impl Iterator<Item = (&'a RecordKey, &'a SchemaId, Operation)>,
    new: &PackageDocument,
) -> Result<(), StorageError> {
    if *id != new.id {
        return Err(invalid(
            "a published records package cannot change its PackageId",
        ));
    }
    ledger.check_successor(&new.ledger)?;
    let records: BTreeMap<_, _> = new
        .records
        .iter()
        .map(|record| (&record.key, record))
        .collect();
    let mut old_keys = std::collections::BTreeSet::new();
    for (key, schema, _) in old {
        if key.origin() != id {
            continue;
        }
        old_keys.insert(key);
        if let Some(replacement) = records.get(key) {
            if replacement.op != Operation::Put || replacement.schema != *schema {
                return Err(invalid(format!(
                    "published {} cannot change record type or operation",
                    key
                )));
            }
        } else if !new.ledger.is_retired(key.local()) {
            return Err(invalid(format!(
                "retire {} in its ledger before removing the definition",
                key
            )));
        }
    }
    for record in &new.records {
        let key = &record.key;
        if key.origin() == id
            && !old_keys.contains(key)
            && (ledger.validate_live(key.local()).is_ok() || ledger.is_retired(key.local()))
        {
            return Err(invalid(format!(
                "published local ID {key} cannot be assigned again"
            )));
        }
    }
    Ok(())
}
