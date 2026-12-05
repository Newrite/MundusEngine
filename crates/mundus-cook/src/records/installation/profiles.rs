//! Installed package discovery and byte-checked profile publication for the Editor.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, BufReader},
    path::{Path, PathBuf},
};

use mundus_records::{PackageId, PackageOrder, mrec};

use super::{
    GameRoot, InstalledProfile, MANIFEST, PackageManifest, REQUIRED_PACKAGES, at, persist_write,
    read, stage_write,
};

impl GameRoot {
    pub fn profile_names(&self) -> io::Result<Vec<String>> {
        let directory = self.checked_path(Path::new("Profiles"))?;
        let mut names = Vec::new();
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            if entry.path().join("Profile.json").is_file()
                && let Ok(name) = entry.file_name().into_string()
            {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    /// The selector also adds enabled paths from the profile so missing packages remain removable.
    pub fn installed_package_folders(&self) -> io::Result<Vec<PathBuf>> {
        let mut folders: Vec<_> = REQUIRED_PACKAGES.into_iter().map(PathBuf::from).collect();
        let directory = self.checked_path(Path::new("Data/Mods"))?;
        match fs::read_dir(directory) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    if entry.path().join(MANIFEST).is_file() {
                        folders.push(Path::new("Data/Mods").join(entry.file_name()));
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        folders[REQUIRED_PACKAGES.len()..].sort();
        Ok(folders)
    }
}

/// The package identity and constraints displayed before assembling the effective world.
pub struct InstalledPackage {
    pub id: PackageId,
    pub release: u32,
    pub assets_only: bool,
    pub requires: BTreeMap<PackageId, u32>,
    pub before: Vec<PackageId>,
    pub after: Vec<PackageId>,
}

impl InstalledPackage {
    pub fn read(root: &GameRoot, folder: &Path) -> io::Result<Self> {
        let dir = root.package_dir(folder)?;
        let manifest = PackageManifest::read(&dir)?;
        if manifest.records.is_none() {
            return Ok(Self {
                id: manifest.id,
                release: manifest.release,
                assets_only: true,
                requires: manifest.requires.unwrap_or_default(),
                before: Vec::new(),
                after: Vec::new(),
            });
        }
        let path = manifest.records_path(&dir)?;
        let file = File::open(&path).map_err(|error| {
            io::Error::new(error.kind(), format!("{}: {error}", path.display()))
        })?;
        let meta =
            mrec::read_package_metadata(BufReader::new(file)).map_err(|error| at(&path, error))?;
        manifest
            .validate_order(meta.order())
            .map_err(|error| at(&path, error))?;
        Ok(Self {
            id: meta.id,
            release: meta.release,
            assets_only: false,
            requires: meta.requires,
            before: meta.before,
            after: meta.after,
        })
    }

    pub fn order(&self) -> PackageOrder<'_> {
        PackageOrder {
            id: &self.id,
            release: self.release,
            requires: &self.requires,
            before: &self.before,
            after: &self.after,
        }
    }
}

/// A selected profile and the exact predecessor used for an explicit publication.
#[derive(Clone)]
pub struct ProfileDraft {
    installed: InstalledProfile,
    predecessor: Vec<u8>,
}

impl ProfileDraft {
    pub fn open(root: &GameRoot, name: &str) -> io::Result<Self> {
        let (mut installed, predecessor) = root.read_profile_snapshot(name)?;
        for folder in &mut installed.profile.packages {
            let resolved = root.package_dir(folder)?;
            *folder = resolved
                .strip_prefix(root.path())
                .expect("checked installed package directory")
                .to_path_buf();
        }
        Ok(Self {
            installed,
            predecessor,
        })
    }

    pub fn installed(&self) -> &InstalledProfile {
        &self.installed
    }

    pub fn select(&self, packages: Vec<PathBuf>) -> io::Result<InstalledProfile> {
        let mut profile = self.installed.profile.clone();
        profile.packages = packages;
        self.installed
            .root
            .select_profile(self.installed.name.clone(), profile)
    }

    /// Check the byte predecessor before preparing or publishing the candidate.
    pub fn check_current(&self) -> io::Result<()> {
        let path = self.installed.root.profile_path(&self.installed.name)?;
        match read(&path) {
            Ok(bytes) if bytes == self.predecessor => return Ok(()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Err(io::Error::other(format!(
            "{} changed on disk. Reload the selected profile before saving.",
            path.display(),
        )))
    }

    pub fn receipt(&self) -> mundus_vfs::ResourceFingerprint {
        mundus_vfs::ResourceFingerprint::from_bytes(&self.predecessor)
    }

    pub(super) fn lock_current(&self) -> io::Result<File> {
        let path = self.installed.root.profile_path(&self.installed.name)?;
        let lock_path = self
            .installed
            .root
            .checked_path(&path.with_file_name(".Profile.lock"))?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)?;
        lock.lock()?;
        self.check_current()?;
        Ok(lock)
    }

    fn portable_package_paths(installed: &InstalledProfile) -> io::Result<Vec<String>> {
        installed
            .profile
            .packages
            .iter()
            .map(|folder| {
                let resolved = installed.root.package_dir(folder)?;
                let relative = resolved
                    .strip_prefix(installed.root.path())
                    .expect("checked installed package directory");
                let components = relative
                    .components()
                    .map(|part| {
                        part.as_os_str()
                            .to_str()
                            .filter(|name| !name.contains('\\'))
                    })
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| {
                        at(
                            folder,
                            "package folder cannot be written as a portable profile path",
                        )
                    })?;
                Ok(components.join("/"))
            })
            .collect()
    }

    /// Publish only the package list. Validation runs before any profile files are written.
    pub fn save(
        self,
        packages: Vec<PathBuf>,
        validate: impl FnOnce(&InstalledProfile) -> io::Result<()>,
    ) -> io::Result<Self> {
        self.check_current()?;
        let installed = self.select(packages)?;
        let packages = Self::portable_package_paths(&installed)?;
        validate(&installed)?;
        let path = installed.root.profile_path(&installed.name)?;
        let _lock = self.lock_current()?;
        let mut document: serde_json::Value = serde_json::from_slice(&self.predecessor)?;
        document["packages"] = serde_json::to_value(packages)?;
        let mut predecessor = serde_json::to_vec_pretty(&document)?;
        predecessor.push(b'\n');
        let parent = path.parent().expect("installed profile directory");
        let staged = stage_write(parent, &predecessor)?;
        self.check_current()?;
        persist_write(staged, &path)?;
        Ok(Self {
            installed,
            predecessor,
        })
    }
}
