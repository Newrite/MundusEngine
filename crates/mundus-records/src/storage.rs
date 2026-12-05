//! Package documents, authored mount discovery, and readers for cooked record bodies.

mod fingerprint;
mod format;
#[cfg(test)]
mod tests;
mod value;
mod writable;

pub use writable::{
    WritablePackage, WritablePublication, check_packed_publication_history,
    check_publication_history, publish_package_file,
};

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mundus_vfs::{ResourceFingerprint, Vfs};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    IdLedger, Lookup, Operation, Package, PackageId, PackedKey, RecordHandle, RecordKey,
    RecordType, Registry, SchemaId, Snapshot, Winner, mrec,
    resident::{Arena, ArenaBuilder, RecordView, ReferenceView, ResidentStats, Root},
};

pub const AUTHORING_KEY: &str = "records/package.kdl";
pub const PROFILE_KEY: &str = "records/profile.json";
pub const VERSION: u32 = 1;
pub const CATALOG_KEY: &str = format::CATALOG_KEY;
pub const WRITABLE_KEY: &str = "Records.mrec";
const VFS_WRITABLE_KEY: &str = "records.mrec";
const OBSOLETE_AUTHORING_KEY: &str = "records/package.json";

/// Parse a field in the inspector with the same numeric and duplicate-key
/// rules as a complete authoring document or a checked packed body.
pub fn parse_field_value(text: &str) -> Result<Value, serde_json::Error> {
    value::strict(text.as_bytes())
}

#[derive(Debug)]
pub enum StorageError {
    Record(crate::Error),
    Io {
        resource: String,
        error: io::Error,
    },
    Json {
        resource: String,
        error: serde_json::Error,
    },
    Invalid(String),
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Record(error) => std::fmt::Display::fmt(error, out),
            Self::Io { resource, error } => write!(out, "{resource}: {error}"),
            Self::Json { resource, error } => write!(out, "{resource}: {error}"),
            Self::Invalid(message) => out.write_str(message),
        }
    }
}

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Record(error) => Some(error),
            Self::Io { error, .. } => Some(error),
            Self::Json { error, .. } => Some(error),
            Self::Invalid(_) => None,
        }
    }
}

impl From<crate::Error> for StorageError {
    fn from(error: crate::Error) -> Self {
        Self::Record(error)
    }
}

impl StorageError {
    fn io(resource: impl Into<String>, error: io::Error) -> Self {
        Self::Io {
            resource: resource.into(),
            error,
        }
    }

    fn json(resource: impl Into<String>, error: serde_json::Error) -> Self {
        Self::Json {
            resource: resource.into(),
            error,
        }
    }
}

fn invalid(message: impl Into<String>) -> StorageError {
    StorageError::Invalid(message.into())
}

#[derive(Clone, Debug, PartialEq)]
pub struct PackageDocument {
    pub version: u32,
    pub id: PackageId,
    pub release: u32,
    pub requires: BTreeMap<PackageId, u32>,
    pub before: Vec<PackageId>,
    pub after: Vec<PackageId>,
    pub ledger: IdLedger,
    pub records: Vec<OperationDocument>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OperationDocument {
    pub key: RecordKey,
    pub schema: SchemaId,
    pub version: u32,
    pub editor_id: Option<String>,
    pub op: Operation,
    pub value: Option<Value>,
}

/// A selected operation and its provenance in one accepted editing snapshot.
#[derive(Clone, Debug)]
pub struct RecordVersion {
    pub provider: PackageId,
    pub release: u32,
    pub source: Arc<str>,
    pub operation: OperationDocument,
}

impl PackageDocument {
    pub fn empty(id: PackageId) -> Self {
        Self {
            version: VERSION,
            id,
            release: 1,
            requires: BTreeMap::new(),
            before: Vec::new(),
            after: Vec::new(),
            ledger: IdLedger::default(),
            records: Vec::new(),
        }
    }

    /// Reserve a number in this document's persistent ledger. Save the document
    /// with the definition in the same writer transaction to publish the key.
    pub fn allocate_key(&mut self) -> Result<RecordKey, StorageError> {
        Ok(RecordKey::new(self.id.clone(), self.ledger.allocate()?))
    }

    /// Withdraw an origin definition permanently. Overrides use a tombstone
    /// instead, which can be removed or superseded by a later complete Put.
    pub fn retire_definition(&mut self, key: &RecordKey) -> Result<(), StorageError> {
        let index = self
            .records
            .iter()
            .position(|row| row.key == *key && row.op == Operation::Put);
        let Some(index) = index.filter(|_| key.origin() == &self.id) else {
            return Err(invalid(format!(
                "{} does not own a live definition {key}",
                self.id
            )));
        };
        self.ledger.retire(key.local())?;
        self.records.remove(index);
        Ok(())
    }
}

/// Detect a records namespace without reading a catalog or any record bodies.
pub fn advertised(vfs: &Vfs) -> io::Result<bool> {
    for layer in vfs.authored_layers() {
        for key in [
            PROFILE_KEY,
            AUTHORING_KEY,
            CATALOG_KEY,
            VFS_WRITABLE_KEY,
            OBSOLETE_AUTHORING_KEY,
        ] {
            match layer.resource_len(key) {
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(false)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    version: u32,
    #[serde(default)]
    required: BTreeSet<String>,
    #[serde(default)]
    packages: BTreeSet<PackageId>,
}

impl Profile {
    fn merge(&mut self, input: Self) -> Result<(), StorageError> {
        if input.version != VERSION {
            return Err(invalid(format!(
                "{PROFILE_KEY} version {} is unsupported, expected {VERSION}",
                input.version
            )));
        }
        if let Some(other) = input
            .required
            .iter()
            .find(|value| value.as_str() != "records-v1")
        {
            return Err(invalid(format!(
                "unsupported required records capability {other}"
            )));
        }
        self.version = VERSION;
        self.required.extend(input.required);
        self.packages.extend(input.packages);
        Ok(())
    }
}

struct Layer {
    package: Package,
    records: Option<mrec::PackedRecords>,
    stamp: ResourceFingerprint,
    authored_mount: Option<usize>,
}

impl Layer {
    fn from_packed(
        metadata: mrec::Metadata<'_>,
        bytes: Arc<Vec<u8>>,
        source: Arc<str>,
        registry: &Registry,
    ) -> Result<Self, StorageError> {
        let stamp = metadata.payload_fingerprint();
        let package = metadata
            .package(registry, Arc::clone(&source))
            .map_err(|error| invalid(format!("{source}: {error}")))?;
        Ok(Self {
            package,
            records: Some(metadata.into_source(bytes)),
            stamp,
            authored_mount: None,
        })
    }

    fn from_document(
        document: &PackageDocument,
        source: Arc<str>,
        registry: &Registry,
        stamp: ResourceFingerprint,
    ) -> Result<Self, StorageError> {
        // Authoring documents are transient. Use the same binary compiler as
        // Save and Cook, then use the installed path for validation and views.
        let bytes = Arc::new(
            format::encode_document(document, registry)
                .map_err(|error| invalid(format!("{source}: {error}")))?,
        );
        let metadata = mrec::inspect(&bytes)?;
        let mut layer = Self::from_packed(metadata, Arc::clone(&bytes), source, registry)?;
        layer.stamp = stamp;
        Ok(layer)
    }
}

/// Binary search touches only packed keys. Arena roots and cached content
/// digests use the position of the matching key.
struct ResidentIndex {
    keys: Box<[PackedKey]>,
    roots: Box<[Root]>,
    fingerprints: Box<[ResourceFingerprint]>,
}

#[derive(Default)]
struct Inputs {
    profile: Profile,
    layers: Vec<Arc<Layer>>,
    catalog_bytes: u64,
    registry: Registry,
    open_and_decode: Duration,
}

enum Source {
    Packed(String, Arc<Vec<u8>>, Option<usize>),
    Authored(String, Vec<u8>, Option<usize>),
    Assets(AssetPackage),
}

/// Metadata for a package that participates in profile order without a Records file.
#[derive(Clone)]
pub struct AssetPackage {
    pub id: PackageId,
    pub release: u32,
    pub requires: BTreeMap<PackageId, u32>,
    pub manifest: ResourceFingerprint,
}

/// Each entry occupies its original position in the installed profile.
pub enum InstalledInput {
    Records(String, Vec<u8>),
    Assets(AssetPackage),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum OpenMode {
    Runtime,
    Editor,
    Cooker,
}

impl Inputs {
    fn load(vfs: &Vfs, registry: &Registry) -> Result<Self, StorageError> {
        Self::load_with_mode(vfs, registry, OpenMode::Cooker)
    }

    fn load_with_mode(
        vfs: &Vfs,
        registry: &Registry,
        mode: OpenMode,
    ) -> Result<Self, StorageError> {
        let start = Instant::now();
        let mut profile = Profile::default();
        let mut metadata_bytes = 0;
        let mut inputs = Vec::new();
        for (index, vfs) in vfs.authored_layers().enumerate() {
            let mount = index + 1;
            match vfs.resource_len(OBSOLETE_AUTHORING_KEY) {
                Ok(_) => {
                    return Err(invalid(format!(
                        "mount {mount}/{OBSOLETE_AUTHORING_KEY}: obsolete Records authoring format, use {AUTHORING_KEY}"
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(StorageError::io(OBSOLETE_AUTHORING_KEY, error)),
            }
            if let Some(bytes) = optional_resource(&vfs, PROFILE_KEY)? {
                metadata_bytes += bytes.len() as u64;
                profile.merge(decode_json(PROFILE_KEY, &bytes)?)?;
            }
            let manifest = optional_resource(&vfs, CATALOG_KEY)?;
            let writable = optional_resource(&vfs, VFS_WRITABLE_KEY)?;
            if let Some(bytes) = manifest {
                if writable.is_some() {
                    return Err(invalid(format!(
                        "records mount {mount} has two packed sources"
                    )));
                }
                metadata_bytes += bytes.len() as u64;
                let files = format::read_bundle(&vfs, &bytes)?;
                inputs.extend(files.into_iter().map(|(key, bytes)| {
                    Source::Packed(format!("mount {mount}/{key}"), Arc::new(bytes), Some(index))
                }));
            } else if let Some(bytes) = writable {
                inputs.push(Source::Packed(
                    format!("mount {mount}/{VFS_WRITABLE_KEY}"),
                    Arc::new(bytes),
                    Some(index),
                ));
            } else if mode != OpenMode::Runtime
                && let Some(bytes) = optional_resource(&vfs, AUTHORING_KEY)?
            {
                inputs.push(Source::Authored(
                    format!("mount {mount}/{AUTHORING_KEY}"),
                    bytes,
                    Some(index),
                ));
            }
        }
        let mut result = Self::decode(inputs, registry)?;
        result.profile = profile;
        result.catalog_bytes += metadata_bytes;
        result.open_and_decode = start.elapsed();
        Ok(result)
    }

    fn decode(sources: Vec<Source>, seed: &Registry) -> Result<Self, StorageError> {
        Self::decode_checked(sources, seed, |_, _| Ok(()))
    }

    fn decode_checked(
        sources: Vec<Source>,
        seed: &Registry,
        mut check: impl FnMut(&str, &mrec::Metadata<'_>) -> Result<(), StorageError>,
    ) -> Result<Self, StorageError> {
        let packed = sources
            .iter()
            .map(|source| -> Result<_, StorageError> {
                match source {
                    Source::Packed(name, bytes, _) => {
                        let metadata = mrec::inspect(bytes)
                            .map_err(|error| invalid(format!("{name}: {error}")))?;
                        check(name, &metadata)?;
                        Ok(Some(metadata))
                    }
                    Source::Authored(..) | Source::Assets(_) => Ok(None),
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let has_authoring = sources
            .iter()
            .any(|source| matches!(source, Source::Authored(..)));
        let mut registry = if has_authoring {
            seed.clone()
        } else {
            Registry::default()
        };
        for metadata in packed.iter().flatten() {
            for schema in &metadata.schemas {
                if schema.owner != metadata.id {
                    return Err(invalid(format!(
                        "{} cannot declare schema {} owned by {}",
                        metadata.id, schema.id, schema.owner
                    )));
                }
                if has_authoring
                    && registry.get(schema.id.as_str()).is_some_and(|existing| {
                        existing.owner == schema.owner
                            && existing.fingerprint() == schema.fingerprint()
                    })
                {
                    continue;
                }
                registry.register(schema.clone())?;
            }
        }
        registry.validate_links()?;
        let mut result = Self::default();
        for (input, packed) in sources.iter().zip(packed) {
            let (mut layer, len, mount) = match (input, packed) {
                (Source::Packed(name, bytes, mount), Some(metadata)) => (
                    Layer::from_packed(
                        metadata,
                        Arc::clone(bytes),
                        Arc::from(name.as_str()),
                        &registry,
                    )?,
                    bytes.len(),
                    *mount,
                ),
                (Source::Authored(name, bytes, mount), None) => {
                    let document = decode_authoring(name, bytes)?;
                    (
                        Layer::from_document(
                            &document,
                            Arc::from(name.as_str()),
                            &registry,
                            ResourceFingerprint::from_bytes(bytes),
                        )?,
                        bytes.len(),
                        *mount,
                    )
                }
                (Source::Assets(assets), None) => (
                    Layer {
                        package: Package {
                            id: assets.id.clone(),
                            release: assets.release,
                            requires: assets.requires.clone(),
                            before: Vec::new(),
                            after: Vec::new(),
                            ledger: IdLedger::default(),
                            records: Vec::new(),
                        },
                        records: None,
                        stamp: assets.manifest,
                        authored_mount: None,
                    },
                    0,
                    None,
                ),
                _ => unreachable!("input metadata was constructed from the input variant"),
            };
            layer.authored_mount = mount;
            result.catalog_bytes += len as u64;
            result.layers.push(Arc::new(layer));
        }
        result.registry = registry;
        Ok(result)
    }

    /// Full loose profiles and their cooked worlds need a provider for seeded
    /// Core descriptors. A detached overlay only publishes its own packages.
    fn with_seeded_core(mut self) -> Result<Self, StorageError> {
        let core: PackageId = "mundus.core".parse()?;
        if self
            .layers
            .iter()
            .any(|layer| layer.package.requires.contains_key(&core))
            && !self.layers.iter().any(|layer| layer.package.id == core)
            && self
                .registry
                .descriptors()
                .any(|schema| schema.owner == core)
        {
            let doc = PackageDocument::empty(core);
            self.layers.insert(
                0,
                writable_layer(&doc, &self.registry, Arc::from(WRITABLE_KEY))?,
            );
        }
        Ok(self)
    }

    fn check_profile(&self) -> Result<(), StorageError> {
        if self.layers.is_empty() && self.profile.required.contains("records-v1") {
            return Err(invalid("records-v1 requires a records companion catalog"));
        }
        for required in &self.profile.packages {
            if !self
                .layers
                .iter()
                .any(|layer| &layer.package.id == required)
            {
                return Err(invalid(format!(
                    "required records profile package {required} is unavailable"
                )));
            }
        }
        Ok(())
    }
}

/// Read the actual resource pinned to this layer. Only absence can fall back.
fn optional_resource(vfs: &Vfs, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
    match vfs.read(key) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(StorageError::io(key, error)),
    }
}

fn decode_authoring(resource: &str, bytes: &[u8]) -> Result<PackageDocument, StorageError> {
    let text =
        std::str::from_utf8(bytes).map_err(|error| invalid(format!("{resource}: {error}")))?;
    crate::authoring::parse(text).map_err(|error| invalid(format!("{resource}: {error}")))
}

fn decode_json<T: DeserializeOwned>(resource: &str, bytes: &[u8]) -> Result<T, StorageError> {
    #[derive(Deserialize)]
    struct Header {
        version: u32,
    }

    match serde_json::from_slice(bytes) {
        Ok(record) => Ok(record),
        Err(error) => {
            // Version diagnostics remain explicit if an older shape itself is
            // incompatible with the current document parser.
            if let Ok(header) = serde_json::from_slice::<Header>(bytes)
                && header.version != VERSION
            {
                return Err(invalid(format!(
                    "{resource} version {} is unsupported, expected {VERSION}",
                    header.version
                )));
            }
            Err(StorageError::json(resource, error))
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReadMetrics {
    pub body_bytes: u64,
    pub payload_bytes_read: u64,
}

/// Logical size of record-store entries. Excludes allocator overhead and VFS
/// verification blocks. Package names are counted once per active package.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LayoutStats {
    pub package_names: usize,
    pub package_name_bytes: usize,
    pub records: usize,
    pub body_bytes: u64,
    pub schemas: usize,
    pub component_values: usize,
    pub record_references: usize,
    pub resident: ResidentStats,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OpenTimings {
    pub open_and_decode: Duration,
    pub resolve_and_validate: Duration,
    pub prepare_resident_store: Duration,
}

#[derive(Clone)]
pub struct RecordStore {
    source_layers: Option<Arc<[Arc<Layer>]>>,
    snapshot: Snapshot,
    arena: Arc<Arena>,
    index: Arc<ResidentIndex>,
    registry: Arc<Registry>,
    profile: Arc<Profile>,
    stamp: [u8; 32],
    catalog_bytes: u64,
    writable: Option<usize>,
    timings: OpenTimings,
    authored_mounts: Arc<BTreeMap<PackageId, usize>>,
}

impl RecordStore {
    /// Open an installed profile with source files already selected by its manifest.
    /// Sources are in profile order. Packed descriptors are the sole schema authority.
    pub fn from_packed(sources: Vec<(String, Vec<u8>)>) -> Result<Self, StorageError> {
        Self::from_packed_checked(sources, false, |_, _| Ok(()))
    }

    /// Preserve source bodies for full-operation edits and tools that inspect older layers.
    pub fn from_packed_for_editing(sources: Vec<(String, Vec<u8>)>) -> Result<Self, StorageError> {
        Self::from_packed_checked(sources, true, |_, _| Ok(()))
    }

    /// Let the owner of the file layout check manifest agreement while the
    /// package header and descriptor table are already verified and open.
    pub fn from_packed_checked(
        sources: Vec<(String, Vec<u8>)>,
        editing: bool,
        check: impl FnMut(&str, &mrec::Metadata<'_>) -> Result<(), StorageError>,
    ) -> Result<Self, StorageError> {
        Self::from_installed_checked(
            sources
                .into_iter()
                .map(|(name, bytes)| InstalledInput::Records(name, bytes))
                .collect(),
            editing,
            check,
        )
    }

    pub fn from_installed_checked(
        sources: Vec<InstalledInput>,
        editing: bool,
        check: impl FnMut(&str, &mrec::Metadata<'_>) -> Result<(), StorageError>,
    ) -> Result<Self, StorageError> {
        let start = Instant::now();
        let mut inputs = Inputs::decode_checked(
            sources
                .into_iter()
                .map(|source| match source {
                    InstalledInput::Records(name, bytes) => {
                        Source::Packed(name, Arc::new(bytes), None)
                    }
                    InstalledInput::Assets(package) => Source::Assets(package),
                })
                .collect(),
            &Registry::default(),
            check,
        )?;
        inputs.open_and_decode = start.elapsed();
        let mode = if editing {
            OpenMode::Editor
        } else {
            OpenMode::Runtime
        };
        Self::resolve(inputs, None, mode)
    }

    pub fn open(vfs: &Vfs, registry: &Registry) -> Result<Option<Self>, StorageError> {
        Self::open_with_mode(vfs, registry, OpenMode::Runtime)
    }

    /// Open world sources for cooking using KDL or packed packages.
    pub fn open_for_cooking(vfs: &Vfs, registry: &Registry) -> Result<Option<Self>, StorageError> {
        Self::open_with_mode(vfs, registry, OpenMode::Cooker)
    }

    /// Validate one detached authoring package with the same compiler and
    /// effective-link checks used by the normal store opener.
    pub fn validate_authoring(text: &str, registry: &Registry) -> Result<(), StorageError> {
        let source = Source::Authored(AUTHORING_KEY.into(), text.as_bytes().to_vec(), None);
        let inputs = Inputs::decode(vec![source], registry)?.with_seeded_core()?;
        Self::resolve(inputs, None, OpenMode::Runtime)?;
        Ok(())
    }

    /// Open an independent editable view of a checked authoring or packed profile.
    pub fn open_for_editing(vfs: &Vfs, registry: &Registry) -> Result<Option<Self>, StorageError> {
        Self::open_with_mode(vfs, registry, OpenMode::Editor)
    }

    fn open_with_mode(
        vfs: &Vfs,
        registry: &Registry,
        mode: OpenMode,
    ) -> Result<Option<Self>, StorageError> {
        let inputs = Inputs::load_with_mode(vfs, registry, mode)?.with_seeded_core()?;
        inputs.check_profile()?;
        if inputs.layers.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self::resolve(inputs, None, mode)?))
    }

    fn resolve(
        inputs: Inputs,
        writable: Option<usize>,
        mode: OpenMode,
    ) -> Result<Self, StorageError> {
        let resolve_start = Instant::now();
        let snapshot = Snapshot::resolve(
            inputs.layers.iter().map(|layer| &layer.package),
            &inputs.registry,
        )?;
        let resolve_and_validate = resolve_start.elapsed();
        let residency_start = Instant::now();
        let mut builder = ArenaBuilder::default();
        let winners = snapshot.entries();
        let mut keys = Vec::with_capacity(winners.len());
        let mut roots = Vec::with_capacity(winners.len());
        {
            let providers = inputs
                .layers
                .iter()
                .filter_map(|layer| layer.records.as_ref().map(|records| (layer, records)))
                .map(|(layer, records)| {
                    let reader = records.reader(&snapshot)?;
                    Ok((&layer.package.id, (&layer.package, reader)))
                })
                .collect::<Result<BTreeMap<_, _>, StorageError>>()?;
            for winner in winners.filter(|winner| winner.op == Operation::Put) {
                let provider = snapshot.package(winner.provider).expect("indexed provider");
                let (package, reader) = &providers[provider];
                let key = snapshot.key(winner.key).expect("indexed origin");
                let row = package
                    .records
                    .binary_search_by(|row| row.key.cmp(&key))
                    .expect("winner metadata came from this layer");
                let root = reader.record(row, &mut builder).map_err(|error| {
                    invalid(format!("{provider} {} for {key}: {error}", winner.source))
                })?;
                keys.push(winner.key);
                roots.push(root);
            }
        }
        let arena = Arc::new(builder.finish());
        let mut fingerprint = fingerprint::Scratch::default();
        let fingerprints = keys
            .iter()
            .zip(&roots)
            .map(|(&key, root)| fingerprint.hash(RecordView::new(&arena, &snapshot, key, root)))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let index = Arc::new(ResidentIndex {
            keys: keys.into_boxed_slice(),
            roots: roots.into_boxed_slice(),
            fingerprints,
        });
        let stamp = profile_stamp(&inputs.registry, &inputs.profile, &inputs.layers, None)?;
        let authored_mounts = inputs
            .layers
            .iter()
            .filter_map(|layer| {
                layer
                    .authored_mount
                    .map(|mount| (layer.package.id.clone(), mount))
            })
            .collect();
        let source_layers = (mode != OpenMode::Runtime).then(|| inputs.layers.into());
        Ok(Self {
            source_layers,
            snapshot,
            arena,
            index,
            registry: Arc::new(inputs.registry),
            profile: Arc::new(inputs.profile),
            stamp,
            catalog_bytes: inputs.catalog_bytes,
            writable,
            authored_mounts: Arc::new(authored_mounts),
            timings: OpenTimings {
                open_and_decode: inputs.open_and_decode,
                resolve_and_validate,
                prepare_resident_store: residency_start.elapsed(),
            },
        })
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// Once domain-specific admission is complete, Game only needs the resident winners.
    pub fn release_sources(&mut self) {
        self.source_layers = None;
    }

    /// Read the authored versions of one key in resolved application order.
    /// Historical references retain their saved keys, even when their targets
    /// are no longer live. No losing body enters the resident value table.
    pub fn record_versions(&self, key: &RecordKey) -> Result<Vec<RecordVersion>, StorageError> {
        let Some(chain) = self
            .snapshot
            .packed_key(key)
            .and_then(|key| self.snapshot.chain(key))
        else {
            return Ok(Vec::new());
        };
        let layers = self
            .source_layers
            .as_ref()
            .ok_or_else(|| invalid("open the profile for editing to read record versions"))?;
        let providers = layers
            .iter()
            .map(|layer| (&layer.package.id, layer))
            .collect::<BTreeMap<_, _>>();
        chain
            .iter()
            .enumerate()
            .map(|(index, candidate)| {
                let provider = self
                    .snapshot
                    .package(candidate.provider)
                    .expect("accepted provider");
                let value = match candidate.op {
                    Operation::Remove => None,
                    Operation::Put if index == chain.len() - 1 => {
                        Some(self.view_winner(candidate)?.to_document())
                    }
                    Operation::Put => {
                        let layer = providers[provider];
                        let row = layer
                            .package
                            .records
                            .binary_search_by(|row| row.key.cmp(key))
                            .expect("candidate metadata came from this layer");
                        let reader = layer
                            .records
                            .as_ref()
                            .expect("Put source")
                            .reader(&self.snapshot)?;
                        let mut builder = ArenaBuilder::default();
                        let root = reader.record(row, &mut builder)?;
                        let arena = Arc::new(builder.finish());
                        Some(
                            RecordView::new(&arena, &self.snapshot, candidate.key, &root)
                                .to_document(),
                        )
                    }
                };
                Ok(RecordVersion {
                    provider: provider.clone(),
                    release: self
                        .snapshot
                        .package_release(candidate.provider)
                        .expect("accepted release"),
                    source: Arc::clone(&candidate.source),
                    operation: OperationDocument {
                        key: key.clone(),
                        schema: candidate.schema.clone(),
                        version: candidate.version,
                        editor_id: candidate.editor_id.clone(),
                        op: candidate.op,
                        value,
                    },
                })
            })
            .collect()
    }

    /// Check the links of a changed operation using the same live target rules
    /// as the effective graph. History and ordinary profile resolution do not
    /// impose these checks on unchanged shadowed operations.
    pub fn validate_version(
        &self,
        key: &RecordKey,
        provider: &PackageId,
    ) -> Result<(), StorageError> {
        self.snapshot.validate_candidate(key, provider)?;
        Ok(())
    }

    /// Inspect shadowed Put bodies of selected types during profile admission.
    /// An owner may need to validate an origin's public name even under a tombstone.
    /// Temporary values live for one call and never enter the resident table.
    pub fn visit_overridden_puts(
        &self,
        schemas: &[&str],
        mut visit: impl FnMut(&RecordKey, &PackageId, RecordView<'_>) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        let Some(layers) = &self.source_layers else {
            let needs_source = self.snapshot.entries().any(|entry| {
                schemas.contains(&entry.schema.as_str())
                    && self
                        .snapshot
                        .chain(entry.key)
                        .is_some_and(|chain| chain.len() > 1)
            });
            return if needs_source {
                Err(invalid(
                    "source layers must be retained for origin validation",
                ))
            } else {
                Ok(())
            };
        };
        for layer in layers.iter() {
            let Some(records) = &layer.records else {
                continue;
            };
            let mut reader = None;
            for (index, row) in layer.package.records.iter().enumerate() {
                if row.op != Operation::Put || !schemas.contains(&row.schema.as_str()) {
                    continue;
                }
                let key = self.snapshot.packed_key(&row.key).expect("admitted key");
                if matches!(self.snapshot.outcome_packed(key), Lookup::Found(winner)
                    if self.snapshot.package(winner.provider) == Some(&layer.package.id))
                {
                    continue;
                }
                if reader.is_none() {
                    reader = Some(records.reader(&self.snapshot)?);
                }
                let mut builder = ArenaBuilder::default();
                let root = reader.as_ref().unwrap().record(index, &mut builder)?;
                let arena = Arc::new(builder.finish());
                visit(
                    &row.key,
                    &layer.package.id,
                    RecordView::new(&arena, &self.snapshot, key, &root),
                )?;
            }
        }
        Ok(())
    }

    /// Physical providers in profiles opened directly from developer VFS mounts.
    pub fn authored_mounts(&self) -> &BTreeMap<PackageId, usize> {
        &self.authored_mounts
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    pub fn shared_registry(&self) -> Arc<Registry> {
        Arc::clone(&self.registry)
    }

    pub fn open_timings(&self) -> OpenTimings {
        self.timings
    }

    pub fn stamp(&self) -> [u8; 32] {
        self.stamp
    }

    /// Guard the profile while a separate predecessor receipt guards the writable
    /// package bytes. Its presence and position still participate in the stamp.
    pub fn stamp_excluding_package_payload(
        &self,
        writable: &PackageId,
    ) -> Result<[u8; 32], StorageError> {
        let layers = self
            .source_layers
            .as_ref()
            .ok_or_else(|| invalid("the profile must be open for editing"))?;
        profile_stamp(&self.registry, &self.profile, layers, Some(writable))
    }

    /// Serialized package and profile bytes loaded to prepare this snapshot.
    /// Allocator memory is measured separately.
    pub fn catalog_bytes(&self) -> u64 {
        self.catalog_bytes
    }

    pub fn layout_stats(&self) -> LayoutStats {
        let resident = self.arena.stats();
        LayoutStats {
            package_names: self.snapshot.load_order().len(),
            package_name_bytes: self
                .snapshot
                .load_order()
                .iter()
                .filter_map(|&symbol| self.snapshot.package(symbol))
                .map(|id| id.as_str().len())
                .sum(),
            records: self.index.keys.len(),
            body_bytes: self.index.fingerprints.iter().map(|body| body.len).sum(),
            schemas: self.registry.descriptors().count(),
            component_values: resident.component_values,
            record_references: self
                .snapshot
                .entries()
                .map(|winner| winner.references.len())
                .sum(),
            resident,
        }
    }

    pub fn package_release(&self, id: &PackageId) -> Option<u32> {
        self.snapshot.release_of(id)
    }

    pub fn with_writable(
        &self,
        document: &PackageDocument,
        _registry: &Registry,
    ) -> Result<Self, StorageError> {
        self.with_writable_source(document, Arc::from(WRITABLE_KEY))
    }

    /// Preview the document with the same source label the publishing host uses on reopen.
    pub fn with_writable_source(
        &self,
        document: &PackageDocument,
        source: Arc<str>,
    ) -> Result<Self, StorageError> {
        let mut layers = self
            .source_layers
            .as_ref()
            .ok_or_else(|| {
                invalid("open the profile for editing before applying a writable package")
            })?
            .to_vec();
        let previous = self
            .writable
            .or_else(|| layers.iter().position(|old| old.package.id == document.id));
        let mut layer = writable_layer(document, &self.registry, source)?;
        let slot = if let Some(index) = previous {
            if layer.package.id != layers[index].package.id {
                return Err(invalid(
                    "the writable records package changed its PackageId",
                ));
            }
            Arc::get_mut(&mut layer)
                .expect("new writable layer")
                .authored_mount = layers[index].authored_mount;
            layers[index] = layer;
            index
        } else {
            layers.push(layer);
            layers.len() - 1
        };
        let inputs = Inputs {
            layers,
            profile: self.profile.as_ref().clone(),
            catalog_bytes: self.catalog_bytes,
            registry: self.registry.as_ref().clone(),
            open_and_decode: Duration::ZERO,
        };
        Self::resolve(inputs, Some(slot), OpenMode::Editor)
    }

    /// Borrow an effective definition by its persistent key without I/O or parsing.
    pub fn view(&self, key: &RecordKey) -> Option<RecordView<'_>> {
        self.view_packed(self.snapshot.packed_key(key)?)
    }

    /// Check the type, version and owner of a native or game binding.
    pub fn view_typed<T: RecordType>(
        &self,
        key: &RecordKey,
    ) -> Result<Option<RecordView<'_>>, StorageError> {
        let Some(view) = self.view(key) else {
            return Ok(None);
        };
        view.require_binding::<T>()?;
        Ok(Some(view))
    }

    /// Reject a winner obtained from any other accepted snapshot.
    pub fn view_winner(&self, winner: &Winner) -> Result<RecordView<'_>, StorageError> {
        let index = self.locate(winner)?;
        Ok(self.view_entry(index, winner.key))
    }

    /// Obtain the checked view and its content receipt with the same lookup.
    pub fn view_winner_with_fingerprint(
        &self,
        winner: &Winner,
    ) -> Result<(RecordView<'_>, ResourceFingerprint), StorageError> {
        let index = self.locate(winner)?;
        Ok((
            self.view_entry(index, winner.key),
            self.index.fingerprints[index],
        ))
    }

    /// Borrow the definition behind a handle in the generation that created it.
    pub fn view_handle<T: RecordType>(&self, handle: &RecordHandle<T>) -> Option<RecordView<'_>> {
        let winner = self.snapshot.get(handle)?;
        self.view_packed(winner.key)
    }

    /// Follow a checked numeric reference within its accepted snapshot.
    pub fn view_reference(&self, reference: ReferenceView<'_>) -> Option<RecordView<'_>> {
        if !reference.belongs_to(&self.snapshot) {
            return None;
        }
        self.view_packed(reference.packed_key())
    }

    /// Identity of the canonical typed body, independent of the packed address
    /// tables and the current author/provider. Computed on admission of the snapshot.
    pub fn body_fingerprint(&self, winner: &Winner) -> Result<ResourceFingerprint, StorageError> {
        Ok(self.index.fingerprints[self.locate(winner)?])
    }

    fn locate(&self, winner: &Winner) -> Result<usize, StorageError> {
        if !matches!(self.snapshot.outcome_packed(winner.key), Lookup::Found(active) if std::ptr::eq(active, winner))
        {
            return Err(invalid("winner belongs to a different snapshot"));
        }
        self.index
            .keys
            .binary_search(&winner.key)
            .map_err(|_| invalid("winner has no resident body"))
    }

    fn view_packed(&self, key: PackedKey) -> Option<RecordView<'_>> {
        let index = self.index.keys.binary_search(&key).ok()?;
        Some(self.view_entry(index, key))
    }

    fn view_entry(&self, index: usize, key: PackedKey) -> RecordView<'_> {
        RecordView::new(&self.arena, &self.snapshot, key, &self.index.roots[index])
    }

    pub fn stage(&self, _registry: &Registry, stage: &Path) -> Result<(), StorageError> {
        let layers = self
            .source_layers
            .as_ref()
            .ok_or_else(|| invalid("open the source for cooking before staging"))?;
        format::stage(layers, &self.profile, stage)
    }
}

fn profile_stamp(
    registry: &Registry,
    profile: &Profile,
    layers: &[Arc<Layer>],
    writable: Option<&PackageId>,
) -> Result<[u8; 32], StorageError> {
    let mut stamp = blake3::Hasher::new_derive_key("mundus.records/snapshot-source/v3");
    stamp.update(&registry.fingerprint());
    stamp.update(
        &serde_json::to_vec(profile).map_err(|error| StorageError::json(PROFILE_KEY, error))?,
    );
    for layer in layers {
        if writable == Some(&layer.package.id) {
            stamp.update(&[0]);
            let id = layer.package.id.as_str().as_bytes();
            stamp.update(&(id.len() as u64).to_le_bytes());
            stamp.update(id);
        } else {
            stamp.update(&[1]);
            stamp.update(&layer.stamp.len.to_le_bytes());
            stamp.update(&layer.stamp.digest);
        }
    }
    Ok(*stamp.finalize().as_bytes())
}

fn writable_layer(
    doc: &PackageDocument,
    registry: &Registry,
    source: Arc<str>,
) -> Result<Arc<Layer>, StorageError> {
    let bytes = Arc::new(format::encode_document(doc, registry)?);
    let metadata = mrec::inspect(&bytes)?;
    Ok(Arc::new(Layer::from_packed(
        metadata,
        Arc::clone(&bytes),
        source,
        registry,
    )?))
}

/// Cook a separately distributed overlay. References to its requirements are
/// verified once the overlay is mounted with its dependencies in a host profile.
pub fn stage_overlay(vfs: &Vfs, registry: &Registry, stage: &Path) -> Result<(), StorageError> {
    stage_overlay_inputs(Inputs::load(vfs, registry)?, stage)
}

/// Cook one authored package document selected by its logical name in a loose
/// mount. Its source name is a delivery detail; the packed layer uses the same
/// canonical resource namespace and logical declarations as a directory input.
pub fn stage_overlay_document(
    vfs: &Vfs,
    document: &str,
    registry: &Registry,
    stage: &Path,
) -> Result<(), StorageError> {
    let bytes = vfs
        .read(document)
        .map_err(|error| StorageError::io(document, error))?;
    let source = if document.ends_with(".kdl") {
        Source::Authored(document.to_owned(), bytes, None)
    } else {
        return Err(invalid(format!(
            "{document}: expected a KDL authoring document"
        )));
    };
    stage_overlay_inputs(Inputs::decode(vec![source], registry)?, stage)
}

fn stage_overlay_inputs(inputs: Inputs, stage: &Path) -> Result<(), StorageError> {
    if inputs.layers.is_empty() {
        return Err(invalid("no records package found in overlay source"));
    }
    let mut ids = BTreeSet::new();
    for layer in &inputs.layers {
        if !ids.insert(&layer.package.id) {
            return Err(invalid(format!("duplicate PackageId {}", layer.package.id)));
        }
    }
    format::stage(&inputs.layers, &inputs.profile, stage)
}
