//! Pinned authoring target for one installed Editor session.
use std::sync::{Arc, Mutex};

use mundus_records::storage::{
    PackageDocument, StorageError, WritablePackage, WritablePublication,
};
use mundus_vfs::Vfs;

use super::*;

pub(super) mod placements;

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
    records_receipts: RecordsReceipts,
    registry: Arc<Registry>,
    source: Mutex<TerrainEditorInput>,
    first_records: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct PackageReceipts {
    pub(super) manifest: ResourceFingerprint,
    pub(super) records: Option<ResourceFingerprint>,
}

/// Expected installed inputs, shared by every writer in this session.
#[derive(Clone)]
pub struct RecordsReceipts(Arc<Mutex<InputReceipts>>);

type TerrainReceipts = BTreeMap<PackageId, BTreeMap<TerrainSectionMount, ResourceFingerprint>>;

struct InputReceipts {
    packages: BTreeMap<PathBuf, PackageReceipts>,
    terrain: TerrainReceipts,
    placements: placements::PlacementReceipts,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RecordsCheckpoint {
    packages: Vec<(PathBuf, Option<Receipt>, Option<Receipt>)>,
    placements: Vec<(PackageId, Vec<(PlacementSectionMount, Receipt)>)>,
}

impl RecordsCheckpoint {
    pub fn allow_manifest_change(&mut self, directory: &Path) {
        if let Some((_, manifest, _)) = self
            .packages
            .iter_mut()
            .find(|(path, _, _)| path == directory)
        {
            *manifest = None;
        }
    }
}

impl RecordsReceipts {
    pub(super) fn new(
        packages: BTreeMap<PathBuf, PackageReceipts>,
        terrain: TerrainReceipts,
        placements: placements::PlacementReceipts,
    ) -> Self {
        Self(Arc::new(Mutex::new(InputReceipts {
            packages,
            terrain,
            placements,
        })))
    }

    pub fn checkpoint(
        &self,
        discard: Option<&Path>,
        check_placement: bool,
    ) -> io::Result<RecordsCheckpoint> {
        let inputs = self
            .0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        let packages = inputs
            .packages
            .iter()
            .filter(|(path, _)| Some(path.as_path()) != discard)
            .map(|(path, receipts)| {
                (
                    path.clone(),
                    Some(key(receipts.manifest)),
                    receipts.records.map(key),
                )
            })
            .collect();
        let placements = if check_placement {
            inputs
                .placements
                .iter()
                .map(|(provider, sections)| {
                    let receipts = sections
                        .iter()
                        .map(|(descriptor, fingerprint)| (descriptor.clone(), key(*fingerprint)))
                        .collect();
                    (provider.clone(), receipts)
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(RecordsCheckpoint {
            packages,
            placements,
        })
    }

    pub fn check_checkpoint(&self, checkpoint: &RecordsCheckpoint) -> io::Result<()> {
        let inputs = self
            .0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        for (path, manifest, records) in &checkpoint.packages {
            if let Some(current) = inputs.packages.get(path)
                && (manifest.is_some_and(|manifest| key(current.manifest) != manifest)
                    || current.records.map(key) != *records)
            {
                return Err(at(
                    path,
                    "an opened package changed on disk; reload it before switching with drafts",
                ));
            }
        }
        for (provider, expected) in &checkpoint.placements {
            if let Some(current) = inputs.placements.get(provider)
                && (current.len() != expected.len()
                    || expected.iter().any(|(section, expected)| {
                        current.get(section).map(|fingerprint| key(*fingerprint)) != Some(*expected)
                    }))
            {
                return Err(invalid(format!(
                    "{provider}: an opened placement section changed on disk; reload Placement before switching with drafts"
                )));
            }
        }
        Ok(())
    }

    fn check(&self, files: &ProfileFiles, root: &GameRoot) -> io::Result<()> {
        let expected = self
            .0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        for (path, receipt) in &files.inputs_receipts {
            if expected
                .packages
                .get(path)
                .is_some_and(|expected| expected != receipt)
            {
                return Err(at(
                    path,
                    "an opened package changed on disk; reopen the Editor before saving",
                ));
            }
        }
        for (provider, expected) in &expected.terrain {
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
                        entry.insert(Vfs::new(vec![crate::installed_assets::open_source(
                            root, path,
                        )?]))
                    }
                };
                if expected.get(section).copied() != Some(terrain_predecessor(mount, &section.key)?)
                {
                    return Err(invalid(format!(
                        "{provider}: terrain section {} changed on disk",
                        section.key
                    )));
                }
            }
        }
        Ok(())
    }

    fn check_additional_targets(&self, files: &ProfileFiles) -> io::Result<()> {
        let expected = self
            .0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        for (path, receipt) in &expected.packages {
            if files.inputs_receipts.contains_key(path) {
                continue;
            }
            let (_, manifest, records) = profile_package(path, false)?;
            let records = records.map(|(_, bytes, _)| ResourceFingerprint::from_bytes(&bytes));
            if manifest != receipt.manifest || records != receipt.records {
                return Err(at(
                    path,
                    "an opened package changed on disk; reopen the Editor before saving",
                ));
            }
        }
        Ok(())
    }

    fn update(&self, path: &Path, source: &TerrainEditorInput, terrain: bool) -> io::Result<()> {
        let mut current = self
            .0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        current.packages.insert(
            path.to_owned(),
            PackageReceipts {
                manifest: source.manifest,
                records: source.records,
            },
        );
        if terrain {
            current.terrain.insert(
                source.package.clone(),
                source.receipts.iter().cloned().collect(),
            );
        }
        Ok(())
    }
}

/// The manifest and Records predecessor admitted with the installed Editor cut.
#[derive(Clone, Debug)]
pub struct RecordTarget {
    directory: PathBuf,
    records_path: PathBuf,
    id: PackageId,
    pub(super) requires: BTreeMap<PackageId, u32>,
    manifest: ResourceFingerprint,
    records: Option<ResourceFingerprint>,
}

impl RecordTarget {
    pub(super) fn new(
        directory: PathBuf,
        manifest: &PackageManifest,
        receipt: ResourceFingerprint,
        records: Option<ResourceFingerprint>,
    ) -> Self {
        let records_path = directory.join(
            manifest
                .records
                .as_deref()
                .unwrap_or(Path::new(WRITABLE_RECORDS)),
        );
        Self {
            directory,
            records_path,
            id: manifest.id.clone(),
            requires: manifest.requires.clone().unwrap_or_default(),
            manifest: receipt,
            records,
        }
    }

    pub fn records_path(&self) -> &Path {
        &self.records_path
    }

    pub fn requires(&self) -> &BTreeMap<PackageId, u32> {
        &self.requires
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn open(
        &self,
        disk: ProfileDraft,
        session: InstalledProfile,
        registry: Arc<Registry>,
        records_receipts: RecordsReceipts,
    ) -> io::Result<(ModTarget, WritablePackage)> {
        let directory = session.root.mod_directory(&self.directory)?;
        let mut source =
            TerrainEditorInput::new(self.id.clone(), self.manifest, self.requires.clone());
        source.records = self.records;
        let (writable, first_records) = ModTarget::open_writable(&directory, &source, &registry)?;
        source.requires.clone_from(&writable.document().requires);
        Ok((
            ModTarget {
                disk,
                session,
                directory,
                records_receipts,
                registry,
                source: Mutex::new(source),
                first_records,
            },
            writable,
        ))
    }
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
    pub fn create_author_mod(&self, folder: &Path, id: PackageId) -> io::Result<PathBuf> {
        let (staged, target, _) = self.stage_author_mod(folder, id)?;
        self.publish_author_mod(staged, &target)?;
        Ok(target.directory)
    }

    fn stage_author_mod(
        &self,
        folder: &Path,
        id: PackageId,
    ) -> io::Result<(tempfile::TempDir, RecordTarget, WritablePackage)> {
        let directory = self.mod_directory(folder)?;
        let staging = self.checked_path(Path::new(MOD_STAGING))?;
        fs::create_dir_all(&staging)?;
        if staging.canonicalize()? != staging {
            return Err(invalid(
                "the mod staging folder must be a physical directory",
            ));
        }
        stage_new_mod(&staging, directory, id)
    }

    fn publish_author_mod(
        &self,
        staged: tempfile::TempDir,
        target: &RecordTarget,
    ) -> io::Result<()> {
        let dir = self.mod_directory(target.directory())?;
        let parent = dir.parent().expect("checked mod directory");
        fs::create_dir_all(parent)?;
        let _lock = writer_lock(&confined(parent, Path::new(".create.lock"))?)?;
        for installed in self.installed_package_folders()? {
            let path = self.package_dir(&installed)?;
            if PackageManifest::read(&path)?.id == target.id {
                return Err(invalid(format!(
                    "PackageId {} is already installed in {}",
                    target.id,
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
        publish_new_directory(staged.path(), &dir).map_err(|error| at(&dir, error))?;
        let _ = staged.keep();
        Ok(())
    }
}

/// A private empty package and its future Records writer. The Editor can
/// validate the first draft against the final source path before publishing
/// the package directory and admitting its receipts.
pub struct StagedRecordTarget {
    staged: tempfile::TempDir,
    target: RecordTarget,
    writer: Arc<ModTarget>,
}

impl StagedRecordTarget {
    pub fn prepare(
        folder: &Path,
        id: PackageId,
        disk: ProfileDraft,
        session: InstalledProfile,
        registry: Arc<Registry>,
        records_receipts: RecordsReceipts,
    ) -> io::Result<(Self, Arc<ModTarget>, WritablePackage)> {
        let (staged, target, writable) = session.root.stage_author_mod(folder, id)?;
        let mut source =
            TerrainEditorInput::new(target.id.clone(), target.manifest, target.requires.clone());
        source.records = target.records;
        let writer = Arc::new(ModTarget {
            disk,
            session,
            directory: target.directory.clone(),
            records_receipts,
            registry,
            source: Mutex::new(source),
            first_records: None,
        });
        Ok((
            Self {
                staged,
                target,
                writer: writer.clone(),
            },
            writer,
            writable,
        ))
    }

    pub fn publish(self) -> io::Result<RecordTarget> {
        let _profile = self.writer.disk.lock_current()?;
        let mut receipts = self
            .writer
            .records_receipts
            .0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        if receipts.packages.contains_key(&self.target.directory) {
            return Err(invalid(
                "the Editor already has a predecessor for that package folder",
            ));
        }
        self.writer
            .session
            .root
            .publish_author_mod(self.staged, &self.target)?;
        receipts.packages.insert(
            self.target.directory.clone(),
            PackageReceipts {
                manifest: self.target.manifest,
                records: self.target.records,
            },
        );
        Ok(self.target)
    }
}

fn stage_new_mod(
    parent: &Path,
    directory: PathBuf,
    id: PackageId,
) -> io::Result<(tempfile::TempDir, RecordTarget, WritablePackage)> {
    let staged = tempfile::Builder::new()
        .prefix("package-")
        .tempdir_in(parent)?;
    let document = PackageDocument::empty(id.clone());
    let writable = WritablePackage::unpublished(directory.join(WRITABLE_RECORDS), document.clone());
    let publication = writable
        .prepare(&document, &Registry::new())
        .map_err(io::Error::other)?;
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
    let bytes = json_bytes(&manifest)?;
    atomic_write(&staged.path().join(WRITABLE_RECORDS), publication.bytes())?;
    atomic_write(&staged.path().join(MANIFEST), &bytes)?;
    let writable = publication.into_saved();
    let target = RecordTarget::new(
        directory,
        &manifest,
        ResourceFingerprint::from_bytes(&bytes),
        writable.predecessor(),
    );
    Ok((staged, target, writable))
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
        let (writable, first_records) =
            Self::open_writable(&directory, &source, records.registry())?;
        Ok((
            Self {
                disk,
                session,
                directory,
                records_receipts: prepared.records_receipts.clone(),
                registry: records.shared_registry(),
                source: Mutex::new(source),
                first_records,
            },
            writable,
        ))
    }

    fn open_writable(
        directory: &Path,
        source: &TerrainEditorInput,
        registry: &Registry,
    ) -> io::Result<(WritablePackage, Option<PathBuf>)> {
        let (manifest, receipt) = PackageManifest::read_with_receipt(directory)?;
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
            WritablePackage::open_at(manifest.records_path(directory)?, empty, registry)
                .map_err(io::Error::other)?
        };
        if writable.predecessor() != source.records {
            return Err(invalid("target Records changed while opening the Editor"));
        }
        Ok((writable, first_records))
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
        let (mut manifest, previous) = self.check_target(&source)?;
        let current = self
            .session
            .read_profile_files(None, Some(&self.directory), true)?;
        self.records_receipts.check(&current, &self.session.root)?;
        self.records_receipts.check_additional_targets(&current)?;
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
        self.validate_record_publication(&manifest, &publication, &document, writer, current)?;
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
        self.records_receipts
            .update(&self.directory, &source, false)?;
        Ok(publication.into_saved())
    }

    fn validate_record_publication(
        &self,
        manifest: &PackageManifest,
        publication: &WritablePublication,
        document: &PackageDocument,
        predecessor: &WritablePackage,
        current: ProfileFiles,
    ) -> io::Result<()> {
        // Use the profile Game will read. A disabled author package is appended
        // just for validation so its dependencies must already be published.
        let validation = || {
            let path = manifest
                .records_path(&self.directory)?
                .display()
                .to_string();
            let disk = self.disk.installed();
            let mut files = if self.session.profile.packages == disk.profile.packages {
                current
            } else {
                let candidate = disk.read_profile_files(None, Some(&self.directory), true)?;
                self.records_receipts
                    .check(&candidate, &self.session.root)?;
                candidate
            };
            let input = files
                .inputs
                .iter_mut()
                .find(|input| match input {
                    InstalledInput::Records(name, _) => name == &path,
                    InstalledInput::Assets(package) => package.id == document.id,
                })
                .ok_or_else(|| invalid("Records target missing from publication cut"))?;
            *input = InstalledInput::Records(path.clone(), publication.bytes().to_vec());
            files.manifests.insert(path, manifest.clone());
            let cut = files.open_records()?;
            for operation in &document.records {
                let prior = &predecessor.document().records;
                let before = prior
                    .binary_search_by(|row| row.key.cmp(&operation.key))
                    .ok()
                    .map(|index| &prior[index]);
                if before != Some(operation) {
                    cut.validate_version(&operation.key, &document.id)
                        .map_err(io::Error::other)?;
                }
            }
            Ok::<_, io::Error>(())
        };
        validation().map_err(|error| invalid(format!(
            "Cannot publish {} in the saved Game profile. Save any required definitions first. {error}",
            document.id,
        )))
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
        self.records_receipts.update(&self.directory, &next, true)?;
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

    fn check_target(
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
        Ok((manifest, previous))
    }

    fn check_inputs(
        &self,
        source: &TerrainEditorInput,
    ) -> io::Result<(PackageManifest, Option<Vec<u8>>)> {
        let (manifest, previous) = self.check_target(source)?;
        // A save checks the accepted inputs. Folding spatial operations and
        // materializing effective terrain again cannot strengthen these receipts.
        let current = self
            .session
            .read_profile_files(None, Some(&self.directory), true)?;
        self.records_receipts.check(&current, &self.session.root)?;
        self.records_receipts.check_additional_targets(&current)?;
        self.disk.check_current()?;
        Ok((manifest, previous))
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

pub(super) fn admitted_terrain(
    assets: &BTreeMap<PackageId, Range<usize>>,
    receipts: &[TerrainSectionReceipt],
) -> TerrainReceipts {
    let mut owners: Vec<_> = assets
        .iter()
        .filter(|(_, range)| !range.is_empty())
        .collect();
    owners.sort_unstable_by_key(|(_, range)| range.start);
    let mut expected = TerrainReceipts::new();
    for receipt in receipts {
        let index = owners.partition_point(|(_, range)| range.end <= receipt.mount);
        let (package, range) = owners
            .get(index)
            .expect("accepted terrain receipt has an asset mount");
        expected.entry((*package).clone()).or_default().insert(
            TerrainSectionMount {
                mount: receipt.mount - range.start,
                key: receipt.key.clone(),
            },
            receipt.fingerprint,
        );
    }
    expected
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
            let directory = data.join(folder);
            let (ready, _, _) =
                stage_new_mod(&staging, directory.clone(), id.parse().unwrap()).unwrap();
            publish_new_directory(ready.path(), &directory).unwrap();
            let _ = ready.keep();
        }
        let id = "test.author".parse::<PackageId>().unwrap();
        let requested = Path::new("Data/Mods/Author");
        let (abandoned, _, _) =
            stage_new_mod(&staging, root.path().join(requested), id.clone()).unwrap();
        let abandoned = abandoned.keep();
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
