use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    ops::Range,
    path::{Component, Path, PathBuf},
};

use mundus_records::{
    PackageId, PackageOrder, Registry, SchemaImport, WorldKey, mrec,
    storage::{AssetPackage, InstalledInput, RecordStore},
};
use mundus_vfs::{Mount, ResourceFingerprint};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::placement_input::{
    self, EffectivePlacements, PackagePlacementInput, PlacementHistory, PlacementSectionMount,
    PlacementSectionReceipt,
};
use crate::terrain_input::{
    self, EffectiveTerrain, PackageTerrainInput, TerrainEditorInput, TerrainSection,
    TerrainSectionMount, TerrainSectionReceipt,
};

pub const PROFILE_VERSION: u32 = 2;
pub const DEFAULT_PROFILE: &str = "Default";
pub const REQUIRED_PACKAGES: [&str; 2] = ["Data/Core", "Data/Game"];

mod authoring;
mod profiles;
pub use authoring::placements::PlacementSave;
pub use authoring::{
    ModTarget, RecordTarget, RecordsCheckpoint, RecordsReceipts, StagedRecordTarget,
};
pub use profiles::{InstalledPackage, ProfileDraft};
pub const MANIFEST: &str = "Manifest.json";
pub const MANIFEST_VERSION: u32 = 2;
pub const WRITABLE_RECORDS: &str = "Records.mrec";

#[derive(Clone, Debug)]
pub struct GameRoot(PathBuf);

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub version: u32,
    pub world: WorldKey,
    pub packages: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageManifest {
    pub version: u32,
    pub id: PackageId,
    pub release: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub records: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<BTreeMap<PackageId, u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imports: Option<Vec<SchemaImport>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schemas: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placements: Vec<PlacementSectionMount>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub terrain: Vec<TerrainSectionMount>,
}

pub struct PreparedProfile {
    pub records: RecordStore,
    /// Full file receipt of the writable Records layer read in this cut.
    pub writable_predecessor: Option<ResourceFingerprint>,
    pub asset_mounts: Vec<Mount>,
    pub asset_paths: Vec<PathBuf>,
    /// Ordered ranges in the effective VFS. The end of an empty range still
    /// marks its package position relative to later file providers.
    pub asset_owners: BTreeMap<PackageId, Range<usize>>,
    pub placements: EffectivePlacements,
    pub placement_history: Option<PlacementHistory>,
    pub placement_receipts: Vec<PlacementSectionReceipt>,
    pub terrain: EffectiveTerrain,
    pub terrain_receipts: Vec<TerrainSectionReceipt>,
    pub terrain_editor: Option<TerrainEditorInput>,
    pub record_targets: BTreeMap<PackageId, RecordTarget>,
    pub records_receipts: RecordsReceipts,
}

#[derive(Clone, Debug)]
pub struct InstalledProfile {
    pub root: GameRoot,
    pub name: String,
    pub profile: Profile,
}

pub type PackedInputs = Vec<InstalledInput>;

impl GameRoot {
    pub fn resolve(explicit: Option<&Path>) -> io::Result<Self> {
        let path = match explicit {
            Some(path) => path.to_path_buf(),
            None => std::env::current_exe()?
                .parent()
                .ok_or_else(|| invalid("the game executable has no installation directory"))?
                .to_owned(),
        };
        let path = path.canonicalize().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("GameRoot {}: {error}", path.display()),
            )
        })?;
        if !path.is_dir() {
            return Err(invalid(format!(
                "GameRoot {} is not a directory",
                path.display()
            )));
        }
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Installed inputs and outputs stay inside GameRoot, including through directory junctions.
    pub fn checked_path(&self, path: &Path) -> io::Result<PathBuf> {
        let relative = if path.is_absolute() {
            if let Ok(relative) = path.strip_prefix(&self.0) {
                relative.to_owned()
            } else {
                // In particular, Windows canonical paths may use the verbatim prefix.
                let mut ancestor = path;
                let mut suffix = Vec::new();
                while !ancestor.exists() {
                    suffix.push(
                        ancestor
                            .file_name()
                            .ok_or_else(|| invalid("invalid GameRoot path"))?,
                    );
                    ancestor = ancestor
                        .parent()
                        .ok_or_else(|| invalid("invalid GameRoot path"))?;
                }
                let mut canonical = ancestor.canonicalize()?;
                for component in suffix.iter().rev() {
                    canonical.push(component);
                }
                canonical
                    .strip_prefix(&self.0)
                    .map_err(|_| {
                        invalid(format!(
                            "{} is outside GameRoot {}",
                            path.display(),
                            self.0.display()
                        ))
                    })?
                    .to_owned()
            }
        } else {
            path.to_owned()
        };
        relative_path(&relative)?;
        confined(&self.0, &relative)
    }

    fn profile_path(&self, name: &str) -> io::Result<PathBuf> {
        let name = Path::new(name);
        relative_path(name)?;
        if name.components().count() != 1 {
            return Err(invalid("profile name must be one path component"));
        }
        self.checked_path(&Path::new("Profiles").join(name).join("Profile.json"))
    }

    pub fn read_profile(&self, name: &str) -> io::Result<InstalledProfile> {
        self.read_profile_snapshot(name).map(|(profile, _)| profile)
    }

    fn read_profile_snapshot(&self, name: &str) -> io::Result<(InstalledProfile, Vec<u8>)> {
        let path = self.profile_path(name)?;
        let bytes = read(&path)?;
        #[derive(Deserialize)]
        struct Header {
            version: u32,
        }
        let header: Header = serde_json::from_slice(&bytes).map_err(|error| at(&path, error))?;
        if header.version != PROFILE_VERSION {
            return Err(at(
                &path,
                format!(
                    "unsupported profile version {}, expected {PROFILE_VERSION}",
                    header.version
                ),
            ));
        }
        let profile: Profile = serde_json::from_slice(&bytes).map_err(|error| at(&path, error))?;
        let installed = self.select_profile(name.to_owned(), profile)?;
        Ok((installed, bytes))
    }

    /// Check one complete in-memory profile using the same installed paths as the file reader.
    pub fn select_profile(&self, name: String, profile: Profile) -> io::Result<InstalledProfile> {
        let path = self.profile_path(&name)?;
        if profile.version != PROFILE_VERSION {
            return Err(at(
                &path,
                format!("unsupported profile version {}", profile.version),
            ));
        }
        let mut dirs = BTreeSet::new();
        for folder in &profile.packages {
            if !dirs.insert(self.package_dir(folder)?) {
                return Err(invalid(format!(
                    "repeated package folder {}",
                    folder.display()
                )));
            }
        }
        for required in REQUIRED_PACKAGES {
            if !dirs.contains(&self.package_dir(Path::new(required))?) {
                return Err(invalid(format!("profile is missing {required}")));
            }
        }
        Ok(InstalledProfile {
            root: self.clone(),
            name,
            profile,
        })
    }

    pub fn package_dir(&self, path: &Path) -> io::Result<PathBuf> {
        let path = self.checked_path(path)?;
        let relative = path.strip_prefix(&self.0).expect("contained package path");
        let allowed = relative == Path::new("Data/Core")
            || relative == Path::new("Data/Game")
            || (relative.starts_with("Data/Mods") && relative.components().count() == 3);
        if !allowed {
            return Err(invalid(format!(
                "invalid installed package directory {}",
                path.display()
            )));
        }
        Ok(path)
    }

    pub fn writable_mod(&self, path: &Path, id: PackageId) -> io::Result<PathBuf> {
        let dir = self.package_dir(path)?;
        if !dir.starts_with(self.0.join("Data/Mods")) {
            return Err(invalid(
                "Records Editor requires a writable folder under Data/Mods",
            ));
        }
        fs::create_dir_all(&dir)?;
        confined(&dir, Path::new(WRITABLE_RECORDS))?;
        let manifest = confined(&dir, Path::new(MANIFEST))?;
        match read_json::<PackageManifest>(&manifest) {
            Ok(existing)
                if existing.id == id
                    && existing.records.as_deref() == Some(Path::new(WRITABLE_RECORDS))
                    && existing.requires.is_none()
                    && existing.imports.is_none() => {}
            Ok(_) => {
                return Err(invalid(format!(
                    "{} is not a Records Editor writable manifest",
                    manifest.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let fresh = PackageManifest {
                    version: MANIFEST_VERSION,
                    id,
                    release: 1,
                    records: Some(WRITABLE_RECORDS.into()),
                    requires: None,
                    imports: None,
                    schemas: Vec::new(),
                    assets: Vec::new(),
                    placements: Vec::new(),
                    terrain: Vec::new(),
                };
                write_json(&manifest, &fresh)?;
            }
            Err(error) => return Err(error),
        }
        Ok(dir)
    }

    pub fn writable_terrain_mod(&self, path: &Path, id: PackageId) -> io::Result<PathBuf> {
        let dir = self.package_dir(path)?;
        if dir.starts_with(self.0.join("Data/Mods"))
            && confined(&dir, Path::new(MANIFEST))?.try_exists()?
        {
            PackageManifest::read(&dir)?;
            return Ok(dir);
        }
        self.writable_mod(path, id)
    }
}

impl PackageManifest {
    /// Serialize package publication with the installed Editor's Records and Terrain saves.
    pub fn lock_writer(dir: &Path) -> io::Result<fs::File> {
        authoring::lock_package_writer(dir)
    }

    pub fn read(dir: &Path) -> io::Result<Self> {
        Self::read_with_receipt(dir).map(|(manifest, _)| manifest)
    }

    fn read_with_receipt(dir: &Path) -> io::Result<(Self, ResourceFingerprint)> {
        authoring::recover_records(dir)?;
        let path = confined(dir, Path::new(MANIFEST))?;
        let bytes = read(&path)?;
        let manifest: Self = serde_json::from_slice(&bytes).map_err(|error| at(&path, error))?;
        if manifest.version != MANIFEST_VERSION || manifest.release == 0 {
            return Err(invalid(format!(
                "{}: unsupported manifest version or invalid release",
                dir.display()
            )));
        }
        if manifest.records.is_some() {
            manifest.records_path(dir)?;
        } else if manifest.assets.is_empty()
            || !manifest.schemas.is_empty()
            || manifest.imports.is_some()
        {
            return Err(invalid(format!(
                "{}: a package without Records must declare assets and cannot declare schemas or imports",
                dir.display()
            )));
        }
        for path in &manifest.schemas {
            if !path.starts_with("Schemas")
                || path.extension().and_then(|v| v.to_str()) != Some("kdl")
            {
                return Err(invalid(format!(
                    "{}: schema must be a KDL file under Schemas",
                    path.display()
                )));
            }
            relative_path(path)?;
        }
        for path in &manifest.assets {
            confined(dir, path)?;
        }
        let mut sections = BTreeSet::new();
        for section in &manifest.placements {
            mundus_vfs::validate_key(&section.key)?;
            if section.mount >= manifest.assets.len() || !sections.insert(section) {
                return Err(invalid(format!(
                    "{}: invalid placement mount or repeated section {}",
                    manifest.id, section.key
                )));
            }
        }
        let mut sections = BTreeSet::new();
        for section in &manifest.terrain {
            mundus_vfs::validate_key(&section.key)?;
            if section.mount >= manifest.assets.len() || !sections.insert(section) {
                return Err(invalid(format!(
                    "{}: invalid terrain mount or repeated section {}",
                    manifest.id, section.key
                )));
            }
        }
        Ok((manifest, ResourceFingerprint::from_bytes(&bytes)))
    }

    pub fn schema_path(&self, dir: &Path, path: &Path) -> io::Result<PathBuf> {
        if !self.schemas.iter().any(|sidecar| sidecar == path) {
            return Err(invalid(format!(
                "{} is not a declared schema sidecar",
                path.display()
            )));
        }
        confined(dir, path)
    }
    pub fn records_path(&self, dir: &Path) -> io::Result<PathBuf> {
        let records = self
            .records
            .as_deref()
            .ok_or_else(|| invalid(format!("{}: package has no Records file", dir.display())))?;
        if records.extension().and_then(|v| v.to_str()) != Some("mrec") {
            return Err(invalid("manifest records path must use .mrec"));
        }
        confined(dir, records)
    }

    pub fn validate_packed(&self, data: &mrec::Metadata<'_>) -> io::Result<()> {
        self.validate_order(PackageOrder {
            id: &data.id,
            release: data.release,
            requires: &data.requires,
            before: &data.before,
            after: &data.after,
        })?;
        if self
            .imports
            .as_ref()
            .is_some_and(|imports| *imports != data.imports)
        {
            return Err(invalid(format!(
                "{}: manifest disagrees with packed package imports",
                self.id
            )));
        }
        Ok(())
    }

    fn validate_order(&self, data: PackageOrder<'_>) -> io::Result<()> {
        if &self.id != data.id
            || self.release != data.release
            || self
                .requires
                .as_ref()
                .is_some_and(|requires| requires != data.requires)
        {
            return Err(invalid(format!(
                "{}: manifest disagrees with packed package identity, release or dependencies",
                self.id
            )));
        }
        Ok(())
    }
}

#[derive(Default)]
struct ProfileFiles {
    inputs: PackedInputs,
    manifests: BTreeMap<String, PackageManifest>,
    record_targets: BTreeMap<PackageId, RecordTarget>,
    inputs_receipts: BTreeMap<PathBuf, authoring::PackageReceipts>,
    assets: BTreeMap<PackageId, Vec<PathBuf>>,
    placements: BTreeMap<PackageId, PackagePlacementInput>,
    terrain: BTreeMap<PackageId, PackageTerrainInput>,
    terrain_editor: Option<TerrainEditorInput>,
    writable_predecessor: Option<ResourceFingerprint>,
}

impl ProfileFiles {
    fn open_records(&mut self) -> io::Result<RecordStore> {
        RecordStore::from_installed_checked(
            std::mem::take(&mut self.inputs),
            true,
            |name, metadata| {
                self.manifests[name]
                    .validate_packed(metadata)
                    .map_err(|error| {
                        mundus_records::storage::StorageError::Invalid(format!("{name}: {error}"))
                    })?;
                if let Some(package) = self.placements.get_mut(&metadata.id) {
                    package.ledger = Some(metadata.ledger.clone());
                    package.requires = metadata.requires.clone();
                }
                if let Some(package) = self.terrain.get_mut(&metadata.id) {
                    package.requires = metadata.requires.clone();
                }
                if let Some(target) = self.record_targets.get_mut(&metadata.id) {
                    target.requires.clone_from(&metadata.requires);
                }
                if let Some(editor) = self.terrain_editor.as_mut()
                    && editor.package == metadata.id
                {
                    editor.requires = metadata.requires.clone();
                }
                Ok(())
            },
        )
        .map_err(io::Error::other)
    }
}

impl InstalledProfile {
    fn prepare_terrain_save(
        &self,
        dir: &Path,
        mut manifest: PackageManifest,
        source: &TerrainEditorInput,
        section: &TerrainSection,
    ) -> io::Result<(PackageManifest, TerrainEditorInput)> {
        source.validate_save(section)?;
        let mut writer_mount = None;
        for (descriptor, expected) in &source.receipts {
            let path = confined(&dir, &manifest.assets[descriptor.mount])?;
            let assets =
                mundus_vfs::Vfs::new(vec![crate::installed_assets::open(&self.root, &path)?]);
            if assets
                .resource_fingerprint(&descriptor.key, u64::MAX)?
                .fingerprint
                != *expected
            {
                return Err(invalid(format!(
                    "writable terrain section {} changed since opening the editor",
                    descriptor.key
                )));
            }
            let index = descriptor.mount;
            if descriptor.key == terrain_input::SECTION_KEY
                && manifest.assets[index] == writable_terrain_mount(*expected)
                && !manifest.placements.iter().any(|entry| entry.mount == index)
                && assets.keys()?.as_slice() == [descriptor.key.as_str()]
            {
                writer_mount = Some(index);
            }
        }
        let bytes = serde_json::to_vec(section)?;
        let fingerprint = ResourceFingerprint::from_bytes(&bytes);
        let relative = writable_terrain_mount(fingerprint);
        let body = confined(&dir, &relative.join(terrain_input::SECTION_KEY))?;
        match fs::read(&body) {
            Ok(existing) if existing != bytes => {
                return Err(invalid(
                    "writable terrain section does not match its content address",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => atomic_write(&body, &bytes)?,
            Err(error) => return Err(error),
        }
        // Only a writer-owned mount may be retargeted. Other assets and
        // named sections keep their original package-local mount indices.
        let mount = if let Some(index) = writer_mount {
            manifest.assets[index] = relative;
            index
        } else {
            let index = manifest.assets.len();
            manifest.assets.push(relative);
            index
        };
        let descriptor = TerrainSectionMount {
            mount,
            key: terrain_input::SECTION_KEY.to_owned(),
        };
        manifest.terrain = vec![descriptor.clone()];
        let mut next = source.clone();
        next.owned = section.clone();
        next.receipts = vec![(descriptor, fingerprint)];
        Ok((manifest, next))
    }

    fn read_profile_files(
        &self,
        exclude: Option<&Path>,
        writable: Option<&Path>,
        editor: bool,
    ) -> io::Result<ProfileFiles> {
        let mut files = ProfileFiles::default();
        let writable = writable
            .map(|path| self.root.package_dir(path))
            .transpose()?;
        let writable = writable.as_deref();
        let mut directories = self
            .profile
            .packages
            .iter()
            .map(|folder| self.root.package_dir(folder))
            .collect::<io::Result<Vec<_>>>()?;
        if let Some(path) = writable
            && !directories.iter().any(|directory| directory == path)
        {
            directories.push(path.to_owned());
        }
        for dir in directories
            .into_iter()
            .filter(|dir| exclude != Some(dir.as_path()))
        {
            let writing = writable == Some(dir.as_path());
            let (manifest, receipt, records) = profile_package(&dir, writing)?;
            if writable == Some(dir.as_path()) {
                files.terrain_editor = Some(TerrainEditorInput::new(
                    manifest.id.clone(),
                    receipt,
                    manifest.requires.clone().unwrap_or_default(),
                ));
            }
            let fingerprint = (editor || writing)
                .then(|| {
                    records.as_ref().and_then(|(_, bytes, synthetic)| {
                        (!synthetic).then(|| ResourceFingerprint::from_bytes(bytes))
                    })
                })
                .flatten();
            if editor {
                files.inputs_receipts.insert(
                    dir.clone(),
                    authoring::PackageReceipts {
                        manifest: receipt,
                        records: fingerprint,
                    },
                );
                if dir.starts_with(self.root.0.join("Data/Mods")) {
                    files.record_targets.insert(
                        manifest.id.clone(),
                        RecordTarget::new(dir.clone(), &manifest, receipt, fingerprint),
                    );
                }
            }
            let dirs = manifest
                .assets
                .iter()
                .map(|path| confined(&dir, path))
                .collect::<io::Result<Vec<_>>>()?;
            if files.assets.insert(manifest.id.clone(), dirs).is_some() {
                return Err(invalid(format!(
                    "duplicate package identity {}",
                    manifest.id
                )));
            }
            if !manifest.placements.is_empty() {
                files.placements.insert(
                    manifest.id.clone(),
                    PackagePlacementInput {
                        sections: manifest.placements.clone(),
                        ledger: None,
                        requires: manifest.requires.clone().unwrap_or_default(),
                    },
                );
            }
            if !manifest.terrain.is_empty() {
                files.terrain.insert(
                    manifest.id.clone(),
                    PackageTerrainInput {
                        sections: manifest.terrain.clone(),
                        requires: manifest.requires.clone().unwrap_or_default(),
                    },
                );
            }
            let Some((records, bytes, synthetic)) = records else {
                files.inputs.push(InstalledInput::Assets(AssetPackage {
                    id: manifest.id.clone(),
                    release: manifest.release,
                    requires: manifest.requires.clone().unwrap_or_default(),
                    manifest: ResourceFingerprint::from_bytes(&serde_json::to_vec(&manifest)?),
                }));
                continue;
            };
            if writing && !synthetic {
                files.writable_predecessor = fingerprint;
                if let Some(editor) = &mut files.terrain_editor {
                    editor.records = fingerprint;
                }
            }
            let name = records.display().to_string();
            if files.manifests.insert(name.clone(), manifest).is_some() {
                return Err(invalid(format!("multiple manifest entries for {name}")));
            }
            files.inputs.push(InstalledInput::Records(name, bytes));
        }
        Ok(files)
    }

    pub fn packed_inputs(&self, exclude: Option<&Path>) -> io::Result<PackedInputs> {
        let ProfileFiles {
            inputs, manifests, ..
        } = self.read_profile_files(exclude, None, false)?;
        for input in &inputs {
            let InstalledInput::Records(name, bytes) = input else {
                continue;
            };
            let path = Path::new(name);
            let info = mrec::inspect(bytes).map_err(|error| at(path, error))?;
            manifests[name]
                .validate_packed(&info)
                .map_err(|error| at(path, error))?;
        }
        Ok(inputs)
    }

    pub fn open(&self, writable: Option<&Path>) -> io::Result<PreparedProfile> {
        self.open_with_budget(writable, crate::cli_host_budget())
    }

    pub fn open_with_budget(
        &self,
        writable: Option<&Path>,
        host_budget: u64,
    ) -> io::Result<PreparedProfile> {
        self.open_selected(writable, None, host_budget, writable.is_some(), false)
    }

    pub fn open_editor_with_budget(
        &self,
        writable: Option<&Path>,
        host_budget: u64,
        capture_placement_history: bool,
    ) -> io::Result<PreparedProfile> {
        self.open_selected(writable, None, host_budget, true, capture_placement_history)
    }

    /// Validate a proposed cooker source in place of exactly one declared
    /// asset mount. All other packages retain their installed inputs and order.
    pub fn open_with_asset_override(
        &self,
        writable: Option<&Path>,
        asset_path: &Path,
        mount: Mount,
    ) -> io::Result<PreparedProfile> {
        let path = self.root.checked_path(asset_path)?;
        self.open_selected(
            writable,
            Some((&path, mount)),
            crate::cli_host_budget(),
            writable.is_some(),
            false,
        )
    }

    fn open_selected(
        &self,
        writable: Option<&Path>,
        asset_override: Option<(&Path, Mount)>,
        host_budget: u64,
        editor: bool,
        capture_placement_history: bool,
    ) -> io::Result<PreparedProfile> {
        let mut files = self.read_profile_files(None, writable, editor)?;
        let records = files.open_records()?;
        let ProfileFiles {
            mut assets,
            placements,
            terrain,
            mut terrain_editor,
            record_targets,
            inputs_receipts,
            writable_predecessor,
            ..
        } = files;
        let snapshot = records.snapshot();
        let mut asset_paths = Vec::new();
        let mut asset_owners = BTreeMap::new();
        for symbol in snapshot.load_order() {
            let id = snapshot.package(*symbol).expect("resolved package");
            let first = asset_paths.len();
            asset_paths.extend(
                assets
                    .remove(id)
                    .expect("profile package has asset declaration"),
            );
            asset_owners.insert(id.clone(), first..asset_paths.len());
        }
        if let Some((path, _)) = &asset_override
            && asset_paths
                .iter()
                .filter(|candidate| candidate.as_path() == *path)
                .count()
                != 1
        {
            return Err(invalid(format!(
                "{} does not select exactly one declared asset mount",
                path.display()
            )));
        }
        let asset_mounts = asset_paths
            .iter()
            .map(|path| match &asset_override {
                Some((selected, mount)) if path.as_path() == *selected => Ok(mount.clone()),
                _ => crate::installed_assets::open(&self.root, path),
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut placement_history =
            capture_placement_history.then(|| PlacementHistory::new(snapshot));
        let (placements, placement_receipts) = if placements.is_empty() {
            (EffectivePlacements::default(), Vec::new())
        } else {
            placement_input::resolve(
                &records,
                &placements,
                &asset_mounts,
                &asset_owners,
                host_budget,
                placement_history.as_mut(),
            )?
        };
        let (terrain, terrain_receipts) = terrain_input::resolve(
            &records,
            &terrain,
            &asset_mounts,
            &asset_owners,
            terrain_editor.as_mut(),
            host_budget,
        )?;
        let records_receipts = RecordsReceipts::new(
            inputs_receipts,
            if editor {
                authoring::admitted_terrain(&asset_owners, &terrain_receipts)
            } else {
                BTreeMap::new()
            },
            if editor {
                authoring::placements::admitted(&asset_owners, &placement_receipts)
            } else {
                BTreeMap::new()
            },
        );
        Ok(PreparedProfile {
            records,
            writable_predecessor,
            asset_mounts,
            asset_paths,
            asset_owners,
            placements,
            placement_history,
            placement_receipts,
            terrain,
            terrain_receipts,
            terrain_editor,
            record_targets,
            records_receipts,
        })
    }
}

/// The manifest may be retargeted while a Game launch is reading the file.
fn profile_package(
    dir: &Path,
    writing: bool,
) -> io::Result<(
    PackageManifest,
    ResourceFingerprint,
    Option<(PathBuf, Vec<u8>, bool)>,
)> {
    for _ in 0..3 {
        let (manifest, receipt) = PackageManifest::read_with_receipt(dir)?;
        if manifest.records.is_none() {
            return Ok((manifest, receipt, None));
        }
        let path = manifest.records_path(dir)?;
        let bytes = read(&path);
        authoring::recover_records(dir)?;
        let current = read(&confined(dir, Path::new(MANIFEST))?)?;
        if ResourceFingerprint::from_bytes(&current) != receipt {
            continue;
        }
        let (bytes, synthetic) = match bytes {
            Ok(bytes) => (bytes, false),
            Err(error)
                if writing
                    && error.kind() == io::ErrorKind::NotFound
                    && manifest.id.as_str() == "mundus.editor"
                    && manifest.records.as_deref() == Some(Path::new(WRITABLE_RECORDS))
                    && manifest.requires.is_none()
                    && manifest.imports.is_none() =>
            {
                // A legacy direct Editor directory can have a manifest but no saved layer.
                let mut empty =
                    mundus_records::storage::PackageDocument::empty(manifest.id.clone());
                empty.release = manifest.release;
                (
                    mrec::encode(&empty, &[], &[], &Registry::new()).map_err(io::Error::other)?,
                    true,
                )
            }
            Err(error) => return Err(error),
        };
        return Ok((manifest, receipt, Some((path, bytes, synthetic))));
    }
    Err(at(
        dir,
        "package changed while opening; retry once its writer finishes",
    ))
}

fn writable_terrain_mount(fingerprint: ResourceFingerprint) -> PathBuf {
    Path::new("TerrainLayers").join(
        blake3::Hash::from_bytes(fingerprint.digest)
            .to_hex()
            .as_str(),
    )
}

/// Read a selected file and retain path context in I/O errors.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    fs::read(path)
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    serde_json::from_slice(&read(path)?).map_err(|error| at(path, error))
}

pub fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    atomic_write(path, &json_bytes(value)?)
}

fn json_bytes(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("output requires a parent directory"))?;
    fs::create_dir_all(parent)?;
    let tmp = stage_write(parent, bytes)?;
    persist_write(tmp, path)
}

fn stage_write(parent: &Path, bytes: &[u8]) -> io::Result<tempfile::NamedTempFile> {
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    Ok(staged)
}

fn persist_write(staged: tempfile::NamedTempFile, path: &Path) -> io::Result<()> {
    staged.persist(path).map_err(|error| {
        io::Error::new(
            error.error.kind(),
            format!("cannot publish {}: {}", path.display(), error.error),
        )
    })?;
    Ok(())
}

pub fn descriptor_registry(inputs: &PackedInputs) -> io::Result<Registry> {
    let mut registry = Registry::default();
    for input in inputs {
        let InstalledInput::Records(name, bytes) = input else {
            continue;
        };
        for schema in mrec::inspect(bytes)
            .map_err(|error| invalid(format!("{name}: {error}")))?
            .schemas
        {
            registry.register(schema).map_err(io::Error::other)?;
        }
    }
    Ok(registry)
}

pub fn at(path: &Path, error: impl std::fmt::Display) -> io::Error {
    invalid(format!("{}: {error}", path.display()))
}

fn relative_path(relative: &Path) -> io::Result<()> {
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(invalid(format!(
            "invalid relative path {}",
            relative.display()
        )));
    }
    Ok(())
}

fn confined(base: &Path, relative: &Path) -> io::Result<PathBuf> {
    relative_path(relative)?;
    let path = base.join(relative);
    // Inspect existing ancestors too: the final file may be absent but reached through a junction.
    for ancestor in path.ancestors().take_while(|ancestor| *ancestor != base) {
        match ancestor.canonicalize() {
            Ok(canonical) if !canonical.starts_with(base) => {
                return Err(invalid(format!(
                    "{} escapes {}",
                    path.display(),
                    base.display()
                )));
            }
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(path)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
