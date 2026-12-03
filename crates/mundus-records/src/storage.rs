//! Package documents, authored mount discovery, and readers for cooked record bodies.

mod format;
#[cfg(test)]
mod tests;
mod value;
mod writable;

pub use writable::{
    WritablePackage, check_packed_publication_history, check_publication_history,
    publish_package_file,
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

use crate::IdLedger;
use crate::{
    Declaration, DeclaredReference, Lookup, Operation, Package, PackageId, PackedKey, RecordKey,
    RecordType, Registry, SchemaId, Snapshot, Winner, mrec,
};

pub const PACKAGE_KEY: &str = "records/package.json";
pub const AUTHORING_KEY: &str = "records/package.kdl";
pub const PROFILE_KEY: &str = "records/profile.json";
pub const VERSION: u32 = 1;
pub const CATALOG_KEY: &str = format::CATALOG_KEY;
pub const WRITABLE_KEY: &str = "Records.mrec";
const VFS_WRITABLE_KEY: &str = "records.mrec";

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

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageDocument {
    pub version: u32,
    pub id: PackageId,
    pub release: u32,
    #[serde(
        default,
        deserialize_with = "value::unique_requires",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub requires: BTreeMap<PackageId, u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<PackageId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<PackageId>,
    pub ledger: IdLedger,
    pub records: Vec<OperationDocument>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OperationDocument {
    pub key: RecordKey,
    pub schema: SchemaId,
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editor_id: Option<String>,
    pub op: Operation,
    #[serde(
        default,
        deserialize_with = "value::optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub value: Option<Value>,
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

    fn layer(
        self,
        registry: &Registry,
        stamp: ResourceFingerprint,
        source: Arc<str>,
        checked_references: Option<Vec<Vec<DeclaredReference>>>,
    ) -> Result<Layer, StorageError> {
        if self.version != VERSION {
            return Err(invalid(format!(
                "{} uses records document version {}, expected {VERSION}",
                self.id, self.version
            )));
        }
        let mut rows = Vec::with_capacity(self.records.len());
        let mut reference_paths = BTreeSet::new();
        let mut declarations = Vec::with_capacity(self.records.len());
        let mut operations = self.records;
        let mut checked_references = checked_references.map(Vec::into_iter);
        if checked_references.is_none() {
            operations.sort_by(|a, b| a.key.cmp(&b.key));
        }
        for mut operation in operations {
            let at = || format!("{} {source} for {}", self.id, operation.key);
            let (schema, _) = registry
                .require(operation.schema.as_str(), operation.version)
                .map_err(|error| invalid(format!("{}: {error}", at())))?;
            let mut references = match (operation.op, &mut operation.value) {
                (Operation::Put, Some(value)) => {
                    value.sort_all_objects();
                    if let Some(references) = checked_references.as_mut() {
                        references
                            .next()
                            .expect("decoded references accompany every operation")
                    } else {
                        registry
                            .normalize_body(operation.schema.as_str(), operation.version, value)
                            .map_err(|error| invalid(format!("{}: {error}", at())))?
                    }
                }
                (Operation::Remove, None) => checked_references
                    .as_mut()
                    .and_then(Iterator::next)
                    .unwrap_or_default(),
                _ => return Err(invalid(format!("{}: invalid operation payload", at()))),
            };
            for reference in &mut references {
                crate::identity::intern_name(&mut reference.path, &mut reference_paths);
                reference.target =
                    intern_origin(reference.target.clone(), &self.id, &self.requires)?;
            }
            declarations.push(Declaration {
                key: intern_origin(operation.key, &self.id, &self.requires)?,
                schema: schema.clone(),
                version: operation.version,
                editor_id: operation.editor_id,
                op: operation.op,
                source: Arc::clone(&source),
                references,
            });
            rows.push(operation.value.map(ResidentBody::from_value).map(Arc::new));
        }
        let package = Package {
            id: self.id,
            release: self.release,
            requires: self.requires,
            before: self.before,
            after: self.after,
            ledger: self.ledger,
            records: declarations,
        };
        validate_isolated(&package)?;
        Ok(Layer {
            package,
            bodies: rows,
            stamp,
        })
    }
}

fn intern_origin(
    key: RecordKey,
    owner: &PackageId,
    requirements: &BTreeMap<PackageId, u32>,
) -> Result<RecordKey, StorageError> {
    let origin = if key.origin() == owner {
        owner
    } else {
        requirements
            .get_key_value(key.origin())
            .map(|(id, _)| id)
            .ok_or_else(|| {
                invalid(format!(
                    "package {owner} target {key} requires a direct dependency on {}",
                    key.origin()
                ))
            })?
    };
    Ok(RecordKey::new(origin.clone(), key.local()))
}

fn validate_isolated(package: &Package) -> Result<(), StorageError> {
    if package.release == 0 {
        return Err(invalid(format!("{} release must be positive", package.id)));
    }
    package.ledger.validate()?;
    if package.requires.contains_key(&package.id)
        || package.requires.values().any(|release| *release == 0)
    {
        return Err(invalid(format!(
            "{} declares an invalid package requirement",
            package.id
        )));
    }
    for pair in package.records.windows(2) {
        if pair[0].key >= pair[1].key {
            return Err(invalid(format!(
                "{} has duplicate or unordered key {}",
                package.id, pair[1].key
            )));
        }
    }
    for row in &package.records {
        for origin in std::iter::once(row.key.origin()).chain(
            row.references
                .iter()
                .map(|reference| reference.target.origin()),
        ) {
            if origin != &package.id && !package.requires.contains_key(origin) {
                return Err(invalid(format!(
                    "{} {} for {} requires a direct dependency on {origin}",
                    package.id, row.source, row.key
                )));
            }
        }
        if row.key.origin() == &package.id && row.op == Operation::Put {
            package
                .ledger
                .validate_live(row.key.local())
                .map_err(|error| invalid(format!("{} {}: {error}", package.id, row.source)))?;
        }
    }
    Ok(())
}

/// Detect a records namespace without reading a catalog or any record bodies.
pub fn advertised(vfs: &Vfs) -> io::Result<bool> {
    for layer in vfs.authored_layers() {
        for key in [PROFILE_KEY, AUTHORING_KEY, CATALOG_KEY, VFS_WRITABLE_KEY] {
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
    bodies: Vec<Option<Arc<ResidentBody>>>,
    stamp: ResourceFingerprint,
}

struct ResidentBody {
    value: Value,
    fingerprint: ResourceFingerprint,
}

impl ResidentBody {
    fn from_value(value: Value) -> Self {
        let mut hash = blake3::Hasher::new_derive_key("mundus.records/resident-value/v1");
        let len = fingerprint_value(&mut hash, &value);
        Self {
            value,
            fingerprint: ResourceFingerprint {
                len,
                digest: *hash.finalize().as_bytes(),
            },
        }
    }
}

fn fingerprint_value(hash: &mut blake3::Hasher, value: &Value) -> u64 {
    fn text(hash: &mut blake3::Hasher, string: &str) -> u64 {
        let len = string.len() as u64;
        hash.update(&len.to_le_bytes());
        hash.update(string.as_bytes());
        8 + len
    }
    match value {
        Value::Null => {
            hash.update(&[0]);
            1
        }
        Value::Bool(value) => {
            hash.update(&[1, u8::from(*value)]);
            2
        }
        Value::Number(number) => {
            let (tag, bits) = if let Some(value) = number.as_u64() {
                (2, value.to_le_bytes())
            } else if let Some(value) = number.as_i64() {
                (3, value.to_le_bytes())
            } else {
                (
                    4,
                    number
                        .as_f64()
                        .expect("validated finite number")
                        .to_bits()
                        .to_le_bytes(),
                )
            };
            hash.update(&[tag]);
            hash.update(&bits);
            9
        }
        Value::String(value) => {
            hash.update(&[5]);
            1 + text(hash, value)
        }
        Value::Array(values) => {
            hash.update(&[6]);
            hash.update(&(values.len() as u64).to_le_bytes());
            9 + values
                .iter()
                .map(|value| fingerprint_value(hash, value))
                .sum::<u64>()
        }
        Value::Object(fields) => {
            hash.update(&[7]);
            hash.update(&(fields.len() as u64).to_le_bytes());
            9 + fields
                .iter()
                .map(|(key, value)| text(hash, key) + fingerprint_value(hash, value))
                .sum::<u64>()
        }
    }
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
    Packed(String, Vec<u8>),
    Authored(String, Vec<u8>),
    Legacy(usize, Vec<u8>),
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum OpenMode {
    Runtime,
    Editor,
    Cooker,
    LegacyImport,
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
                inputs.extend(
                    files
                        .into_iter()
                        .map(|(key, bytes)| Source::Packed(format!("mount {mount}/{key}"), bytes)),
                );
            } else if let Some(bytes) = writable {
                inputs.push(Source::Packed(
                    format!("mount {mount}/{VFS_WRITABLE_KEY}"),
                    bytes,
                ));
            } else if mode == OpenMode::LegacyImport {
                if let Some(bytes) = optional_resource(&vfs, PACKAGE_KEY)? {
                    inputs.push(Source::Legacy(mount, bytes));
                }
            } else if mode != OpenMode::Runtime
                && let Some(bytes) = optional_resource(&vfs, AUTHORING_KEY)?
            {
                inputs.push(Source::Authored(
                    format!("mount {mount}/{AUTHORING_KEY}"),
                    bytes,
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
                    Source::Packed(name, bytes) => {
                        let metadata = mrec::inspect(bytes)
                            .map_err(|error| invalid(format!("{name}: {error}")))?;
                        check(name, &metadata)?;
                        Ok(Some(metadata))
                    }
                    Source::Legacy(..) | Source::Authored(..) => Ok(None),
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let has_authoring = packed.iter().any(Option::is_none);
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
        let mut synthetic_core = false;
        let core: PackageId = "mundus.core".parse()?;
        let has_core = packed.iter().flatten().any(|metadata| metadata.id == core);
        for (input, packed) in sources.iter().zip(packed) {
            let (document, source, stamp, len, references) = match (input, packed) {
                (Source::Packed(name, bytes), Some(metadata)) => {
                    let (document, references) = metadata
                        .decode_with_references(&registry)
                        .map_err(|error| invalid(format!("{name}: {error}")))?;
                    (
                        document,
                        Arc::<str>::from(name.as_str()),
                        metadata.payload_fingerprint(),
                        bytes.len(),
                        Some(references),
                    )
                }
                (Source::Authored(name, bytes), None) => {
                    let document = decode_authoring(name, bytes)?;
                    // This adapter brings the schema-only Core package into the old
                    // World V8 cooker. The installed layout lists Core explicitly.
                    synthetic_core |= !has_core
                        && document.id.as_str() == "mundus.base"
                        && document.requires.contains_key(&core)
                        && registry.descriptors().any(|schema| schema.owner == core);
                    (
                        document,
                        Arc::<str>::from(name.as_str()),
                        ResourceFingerprint::from_bytes(bytes),
                        bytes.len(),
                        None,
                    )
                }
                (Source::Legacy(mount, bytes), None) => {
                    let document = parse_legacy_json(bytes)?;
                    synthetic_core |= !has_core
                        && document.id.as_str() == "mundus.base"
                        && document.requires.contains_key(&core)
                        && registry.descriptors().any(|schema| schema.owner == core);
                    (
                        document,
                        format!("mount {mount}/{PACKAGE_KEY}").into(),
                        ResourceFingerprint::from_bytes(bytes),
                        bytes.len(),
                        None,
                    )
                }
                _ => unreachable!("input metadata was constructed from the input variant"),
            };
            result.catalog_bytes += len as u64;
            result.layers.push(Arc::new(
                document.layer(&registry, stamp, source, references)?,
            ));
        }
        if synthetic_core {
            let doc = PackageDocument::empty(core);
            result.layers.insert(0, writable_layer(&doc, &registry)?);
        }
        result.registry = registry;
        Ok(result)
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

/// Convert the first slice's inline JSON source to the current authoring model.
/// This import keeps keys and the ledger, and supplies the Portal Lab Core
/// dependency after the native schemas moved into their own package.
pub fn parse_legacy_json(bytes: &[u8]) -> Result<PackageDocument, StorageError> {
    let mut document: PackageDocument = decode_json(PACKAGE_KEY, bytes)?;
    if document.version != VERSION || document.release == 0 {
        return Err(invalid(format!(
            "{} has unsupported legacy source version {} or zero release",
            document.id, document.version
        )));
    }
    document.ledger.validate()?;
    for row in &document.records {
        if !matches!(
            (row.op, &row.value),
            (Operation::Put, Some(Value::Object(_))) | (Operation::Remove, None)
        ) {
            return Err(invalid(format!(
                "{} has an invalid legacy operation payload",
                row.key
            )));
        }
    }
    if document.id.as_str() != "mundus.core"
        && document.records.iter().any(|row| {
            let schema = row.schema.as_str();
            schema.starts_with("mundus.native.") || schema == "mundus.game.weapon-definition"
        })
    {
        document.requires.entry("mundus.core".parse()?).or_insert(1);
    }
    Ok(document)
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
    bodies: Arc<[(PackedKey, Arc<ResidentBody>)]>,
    registry: Arc<Registry>,
    profile: Arc<Profile>,
    stamp: [u8; 32],
    catalog_bytes: u64,
    writable: Option<usize>,
    timings: OpenTimings,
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
        let start = Instant::now();
        let mut inputs = Inputs::decode_checked(
            sources
                .into_iter()
                .map(|(name, bytes)| Source::Packed(name, bytes))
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

    /// Open World V8 sources for cooking using KDL or packed packages.
    pub fn open_for_cooking(vfs: &Vfs, registry: &Registry) -> Result<Option<Self>, StorageError> {
        Self::open_with_mode(vfs, registry, OpenMode::Cooker)
    }

    /// Explicit conversion of the abandoned inline JSON authoring document.
    pub fn import_legacy_json(
        vfs: &Vfs,
        registry: &Registry,
    ) -> Result<Option<Self>, StorageError> {
        Self::open_with_mode(vfs, registry, OpenMode::LegacyImport)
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
        let inputs = Inputs::load_with_mode(vfs, registry, mode)?;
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
        let by_provider: BTreeMap<_, _> = inputs
            .layers
            .iter()
            .enumerate()
            .map(|(i, layer)| (layer.package.id.clone(), i))
            .collect();
        let mut bodies = Vec::with_capacity(snapshot.entries().len());
        for winner in snapshot
            .entries()
            .filter(|winner| winner.op == Operation::Put)
        {
            let provider = snapshot.package(winner.provider).expect("indexed provider");
            let layer = &inputs.layers[by_provider[provider]];
            let key = snapshot.key(winner.key).expect("indexed origin");
            let row = layer
                .package
                .records
                .binary_search_by(|row| row.key.cmp(&key))
                .expect("winner metadata came from this layer");
            let body = layer.bodies[row]
                .as_ref()
                .expect("validated Put has a body");
            bodies.push((winner.key, Arc::clone(body)));
        }
        let stamp = profile_stamp(&inputs.registry, &inputs.profile, &inputs.layers, None)?;
        let source_layers = (mode != OpenMode::Runtime).then(|| inputs.layers.into());
        Ok(Self {
            source_layers,
            snapshot,
            bodies: bodies.into(),
            registry: Arc::new(inputs.registry),
            profile: Arc::new(inputs.profile),
            stamp,
            catalog_bytes: inputs.catalog_bytes,
            writable,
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
        LayoutStats {
            package_names: self.snapshot.load_order().len(),
            package_name_bytes: self
                .snapshot
                .load_order()
                .iter()
                .filter_map(|&symbol| self.snapshot.package(symbol))
                .map(|id| id.as_str().len())
                .sum(),
            records: self.bodies.len(),
            body_bytes: self
                .bodies
                .iter()
                .map(|(_, body)| body.fingerprint.len)
                .sum(),
            schemas: self.registry.descriptors().count(),
            component_values: self
                .bodies
                .iter()
                .map(|(_, body)| {
                    body.value
                        .get(crate::COMPONENTS_FIELD)
                        .and_then(Value::as_object)
                        .map_or(0, serde_json::Map::len)
                })
                .sum(),
            record_references: self
                .snapshot
                .entries()
                .map(|winner| winner.references.len())
                .sum(),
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
        let mut layers = self
            .source_layers
            .as_ref()
            .ok_or_else(|| {
                invalid("open the profile for editing before applying a writable package")
            })?
            .to_vec();
        let layer = writable_layer(document, &self.registry)?;
        let previous = self
            .writable
            .or_else(|| layers.iter().position(|old| old.package.id == document.id));
        let slot = if let Some(index) = previous {
            if layer.package.id != layers[index].package.id {
                return Err(invalid(
                    "the writable records package changed its PackageId",
                ));
            }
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

    /// Read one accepted definition. Use the snapshot outcome to distinguish
    /// tombstones from absence.
    pub fn read(
        &self,
        key: &RecordKey,
        registry: &Registry,
    ) -> Result<Option<Value>, StorageError> {
        Ok(self.read_measured(key, registry)?.map(|(body, _)| body))
    }

    pub fn read_measured(
        &self,
        key: &RecordKey,
        registry: &Registry,
    ) -> Result<Option<(Value, ReadMetrics)>, StorageError> {
        match self.snapshot.outcome(key) {
            Lookup::Found(winner) => self.read_winner_measured(winner, registry).map(Some),
            Lookup::Removed(_) | Lookup::Missing => Ok(None),
        }
    }

    pub fn read_typed<T: RecordType + DeserializeOwned>(
        &self,
        key: &RecordKey,
        _registry: &Registry,
    ) -> Result<Option<T>, StorageError> {
        let Lookup::Found(winner) = self.snapshot.outcome(key) else {
            return Ok(None);
        };
        if winner.schema.as_str() != T::SCHEMA || winner.version != T::VERSION {
            return Err(invalid(format!(
                "{key} has schema {} v{}, expected {} v{}",
                winner.schema,
                winner.version,
                T::SCHEMA,
                T::VERSION
            )));
        }
        self.registry.require_binding::<T>()?;
        T::deserialize(self.body(winner)?)
            .map(Some)
            .map_err(|e| StorageError::json(key.to_string(), e))
    }

    pub fn read_winner(
        &self,
        winner: &Winner,
        _registry: &Registry,
    ) -> Result<Value, StorageError> {
        self.body(winner).cloned()
    }

    /// Immutable view valid while the accepted store is alive.
    pub fn body(&self, winner: &Winner) -> Result<&Value, StorageError> {
        Ok(&self.locate(winner)?.value)
    }

    /// Borrow an effective definition by its persistent key without I/O or parsing.
    pub fn value(&self, key: &RecordKey) -> Option<&Value> {
        let packed = self.snapshot.packed_key(key)?;
        self.resident_body(packed).map(|body| &body.value)
    }

    fn read_winner_measured(
        &self,
        winner: &Winner,
        _registry: &Registry,
    ) -> Result<(Value, ReadMetrics), StorageError> {
        let body = self.locate(winner)?;
        Ok((
            body.value.clone(),
            ReadMetrics {
                body_bytes: body.fingerprint.len,
                payload_bytes_read: 0,
            },
        ))
    }

    /// Identity of the canonical typed body, independent of the packed address
    /// tables and the current author/provider. Computed on admission of the snapshot.
    pub fn body_fingerprint(&self, winner: &Winner) -> Result<ResourceFingerprint, StorageError> {
        Ok(self.locate(winner)?.fingerprint)
    }

    fn locate(&self, winner: &Winner) -> Result<&ResidentBody, StorageError> {
        if !matches!(self.snapshot.outcome_packed(winner.key), Lookup::Found(active) if std::ptr::eq(active, winner))
        {
            return Err(invalid("winner belongs to a different snapshot"));
        }
        self.resident_body(winner.key)
            .ok_or_else(|| invalid("winner has no resident body"))
    }

    fn resident_body(&self, key: PackedKey) -> Option<&ResidentBody> {
        let index = self
            .bodies
            .binary_search_by_key(&key, |(packed, _)| *packed)
            .ok()?;
        Some(&self.bodies[index].1)
    }

    pub fn stage(&self, _registry: &Registry, stage: &Path) -> Result<(), StorageError> {
        let layers = self
            .source_layers
            .as_ref()
            .ok_or_else(|| invalid("open the source for cooking before staging"))?;
        format::stage(layers, &self.profile, &self.registry, stage)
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

fn writable_layer(doc: &PackageDocument, registry: &Registry) -> Result<Arc<Layer>, StorageError> {
    let bytes = serde_json::to_vec(doc).map_err(|e| StorageError::json(PACKAGE_KEY, e))?;
    Ok(Arc::new(doc.clone().layer(
        registry,
        ResourceFingerprint::from_bytes(&bytes),
        WRITABLE_KEY.into(),
        None,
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
        Source::Authored(document.to_owned(), bytes)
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
    format::stage(&inputs.layers, &inputs.profile, &inputs.registry, stage)
}
