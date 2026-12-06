//! One keyed change in the package's declared placement section.
use mundus_records::PlacementKey;
use mundus_vfs::{DeltaPublication, PublicationGuard, publish_delta_guarded};

use super::*;
use crate::placement_input::{PlacementEditInput, PlacementOperation};

const SECTION: &str = "records/placements.json";

pub(in crate::records::installation) type PlacementReceipts =
    BTreeMap<PackageId, BTreeMap<PlacementSectionMount, ResourceFingerprint>>;

#[derive(Debug, Serialize)]
pub struct PlacementSave {
    pub section: PlacementSectionMount,
    pub payload_written: u64,
    pub catalog_written: u64,
    pub manifest_written: u64,
}

pub(in crate::records::installation) fn admitted(
    assets: &BTreeMap<PackageId, Range<usize>>,
    receipts: &[PlacementSectionReceipt],
) -> PlacementReceipts {
    let mut owners: Vec<_> = assets
        .iter()
        .filter(|(_, range)| !range.is_empty())
        .collect();
    owners.sort_unstable_by_key(|(_, range)| range.start);
    // An accepted package with no sections is distinct from a package
    // intentionally omitted by the next session's selection.
    let mut expected: PlacementReceipts = assets
        .keys()
        .map(|provider| (provider.clone(), BTreeMap::new()))
        .collect();
    for receipt in receipts {
        let index = owners.partition_point(|(_, range)| range.end <= receipt.mount);
        let (package, range) = owners[index];
        expected.entry(package.clone()).or_default().insert(
            PlacementSectionMount {
                mount: receipt.mount - range.start,
                key: receipt.key.clone(),
            },
            receipt.fingerprint,
        );
    }
    expected
}

fn read_mount(root: &GameRoot, path: &Path) -> io::Result<Vfs> {
    Ok(Vfs::new(vec![crate::installed_assets::open_source(
        root, path,
    )?]))
}

impl ModTarget {
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// The edit uses the accepted package, key and native format. The supplied
    /// validator checks the candidate's world binding even under a later winner.
    pub fn save_placement(
        &self,
        key: &PlacementKey,
        change: Option<&PlacementOperation>,
        host_budget: u64,
        validate: impl Fn(&RecordStore, &placement_input::ResolvedPlacement) -> io::Result<()>,
    ) -> io::Result<PlacementSave> {
        let mut source = self
            .source
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        let _profile = self.disk.lock_current()?;
        let _package = self.lock()?;
        let (mut manifest, _) = self.check_inputs(&source)?;
        let mut files = self
            .session
            .read_profile_files(None, Some(&self.directory), true)?;
        let records = files.open_records()?;
        let provider = &source.package;
        let expected = self.records_receipts.placements(provider)?;
        if manifest.placements.len() != expected.len() {
            return Err(invalid(
                "the target placement sections changed on disk; reload Placement",
            ));
        }
        let paths = &files.assets[provider];
        let mut destination = None;
        for descriptor in &manifest.placements {
            let mount = read_mount(&self.session.root, &paths[descriptor.mount])?;
            let fingerprint = expected[descriptor];
            check_receipt(&mount, descriptor, fingerprint)?;
            if placement_input::section_contains(&mount, &descriptor.key, key, host_budget)? {
                if destination.replace(descriptor.clone()).is_some() {
                    return Err(invalid(format!("duplicate placement operation for {key}")));
                }
            }
        }
        if change.is_none() && destination.is_none() {
            return Err(invalid(format!(
                "{provider} has no placement override for {key}"
            )));
        }
        if key.origin() == provider
            && (!matches!(change, Some(PlacementOperation::Put { .. })) || destination.is_none())
        {
            return Err(invalid(format!(
                "{key} requires its owned Placement origin Put"
            )));
        }
        let section = destination
            .or_else(|| manifest.placements.first().cloned())
            .unwrap_or_else(|| PlacementSectionMount {
                mount: manifest.assets.len(),
                key: SECTION.into(),
            });
        let previous = expected.get(&section).copied();
        let body = match previous {
            Some(previous) => {
                let mount = read_mount(&self.session.root, &paths[section.mount])?;
                placement_input::read_section(&mount, &section.key, previous.len, host_budget)?
            }
            None => br#"{"version":2,"operations":[]}"#.to_vec(),
        };
        if previous.is_some_and(|expected| ResourceFingerprint::from_bytes(&body) != expected) {
            return Err(invalid(
                "the target placement section changed while opening it; reload Placement",
            ));
        }
        let bytes = placement_input::replace_section_row(&body, key, change)?;
        let fingerprint = ResourceFingerprint::from_bytes(&bytes);
        let stage = tempfile::tempdir_in(&self.directory)?;
        let staged = confined(stage.path(), Path::new(&section.key))?;
        atomic_write(&staged, &bytes)?;
        let candidate_mount = Mount::loose(stage.path())?;
        let new_section = previous.is_none();
        if new_section {
            files
                .placements
                .entry(provider.clone())
                .or_insert_with(|| PackagePlacementInput {
                    sections: Vec::new(),
                    ledger: None,
                    requires: source.requires.clone(),
                })
                .sections
                .push(section.clone());
        }
        // Open source mounts directly. Validation must not populate any cache.
        let mut mounts = Vec::new();
        let mut owners = BTreeMap::new();
        let snapshot = records.snapshot();
        for &symbol in snapshot.load_order() {
            let id = snapshot.package(symbol).expect("accepted package");
            let first = mounts.len();
            for path in &files.assets[id] {
                mounts.push(crate::installed_assets::open_source(
                    &self.session.root,
                    path,
                )?);
            }
            if id == provider && new_section {
                mounts.push(candidate_mount.clone());
            }
            owners.insert(id.clone(), first..mounts.len());
        }
        let (_, receipts) = placement_input::resolve_for_authoring(
            &records,
            &files.placements,
            &mounts,
            &owners,
            host_budget,
            PlacementEditInput {
                provider,
                section: &section,
                mount: &candidate_mount,
                key,
            },
            validate,
        )?;
        let mut accepted = self
            .records_receipts
            .0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        let actual = admitted(&owners, &receipts);
        let mut next = accepted.placements.clone();
        next.entry(provider.clone())
            .or_default()
            .insert(section.clone(), fingerprint);
        if actual != next {
            return Err(invalid(
                "an opened placement section changed on disk; reload Placement",
            ));
        }
        let manifest_path = confined(&self.directory, Path::new(MANIFEST))?;
        let check_manifest = || {
            read(&manifest_path)
                .is_ok_and(|bytes| ResourceFingerprint::from_bytes(&bytes) == source.manifest)
        };
        let mut receipt = PlacementSave {
            section: section.clone(),
            payload_written: 0,
            catalog_written: 0,
            manifest_written: 0,
        };
        if let Some(previous) = previous {
            if previous != fingerprint {
                let path = &paths[section.mount];
                let vfs = read_mount(&self.session.root, path)?;
                check_receipt(&vfs, &section, previous)?;
                if vfs.is_packed_snapshot() {
                    let stats = publish_delta_guarded(
                        &Vfs::new(vec![candidate_mount]),
                        path,
                        DeltaPublication {
                            marker: &section.key,
                            expected_marker: Some(previous),
                            changed: &[&section.key],
                            removed: &[],
                            aliases: &[],
                            max_written_bytes: u64::MAX,
                        },
                        PublicationGuard::new(&|| true, &|| {
                            check_manifest() && check_receipt(&vfs, &section, previous).is_ok()
                        }),
                    )?;
                    receipt.payload_written = stats.entries.written_bytes;
                    receipt.catalog_written = stats.catalog_bytes;
                } else {
                    let file = confined(path, Path::new(&section.key))?;
                    let staged = stage_write(file.parent().expect("checked section path"), &bytes)?;
                    check_receipt(&vfs, &section, previous)?;
                    if !check_manifest() {
                        return Err(invalid(
                            "the target manifest changed before placement publication",
                        ));
                    }
                    persist_write(staged, &file)?;
                    receipt.payload_written = fingerprint.len;
                }
            }
        } else {
            // A new section gets a private content-addressed mount. Only the
            // manifest publishes it, keeping other package-local slots stable.
            let relative = Path::new("EditorPlacement").join(
                blake3::Hash::from_bytes(fingerprint.digest)
                    .to_hex()
                    .as_str(),
            );
            let path = confined(&self.directory, &relative.join(&section.key))?;
            match read_optional(&path)? {
                Some(existing) if existing != bytes => {
                    return Err(invalid(
                        "placement content address contains different bytes",
                    ));
                }
                Some(_) => (),
                None => {
                    atomic_write(&path, &bytes)?;
                    receipt.payload_written = fingerprint.len;
                }
            }
            manifest.assets.push(relative);
            manifest.placements.push(section.clone());
            let bytes = json_bytes(&manifest)?;
            self.publish_manifest(stage_write(&self.directory, &bytes)?, source.manifest)?;
            receipt.manifest_written = bytes.len() as u64;
            source.manifest = ResourceFingerprint::from_bytes(&bytes);
            accepted.packages.insert(
                self.directory.clone(),
                PackageReceipts {
                    manifest: source.manifest,
                    records: source.records,
                },
            );
        }
        accepted.placements = next;
        Ok(receipt)
    }
}

impl RecordsReceipts {
    fn placements(
        &self,
        provider: &PackageId,
    ) -> io::Result<BTreeMap<PlacementSectionMount, ResourceFingerprint>> {
        let inputs = self
            .0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        Ok(inputs.placements.get(provider).cloned().unwrap_or_default())
    }
}

fn check_receipt(
    mount: &Vfs,
    section: &PlacementSectionMount,
    expected: ResourceFingerprint,
) -> io::Result<()> {
    if terrain_predecessor(mount, &section.key)? != expected {
        return Err(invalid(format!(
            "placement section {} changed on disk; reload Placement",
            section.key
        )));
    }
    Ok(())
}
