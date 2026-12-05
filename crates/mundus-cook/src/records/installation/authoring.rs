//! Pinned authoring target for one installed Editor session.
use std::sync::{Arc, Mutex};

use mundus_records::storage::{
    PackageDocument, StorageError, WritablePackage, WritablePublication,
};
use mundus_vfs::Vfs;

use super::*;

const MOD_LOCK: &str = ".terrain.lock";
const RECORDS_TRANSACTION: &str = ".records-transaction.json";
const MOD_STAGING: &str = "Data/.EditorModStaging";

type Receipt = (u64, [u8; 32]);

fn key(fingerprint: ResourceFingerprint) -> Receipt {
    (fingerprint.len, fingerprint.digest)
}

#[derive(Deserialize, Serialize)]
struct RecordsTransaction {
    predecessor_manifest: Receipt,
    predecessor_records: Option<Receipt>,
    next_records: Receipt,
    manifest: PackageManifest,
}

/// Resolve an interrupted package publication before admitting a package to
/// either Game or Editor. A receipt mismatch prevents recovery from replacing
/// external edits.
pub(super) fn recover_records(directory: &Path) -> io::Result<()> {
    let path = confined(directory, Path::new(RECORDS_TRANSACTION))?;
    if path.try_exists()? {
        let _package = writer_lock(&confined(directory, Path::new(MOD_LOCK))?)?;
        recover_records_locked(directory, &path)?;
    }
    Ok(())
}

fn recover_records_locked(directory: &Path, journal: &Path) -> io::Result<()> {
    let Some(bytes) = read_optional(journal)? else {
        return Ok(());
    };
    let transaction: RecordsTransaction =
        serde_json::from_slice(&bytes).map_err(|error| at(journal, error))?;
    let manifest_path = confined(directory, Path::new(MANIFEST))?;
    let current_manifest = key(ResourceFingerprint::from_bytes(&read(&manifest_path)?));
    let next_manifest = json_bytes(&transaction.manifest)?;
    let next_manifest_key = key(ResourceFingerprint::from_bytes(&next_manifest));
    let path = transaction.manifest.records_path(directory)?;
    let records = read_optional(&path)?;
    let current_records = records
        .as_deref()
        .map(ResourceFingerprint::from_bytes)
        .map(key);
    if current_manifest == transaction.predecessor_manifest
        && current_records == Some(transaction.next_records)
    {
        let records = records.as_deref().expect("next Records receipt matches");
        transaction
            .manifest
            .validate_packed(&mrec::inspect(records).map_err(io::Error::other)?)?;
        let staged = stage_write(directory, &next_manifest)?;
        if key(ResourceFingerprint::from_bytes(&read(&manifest_path)?)) != current_manifest {
            return Err(invalid("target manifest changed during Records recovery"));
        }
        persist_write(staged, &manifest_path)?;
    } else if (current_manifest, current_records)
        != (
            transaction.predecessor_manifest,
            transaction.predecessor_records,
        )
        && (current_manifest, current_records)
            != (next_manifest_key, Some(transaction.next_records))
    {
        return Err(invalid(format!(
            "Interruption while saving {}. Recovery stopped because the package changed outside the Editor.",
            directory.display()
        )));
    }
    let _ = fs::remove_file(journal);
    Ok(())
}

pub struct ModTarget {
    disk: ProfileDraft,
    session: InstalledProfile,
    directory: PathBuf,
    records_baseline: [u8; 32],
    terrain_baseline: Vec<TerrainPredecessor>,
    registry: Arc<Registry>,
    source: Mutex<TerrainEditorInput>,
    first_records: Option<PathBuf>,
}

impl GameRoot {
    fn mod_directory(&self, path: &Path) -> io::Result<PathBuf> {
        let path = self.package_dir(path)?;
        if !path.starts_with(self.0.join("Data/Mods")) {
            return Err(invalid("select a writable package under Data/Mods"));
        }
        match path.canonicalize() {
            Ok(canonical) if canonical != path => {
                return Err(invalid(
                    "the writable mod folder must be a physical package directory",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(path)
    }

    /// The new explicit author package starts with a valid empty Records file.
    /// Reserve its folder before writing anything, and preserve occupied paths.
    pub fn create_author_mod(&self, folder: &Path, id: PackageId) -> io::Result<PathBuf> {
        let dir = self.mod_directory(folder)?;
        let parent = dir.parent().expect("checked mod directory");
        fs::create_dir_all(parent)?;
        let _lock = writer_lock(&confined(parent, Path::new(".create.lock"))?)?;
        for installed in self.installed_package_folders()? {
            let path = self.package_dir(&installed)?;
            if PackageManifest::read(&path)?.id == id {
                return Err(invalid(format!(
                    "PackageId {id} is already installed in {}",
                    installed.display()
                )));
            }
        }
        if fs::symlink_metadata(&dir).is_ok() {
            return Err(invalid(format!(
                "mod folder already exists: {}",
                dir.display()
            )));
        }
        let staging = self.checked_path(Path::new(MOD_STAGING))?;
        fs::create_dir_all(&staging)?;
        if staging.canonicalize()? != staging {
            return Err(invalid(
                "the mod staging folder must be a physical directory",
            ));
        }
        let prepared = stage_new_mod(&staging, id)?;
        publish_new_directory(prepared.path(), &dir).map_err(|error| at(&dir, error))?;
        let _ = prepared.keep();
        Ok(dir)
    }
}

fn stage_new_mod(parent: &Path, id: PackageId) -> io::Result<tempfile::TempDir> {
    let staged = tempfile::Builder::new()
        .prefix("package-")
        .tempdir_in(parent)?;
    let document = PackageDocument::empty(id.clone());
    let bytes = mrec::encode(&document, &[], &[], &Registry::new()).map_err(io::Error::other)?;
    let manifest = PackageManifest {
        version: MANIFEST_VERSION,
        id,
        release: document.release,
        records: Some(WRITABLE_RECORDS.into()),
        requires: None,
        imports: None,
        schemas: Vec::new(),
        assets: Vec::new(),
        placements: Vec::new(),
        terrain: Vec::new(),
    };
    atomic_write(&staged.path().join(WRITABLE_RECORDS), &bytes)?;
    write_json(&staged.path().join(MANIFEST), &manifest)?;
    Ok(staged)
}

/// A directory rename publishes the ready manifest and MREC together.
#[cfg(windows)]
fn publish_new_directory(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

    let wide = |path: &Path| -> io::Result<Vec<u16>> {
        let mut path = path
            .as_os_str()
            .encode_wide()
            .map(|code| {
                if code == u16::from(b'/') {
                    u16::from(b'\\')
                } else {
                    code
                }
            })
            .collect::<Vec<_>>();
        if path.contains(&0) {
            return Err(invalid("package path contains a null character"));
        }
        path.push(0);
        Ok(path)
    };
    let (from, to) = (wide(from)?, wide(to)?);
    // Both pointers refer to nul-terminated buffers that remain live for the call.
    let moved = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if moved == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "redox"
))]
fn publish_new_directory(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "redox"
)))]
fn publish_new_directory(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic mod directory publication is unavailable",
    ))
}

impl ModTarget {
    /// Bind exactly the package and profile inputs used to prepare the world.
    pub fn open(
        disk: ProfileDraft,
        session: InstalledProfile,
        directory: &Path,
        prepared: &PreparedProfile,
    ) -> io::Result<(Self, WritablePackage)> {
        let source = prepared
            .terrain_editor
            .clone()
            .ok_or_else(|| invalid("missing target predecessor"))?;
        let records = &prepared.records;
        let directory = session.root.mod_directory(directory)?;
        let (manifest, receipt) = PackageManifest::read_with_receipt(&directory)?;
        if receipt != source.manifest || manifest.id != source.package {
            return Err(invalid(
                "the target manifest changed while opening the Editor",
            ));
        }
        let mut empty = PackageDocument::empty(manifest.id.clone());
        empty.release = manifest.release;
        empty.requires = source.requires.clone();
        let first_records = manifest
            .records
            .is_none()
            .then(|| PathBuf::from(WRITABLE_RECORDS));
        let writable = if let Some(path) = &first_records {
            WritablePackage::unpublished(confined(&directory, path)?, empty)
        } else {
            WritablePackage::open_at(
                manifest.records_path(&directory)?,
                empty,
                records.registry(),
            )
            .map_err(io::Error::other)?
        };
        if writable.predecessor() != source.records {
            return Err(invalid("target Records changed while opening the Editor"));
        }
        let records_baseline = records
            .stamp_excluding_package_payload(&manifest.id)
            .map_err(io::Error::other)?;
        let terrain_baseline = other_terrain(prepared, &manifest.id);
        Ok((
            Self {
                disk,
                session,
                directory,
                records_baseline,
                terrain_baseline,
                registry: records.shared_registry(),
                source: Mutex::new(source),
                first_records,
            },
            writable,
        ))
    }

    pub fn first_records(&self) -> Option<&Path> {
        self.first_records.as_deref()
    }

    pub fn save_records(
        &self,
        writable: &WritablePackage,
        document: &PackageDocument,
        registry: &Registry,
    ) -> Result<WritablePackage, StorageError> {
        self.save_records_checked(writable, document, registry)
            .map_err(|error| StorageError::Invalid(error.to_string()))
    }

    fn save_records_checked(
        &self,
        writable: &WritablePackage,
        document: &PackageDocument,
        registry: &Registry,
    ) -> io::Result<WritablePackage> {
        let mut source = self
            .source
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        let _profile = self.disk.lock_current()?;
        let _package = self.lock()?;
        let (mut manifest, previous) = self.check_inputs(&source)?;
        let had_records = manifest.records.is_some();
        if !had_records {
            manifest.records = self.first_records.clone();
        }
        let path = manifest.records_path(&self.directory)?;
        if path != writable.path() {
            return Err(invalid("the Records draft belongs to another target"));
        }
        // Terrain may have published new dependency declarations since this
        // Records draft was prepared. check_inputs accepted our receipt above.
        let rebased;
        let writer = if writable.predecessor() == source.records {
            writable
        } else {
            rebased = self.open_records(&manifest, &source)?;
            &rebased
        };
        let mut document = document.clone();
        document.requires.extend(source.requires.clone());
        let publication = writer
            .prepare(&document, registry)
            .map_err(io::Error::other)?;
        let meta = mrec::inspect(publication.bytes()).map_err(io::Error::other)?;
        let mut manifest_changed = !had_records;
        if let Some(requires) = &mut manifest.requires
            && *requires != meta.requires
        {
            requires.clone_from(&meta.requires);
            manifest_changed = true;
        }
        if let Some(imports) = &mut manifest.imports
            && *imports != meta.imports
        {
            imports.clone_from(&meta.imports);
            manifest_changed = true;
        }
        manifest.validate_packed(&meta)?;
        self.publish_records(
            &path,
            &source,
            previous.as_deref(),
            &publication,
            manifest_changed.then_some(manifest),
        )
        .map(|updated| {
            if let Some(updated) = updated {
                source.manifest = updated;
            }
        })?;
        source.requires = meta.requires;
        source.records = Some(ResourceFingerprint::from_bytes(publication.bytes()));
        Ok(publication.into_saved())
    }

    pub fn save_terrain(&self, section: &TerrainSection) -> io::Result<TerrainEditorInput> {
        let mut source = self
            .source
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        let _profile = self.disk.lock_current()?;
        let _package = self.lock()?;
        let (manifest, previous) = self.check_inputs(&source)?;
        let supported = source.with_dependencies(section)?;
        let (mut manifest, mut next) =
            self.session
                .prepare_terrain_save(&self.directory, manifest, &supported, section)?;
        if next.requires != source.requires && manifest.records.is_some() {
            let writable = self.open_records(&manifest, &source)?;
            let mut document = writable.document().clone();
            document.requires.clone_from(&next.requires);
            let publication = writable
                .prepare(&document, &self.registry)
                .map_err(io::Error::other)?;
            let meta = mrec::inspect(publication.bytes()).map_err(io::Error::other)?;
            if let Some(requires) = &mut manifest.requires {
                requires.clone_from(&meta.requires);
            }
            if let Some(imports) = &mut manifest.imports {
                imports.clone_from(&meta.imports);
            }
            manifest.validate_packed(&meta)?;
            next.manifest = self
                .publish_records(
                    writable.path(),
                    &source,
                    previous.as_deref(),
                    &publication,
                    Some(manifest),
                )?
                .expect("manifest published with new dependencies");
            next.records = Some(ResourceFingerprint::from_bytes(publication.bytes()));
        } else {
            if next.requires != source.requires {
                manifest.requires = Some(next.requires.clone());
            }
            let bytes = json_bytes(&manifest)?;
            let staged = stage_write(&self.directory, &bytes)?;
            self.publish_manifest(staged, source.manifest)?;
            next.manifest = ResourceFingerprint::from_bytes(&bytes);
        }
        *source = next.clone();
        Ok(next)
    }

    fn open_records(
        &self,
        manifest: &PackageManifest,
        source: &TerrainEditorInput,
    ) -> io::Result<WritablePackage> {
        let mut empty = PackageDocument::empty(manifest.id.clone());
        empty.release = manifest.release;
        empty.requires = source.requires.clone();
        let writable = WritablePackage::open_at(
            manifest.records_path(&self.directory)?,
            empty,
            &self.registry,
        )
        .map_err(io::Error::other)?;
        if writable.predecessor() != source.records {
            return Err(invalid("the target Records changed during publication"));
        }
        Ok(writable)
    }

    fn publish_manifest(
        &self,
        staged: tempfile::NamedTempFile,
        predecessor: ResourceFingerprint,
    ) -> io::Result<()> {
        let path = confined(&self.directory, Path::new(MANIFEST))?;
        if ResourceFingerprint::from_bytes(&read(&path)?) != predecessor {
            return Err(invalid("the target manifest changed before publication"));
        }
        persist_write(staged, &path)
    }

    fn publish_records(
        &self,
        path: &Path,
        source: &TerrainEditorInput,
        previous: Option<&[u8]>,
        publication: &WritablePublication,
        manifest: Option<PackageManifest>,
    ) -> io::Result<Option<ResourceFingerprint>> {
        let parent = path.parent().expect("checked Records path");
        let records = stage_write(parent, publication.bytes())?;
        let Some(manifest) = manifest else {
            publish_records(records, path, previous)?;
            return Ok(None);
        };
        let bytes = json_bytes(&manifest)?;
        let next_manifest = stage_write(&self.directory, &bytes)?;
        let journal_path = confined(&self.directory, Path::new(RECORDS_TRANSACTION))?;
        let transaction = RecordsTransaction {
            predecessor_manifest: key(source.manifest),
            predecessor_records: source.records.map(key),
            next_records: key(ResourceFingerprint::from_bytes(publication.bytes())),
            manifest,
        };
        let journal = stage_write(&self.directory, &json_bytes(&transaction)?)?;
        persist_new(journal, &journal_path)?;
        if let Err(error) = publish_records(records, path, previous) {
            // Publication never took ownership of the destination.
            fs::remove_file(&journal_path)?;
            return Err(error);
        }
        let result = finish_pair(path, publication.bytes(), previous, || {
            self.publish_manifest(next_manifest, source.manifest)
        });
        if result.is_ok() || read_optional(path)?.as_deref() == previous {
            let _ = fs::remove_file(&journal_path);
        }
        result?;
        Ok(Some(ResourceFingerprint::from_bytes(&bytes)))
    }

    fn lock(&self) -> io::Result<fs::File> {
        lock_package_writer(&self.directory)
    }

    fn check_inputs(
        &self,
        source: &TerrainEditorInput,
    ) -> io::Result<(PackageManifest, Option<Vec<u8>>)> {
        let (manifest, receipt) = PackageManifest::read_with_receipt(&self.directory)?;
        if receipt != source.manifest || manifest.id != source.package {
            return Err(invalid(
                "the target manifest changed on disk; reopen the Editor before saving",
            ));
        }
        let previous = manifest
            .records
            .as_ref()
            .map(|_| {
                manifest
                    .records_path(&self.directory)
                    .and_then(|path| read_optional(&path))
            })
            .transpose()?
            .flatten();
        if previous.as_deref().map(ResourceFingerprint::from_bytes) != source.records {
            return Err(invalid(
                "the target Records changed on disk; reopen the Editor before saving",
            ));
        }
        for (descriptor, expected) in &source.receipts {
            let path = confined(&self.directory, &manifest.assets[descriptor.mount])?;
            let assets = mundus_vfs::Vfs::new(vec![crate::installed_assets::open_source(
                &self.session.root,
                &path,
            )?]);
            if terrain_predecessor(&assets, &descriptor.key)? != *expected {
                return Err(invalid(format!(
                    "the target terrain section {} changed on disk; reopen the Editor before saving",
                    descriptor.key
                )));
            }
        }
        // A save checks the accepted inputs. Folding spatial operations and
        // materializing effective terrain again cannot strengthen these receipts.
        let mut current = self
            .session
            .read_profile_files(None, Some(&self.directory))?;
        let records = current.open_records()?;
        if records
            .stamp_excluding_package_payload(&source.package)
            .map_err(io::Error::other)?
            != self.records_baseline
        {
            return Err(invalid(
                "the opened Records baseline changed on disk; reopen the Editor before saving",
            ));
        }
        let terrain = self.current_terrain_receipts(&current, &records, &source.package)?;
        if terrain != self.terrain_baseline {
            return Err(invalid(
                "the opened Terrain baseline changed on disk; reopen the Editor before saving",
            ));
        }
        self.disk.check_current()?;
        Ok((manifest, previous))
    }

    fn current_terrain_receipts(
        &self,
        files: &ProfileFiles,
        records: &RecordStore,
        target: &PackageId,
    ) -> io::Result<Vec<TerrainPredecessor>> {
        let snapshot = records.snapshot();
        let mut receipts = Vec::new();
        for provider in snapshot
            .load_order()
            .iter()
            .filter_map(|&id| snapshot.package(id))
        {
            if provider == target {
                continue;
            }
            let Some(terrain) = files.terrain.get(provider) else {
                continue;
            };
            let mut mounts = BTreeMap::<_, Vfs>::new();
            for section in &terrain.sections {
                let mount = match mounts.entry(section.mount) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let path = files.assets[provider].get(section.mount).ok_or_else(|| {
                            invalid(format!(
                                "{provider}: undeclared terrain mount {}",
                                section.mount
                            ))
                        })?;
                        let mount = crate::installed_assets::open_source(&self.session.root, path)?;
                        entry.insert(Vfs::new(vec![mount]))
                    }
                };
                receipts.push(TerrainPredecessor {
                    package: provider.clone(),
                    mount: section.mount,
                    key: section.key.clone(),
                    fingerprint: terrain_predecessor(mount, &section.key)?,
                });
            }
        }
        Ok(receipts)
    }
}

fn terrain_predecessor(assets: &Vfs, key: &str) -> io::Result<ResourceFingerprint> {
    let receipt = assets.resource_fingerprint(key, u64::MAX)?.fingerprint;
    if assets.is_packed_snapshot() {
        // A catalog fingerprint alone does not detect missing or damaged shards.
        assets.copy_exact_to(key, receipt.len, &mut io::sink())?;
    }
    Ok(receipt)
}

#[derive(PartialEq)]
struct TerrainPredecessor {
    package: PackageId,
    mount: usize,
    key: String,
    fingerprint: ResourceFingerprint,
}

fn other_terrain(profile: &PreparedProfile, target: &PackageId) -> Vec<TerrainPredecessor> {
    let mut owners: Vec<_> = profile
        .asset_owners
        .iter()
        .filter(|(_, range)| !range.is_empty())
        .collect();
    owners.sort_unstable_by_key(|(_, range)| range.start);
    profile
        .terrain_receipts
        .iter()
        .filter_map(|receipt| {
            let index = owners.partition_point(|(_, range)| range.end <= receipt.mount);
            let (package, range) = owners
                .get(index)
                .expect("accepted terrain receipt has an asset mount");
            if *package == target {
                return None;
            }
            Some(TerrainPredecessor {
                package: (*package).clone(),
                mount: receipt.mount - range.start,
                key: receipt.key.clone(),
                fingerprint: receipt.fingerprint,
            })
        })
        .collect()
}

pub(crate) fn lock_package_writer(directory: &Path) -> io::Result<fs::File> {
    let lock = writer_lock(&confined(directory, Path::new(MOD_LOCK))?)?;
    let journal = confined(directory, Path::new(RECORDS_TRANSACTION))?;
    recover_records_locked(directory, &journal)?;
    if journal.try_exists()? {
        return Err(invalid(
            "could not finish cleaning up the previous Records transaction",
        ));
    }
    Ok(lock)
}

fn writer_lock(path: &Path) -> io::Result<fs::File> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    lock.lock()?;
    Ok(lock)
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn persist_new(staged: tempfile::NamedTempFile, path: &Path) -> io::Result<()> {
    staged
        .persist_noclobber(path)
        .map_err(|error| at(path, error.error))?;
    Ok(())
}

fn publish_records(
    records: tempfile::NamedTempFile,
    path: &Path,
    previous: Option<&[u8]>,
) -> io::Result<()> {
    if let Some(expected) = previous {
        if read(path)? != expected {
            return Err(invalid(format!(
                "{} changed before publication",
                path.display()
            )));
        }
        persist_write(records, path)
    } else {
        persist_new(records, path)
    }
}

/// Keep the predecessor readable if the manifest cannot be retargeted.
/// A new file is installed without replacement, even if an unlisted file
/// appeared at that path after the Editor opened.
fn finish_pair(
    path: &Path,
    next: &[u8],
    previous: Option<&[u8]>,
    publish_manifest: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if let Err(error) = publish_manifest() {
        let rollback = (|| {
            if read(path)? != next {
                return Err(invalid("Records changed during the failed publication"));
            }
            match previous {
                Some(bytes) => atomic_write(path, bytes),
                None => fs::remove_file(path),
            }
        })();
        if let Err(rollback) = rollback {
            return Err(invalid(format!(
                "{error}; could not restore {}: {rollback}",
                path.display()
            )));
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_pair(
        records: tempfile::NamedTempFile,
        path: &Path,
        next: &[u8],
        previous: Option<&[u8]>,
        publish_manifest: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        publish_records(records, path, previous)?;
        finish_pair(path, next, previous, publish_manifest)
    }

    #[test]
    fn interrupted_new_mod_preparation_leaves_the_name_available() {
        let temp = tempfile::tempdir().unwrap();
        let root = GameRoot::resolve(Some(temp.path())).unwrap();
        let data = root.path().join("Data");
        let staging = root.path().join(MOD_STAGING);
        fs::create_dir_all(&staging).unwrap();
        for (folder, id) in [("Core", "mundus.core"), ("Game", "mundus.base")] {
            let ready = stage_new_mod(&staging, id.parse().unwrap()).unwrap();
            publish_new_directory(ready.path(), &data.join(folder)).unwrap();
            let _ = ready.keep();
        }
        let id = "test.author".parse::<PackageId>().unwrap();
        let abandoned = stage_new_mod(&staging, id.clone()).unwrap().keep();
        let requested = Path::new("Data/Mods/Author");
        assert!(!root.path().join(requested).exists());
        assert_eq!(root.installed_package_folders().unwrap().len(), 2);

        let occupied = root.path().join("Data/Mods/Occupied");
        fs::create_dir_all(&occupied).unwrap();
        assert!(publish_new_directory(&abandoned, &occupied).is_err());
        assert!(occupied.read_dir().unwrap().next().is_none());
        assert!(root.create_author_mod(&occupied, id.clone()).is_err());
        let installed = root.create_author_mod(requested, id.clone()).unwrap();
        let manifest = PackageManifest::read(&installed).unwrap();
        let bytes = read(&manifest.records_path(&installed).unwrap()).unwrap();
        manifest
            .validate_packed(&mrec::inspect(&bytes).unwrap())
            .unwrap();
        assert_eq!(manifest.id, id);
        assert!(
            root.create_author_mod(Path::new("Data/Mods/Duplicate"), id)
                .is_err()
        );
        assert!(!root.path().join("Data/Mods/Duplicate").exists());
    }

    #[test]
    fn manifest_read_recovers_a_first_records_file_left_by_an_interrupted_save() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = directory.path().canonicalize().unwrap();
        let directory = canonical.as_path();
        let manifest_path = directory.join(MANIFEST);
        let id = "test.terrain".parse::<PackageId>().unwrap();
        let mut manifest = PackageManifest {
            version: MANIFEST_VERSION,
            id: id.clone(),
            release: 1,
            records: None,
            requires: None,
            imports: None,
            schemas: Vec::new(),
            assets: vec!["Assets".into()],
            placements: Vec::new(),
            terrain: Vec::new(),
        };
        write_json(&manifest_path, &manifest).unwrap();
        let predecessor_manifest = key(ResourceFingerprint::from_bytes(
            &read(&manifest_path).unwrap(),
        ));
        manifest.records = Some(WRITABLE_RECORDS.into());
        let registry = Registry::new();
        let records = mrec::encode(&PackageDocument::empty(id), &[], &[], &registry).unwrap();
        let records_path = directory.join(WRITABLE_RECORDS);
        let journal = directory.join(RECORDS_TRANSACTION);
        write_json(
            &journal,
            &RecordsTransaction {
                predecessor_manifest,
                predecessor_records: None,
                next_records: key(ResourceFingerprint::from_bytes(&records)),
                manifest: manifest.clone(),
            },
        )
        .unwrap();
        fs::write(&records_path, b"external owner").unwrap();
        assert!(PackageManifest::read(directory).is_err());
        assert_eq!(fs::read(&records_path).unwrap(), b"external owner");
        assert!(journal.exists());

        fs::write(&records_path, &records).unwrap();
        assert_eq!(PackageManifest::read(directory).unwrap(), manifest);
        assert_eq!(fs::read(&records_path).unwrap(), records);
        assert!(!journal.exists());
    }

    #[test]
    fn failed_first_manifest_publication_leaves_no_records_and_can_retry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(WRITABLE_RECORDS);
        let records = b"next records";
        assert!(
            test_pair(
                stage_write(directory.path(), records).unwrap(),
                &path,
                records,
                None,
                || { Err(io::Error::other("manifest publication failed")) }
            )
            .is_err()
        );
        assert!(!path.exists());
        fs::write(&path, b"unrelated file").unwrap();
        assert!(
            test_pair(
                stage_write(directory.path(), records).unwrap(),
                &path,
                records,
                None,
                || { panic!("must not publish a manifest if the path is occupied") }
            )
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), b"unrelated file");
        fs::remove_file(&path).unwrap();
        test_pair(
            stage_write(directory.path(), records).unwrap(),
            &path,
            records,
            None,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), records);
    }
}
