//! Package documents, authored mount discovery, and readers for cooked record bodies.

mod format;
mod inspection;
#[cfg(test)]
mod tests;
mod value;
mod writable;

pub use inspection::OpaqueDocument;
pub use writable::WritablePackage;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::Arc;

use mundus_vfs::{ResourceFingerprint, Vfs};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::IdLedger;
use crate::{
    Declaration, Lookup, Operation, Package, PackageId, RecordKey, RecordType, Registry, SchemaId,
    Snapshot, Winner,
};

pub const PACKAGE_KEY: &str = "records/package.json";
pub const PROFILE_KEY: &str = "records/profile.json";
pub const VERSION: u32 = 1;
pub const CATALOG_KEY: &str = format::CATALOG_KEY;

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

    fn layer(self, registry: &Registry, stamp: ResourceFingerprint) -> Result<Layer, StorageError> {
        if self.version != VERSION {
            return Err(invalid(format!(
                "{} uses records document version {}, expected {VERSION}",
                self.id, self.version
            )));
        }
        let mut rows = Vec::with_capacity(self.records.len());
        let mut declarations = Vec::with_capacity(self.records.len());
        let mut operations = self.records;
        operations.sort_by(|a, b| a.key.cmp(&b.key));
        let source: Arc<str> = PACKAGE_KEY.into();
        for mut operation in operations {
            let at = || format!("{} {source} for {}", self.id, operation.key);
            let (schema, _) = registry
                .require(operation.schema.as_str(), operation.version)
                .map_err(|error| invalid(format!("{}: {error}", at())))?;
            let mut references = match (operation.op, &mut operation.value) {
                (Operation::Put, Some(value)) => {
                    value.sort_all_objects();
                    registry
                        .references(operation.schema.as_str(), operation.version, value)
                        .map_err(|error| invalid(format!("{}: {error}", at())))?
                }
                (Operation::Remove, None) => Vec::new(),
                _ => return Err(invalid(format!("{}: invalid operation payload", at()))),
            };
            for reference in &mut references {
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
            rows.push(operation.value.map(LooseBody::from_value).transpose()?);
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
            bodies: Bodies::Loose(rows),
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
        for key in [PROFILE_KEY, PACKAGE_KEY, CATALOG_KEY] {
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
    bodies: Bodies,
    stamp: ResourceFingerprint,
}

enum Bodies {
    Loose(Vec<Option<LooseBody>>),
    Packed(format::PackedBodies),
}

struct LooseBody {
    value: Value,
    fingerprint: ResourceFingerprint,
}

impl LooseBody {
    fn from_value(value: Value) -> Result<Self, StorageError> {
        let fingerprint = body_fingerprint(&value)?;
        Ok(Self { value, fingerprint })
    }
}

fn body_fingerprint(canonical_value: &Value) -> Result<ResourceFingerprint, StorageError> {
    let bytes =
        serde_json::to_vec(canonical_value).map_err(|e| StorageError::json("record body", e))?;
    Ok(ResourceFingerprint::from_bytes(&bytes))
}

impl Layer {
    fn read_at(&self, row: usize, registry: &Registry) -> Result<(Value, u64), StorageError> {
        match &self.bodies {
            Bodies::Loose(rows) => rows
                .get(row)
                .and_then(Option::as_ref)
                .map(|body| (body.value.clone(), 0))
                .ok_or_else(|| invalid("missing loose record body")),
            Bodies::Packed(source) => source.read(row, &self.package.records[row], registry),
        }
    }
}

#[derive(Default)]
struct Inputs {
    profile: Profile,
    layers: Vec<Arc<Layer>>,
    catalog_bytes: u64,
    opaque: Vec<OpaqueDocument>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum OpenMode {
    Strict,
    Editor,
}

impl Inputs {
    fn load(vfs: &Vfs, registry: &Registry) -> Result<Self, StorageError> {
        Self::load_with_mode(vfs, registry, OpenMode::Strict)
    }

    fn load_with_mode(
        vfs: &Vfs,
        registry: &Registry,
        mode: OpenMode,
    ) -> Result<Self, StorageError> {
        let mut result = Self::default();
        for (index, vfs) in vfs.authored_layers().enumerate() {
            result
                .discover(vfs, registry, mode, index + 1)
                .map_err(|error| invalid(format!("records mount {}: {error}", index + 1)))?;
        }
        Ok(result)
    }

    fn discover(
        &mut self,
        vfs: Vfs,
        registry: &Registry,
        mode: OpenMode,
        mount: usize,
    ) -> Result<(), StorageError> {
        if let Some(bytes) = optional_resource(&vfs, PROFILE_KEY)? {
            self.catalog_bytes += bytes.len() as u64;
            let profile = decode_json(PROFILE_KEY, &bytes)?;
            self.profile.merge(profile)?;
        }
        let authored = optional_resource(&vfs, PACKAGE_KEY)?;
        let packed = optional_resource(&vfs, format::CATALOG_KEY)?;
        match (authored, packed) {
            (Some(_), Some(_)) => Err(invalid(
                "a mount has both an authored records document and a cooked catalog",
            )),
            (Some(bytes), None) => {
                self.catalog_bytes += bytes.len() as u64;
                let mut doc = decode_doc(&bytes)?;
                if mode == OpenMode::Editor && !vfs.is_packed_snapshot() {
                    self.opaque
                        .extend(inspection::separate(&mut doc, mount, registry)?);
                }
                self.layers.push(Arc::new(
                    doc.layer(registry, ResourceFingerprint::from_bytes(&bytes))?,
                ));
                Ok(())
            }
            (None, Some(bytes)) => {
                self.catalog_bytes += bytes.len() as u64;
                self.layers.extend(
                    format::load(vfs, &bytes, registry)?
                        .into_iter()
                        .map(Arc::new),
                );
                Ok(())
            }
            (None, None) => Ok(()),
        }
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

fn decode_doc(bytes: &[u8]) -> Result<PackageDocument, StorageError> {
    decode_json(PACKAGE_KEY, bytes)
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

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReadBound {
    pub body_bytes: u64,
    pub payload_bytes: u64,
    pub working_memory: u64,
}

/// Logical size of record-store entries. Excludes allocator overhead and VFS
/// verification blocks. Package names are counted once per active package.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LayoutStats {
    pub package_names: usize,
    pub package_name_bytes: usize,
    pub records: usize,
    pub body_bytes: u64,
}

#[derive(Clone)]
pub struct RecordStore {
    layers: Arc<[Arc<Layer>]>,
    snapshot: Arc<Snapshot>,
    by_provider: Arc<BTreeMap<PackageId, usize>>,
    profile: Arc<Profile>,
    stamp: [u8; 32],
    catalog_bytes: u64,
    writable: Option<usize>,
    opaque: Arc<[OpaqueDocument]>,
}

impl RecordStore {
    pub fn open(vfs: &Vfs, registry: &Registry) -> Result<Option<Self>, StorageError> {
        Self::open_with_writable(vfs, None, registry)
    }

    pub fn open_with_writable(
        vfs: &Vfs,
        writable: Option<&PackageDocument>,
        registry: &Registry,
    ) -> Result<Option<Self>, StorageError> {
        Self::open_with_mode(vfs, writable, registry, OpenMode::Strict)
    }

    /// Open an independent editable view of a loose authoring profile with
    /// unavailable records represented as read-only diagnostics.
    pub fn open_for_editing(vfs: &Vfs, registry: &Registry) -> Result<Option<Self>, StorageError> {
        Self::open_with_mode(vfs, None, registry, OpenMode::Editor)
    }

    fn open_with_mode(
        vfs: &Vfs,
        writable: Option<&PackageDocument>,
        registry: &Registry,
        mode: OpenMode,
    ) -> Result<Option<Self>, StorageError> {
        let mut inputs = Inputs::load_with_mode(vfs, registry, mode)?;
        inputs.check_profile()?;
        let edit_index = writable.map(|_| inputs.layers.len());
        if let Some(doc) = writable {
            inputs.layers.push(writable_layer(doc, registry)?);
        }
        if inputs.layers.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self::resolve(inputs, registry, edit_index)?))
    }

    fn resolve(
        inputs: Inputs,
        registry: &Registry,
        writable: Option<usize>,
    ) -> Result<Self, StorageError> {
        inspection::check_separation(&inputs.opaque, inputs.layers.iter().map(Arc::as_ref))?;
        let snapshot =
            Snapshot::resolve(inputs.layers.iter().map(|layer| &layer.package), registry)?;
        let by_provider = inputs
            .layers
            .iter()
            .enumerate()
            .map(|(i, layer)| (layer.package.id.clone(), i))
            .collect();
        let mut stamp = blake3::Hasher::new_derive_key("mundus.records/snapshot-source/v1");
        stamp.update(&registry.fingerprint());
        stamp.update(
            &serde_json::to_vec(&inputs.profile).map_err(|e| StorageError::json(PROFILE_KEY, e))?,
        );
        for layer in &inputs.layers {
            stamp.update(&layer.stamp.len.to_le_bytes());
            stamp.update(&layer.stamp.digest);
        }
        Ok(Self {
            layers: inputs.layers.into(),
            snapshot: Arc::new(snapshot),
            by_provider: Arc::new(by_provider),
            profile: Arc::new(inputs.profile),
            stamp: *stamp.finalize().as_bytes(),
            catalog_bytes: inputs.catalog_bytes,
            writable,
            opaque: inputs.opaque.into(),
        })
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    pub fn opaque_documents(&self) -> &[OpaqueDocument] {
        &self.opaque
    }

    fn check_unavailable_key(&self, key: &RecordKey) -> Result<(), StorageError> {
        if let Some(record) = self.opaque.iter().find(|row| row.key == *key) {
            return Err(invalid(format!("record unavailable: {record}")));
        }
        Ok(())
    }

    pub fn stamp(&self) -> [u8; 32] {
        self.stamp
    }

    /// Verified serialized metadata bytes opened for the profile. For loose packages
    /// this includes their inline authored bodies. Allocator memory is measured separately.
    pub fn catalog_bytes(&self) -> u64 {
        self.catalog_bytes
    }

    pub fn layout_stats(&self) -> LayoutStats {
        LayoutStats {
            package_names: self.layers.len(),
            package_name_bytes: self
                .layers
                .iter()
                .map(|layer| layer.package.id.as_str().len())
                .sum(),
            records: self
                .layers
                .iter()
                .map(|layer| layer.package.records.len())
                .sum(),
            body_bytes: self
                .layers
                .iter()
                .map(|layer| layer.bodies_body_len())
                .sum(),
        }
    }

    pub fn package_release(&self, id: &PackageId) -> Option<u32> {
        Some(self.layers[*self.by_provider.get(id)?].package.release)
    }

    pub fn with_writable(
        &self,
        document: &PackageDocument,
        registry: &Registry,
    ) -> Result<Self, StorageError> {
        let mut layers = self.layers.to_vec();
        let layer = writable_layer(document, registry)?;
        let slot = if let Some(index) = self.writable {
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
            opaque: self.opaque.to_vec(),
        };
        Self::resolve(inputs, registry, Some(slot))
    }

    /// Resolve and verify one body. Use the snapshot outcome to distinguish tombstones from absence.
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
            Lookup::Removed(_) => Ok(None),
            Lookup::Missing => {
                self.check_unavailable_key(key)?;
                Ok(None)
            }
        }
    }

    pub fn read_bound(&self, key: &RecordKey) -> Option<ReadBound> {
        let Lookup::Found(winner) = self.snapshot.outcome(key) else {
            return None;
        };
        let (layer, row) = self.locate(winner).ok()?;
        match &layer.bodies {
            Bodies::Packed(source) => source.bound(row),
            Bodies::Loose(bodies) => {
                let body_bytes = bodies.get(row)?.as_ref()?.fingerprint.len;
                Some(ReadBound {
                    body_bytes,
                    payload_bytes: 0,
                    working_memory: body_bytes.checked_mul(96)?,
                })
            }
        }
    }

    pub fn read_typed<T: RecordType + DeserializeOwned>(
        &self,
        key: &RecordKey,
        registry: &Registry,
    ) -> Result<Option<T>, StorageError> {
        let Lookup::Found(winner) = self.snapshot.outcome(key) else {
            self.check_unavailable_key(key)?;
            return Ok(None);
        };
        if winner.schema.as_str() != T::SCHEMA {
            return Err(invalid(format!(
                "{key} has schema {}, expected {}",
                winner.schema,
                T::SCHEMA
            )));
        }
        let body = self.read_winner(winner, registry)?;
        serde_json::from_value(body)
            .map(Some)
            .map_err(|e| StorageError::json(key.to_string(), e))
    }

    pub fn read_winner(&self, winner: &Winner, registry: &Registry) -> Result<Value, StorageError> {
        Ok(self.read_winner_measured(winner, registry)?.0)
    }

    fn read_winner_measured(
        &self,
        winner: &Winner,
        registry: &Registry,
    ) -> Result<(Value, ReadMetrics), StorageError> {
        let (layer, row) = self.locate(winner)?;
        let provider = &layer.package.id;
        let (body, payload_bytes_read) = layer
            .read_at(row, registry)
            .map_err(|error| invalid(format!("{provider} {}: {error}", winner.source)))?;
        self.snapshot.validate_body(winner, &body, registry)?;
        let body_bytes = layer.row_len(row);
        Ok((
            body,
            ReadMetrics {
                body_bytes,
                payload_bytes_read,
            },
        ))
    }

    /// Identity of the canonical typed body, independent of the packed address
    /// tables and the current author/provider. Point reads verify the receipt.
    pub fn body_fingerprint(&self, winner: &Winner) -> Result<ResourceFingerprint, StorageError> {
        let (layer, row) = self.locate(winner)?;
        layer
            .semantic_fingerprint(row)
            .ok_or_else(|| invalid("record body fingerprint is missing"))
    }

    /// Check that the selected packed extent still contains its declared
    /// bytes before using a previously prepared consumer product.
    pub fn verify_winner(&self, winner: &Winner) -> Result<(), StorageError> {
        let (layer, row) = self.locate(winner)?;
        match &layer.bodies {
            Bodies::Packed(source) => source.verify(row).map_err(|error| {
                invalid(format!(
                    "{} {} for {}: {error}",
                    layer.package.id, winner.source, layer.package.records[row].key
                ))
            }),
            Bodies::Loose(_) => Ok(()),
        }
    }

    fn locate(&self, winner: &Winner) -> Result<(&Layer, usize), StorageError> {
        let key = self
            .snapshot
            .key(winner.key)
            .ok_or_else(|| invalid("record key outside snapshot"))?;
        if !matches!(self.snapshot.outcome(&key), Lookup::Found(active) if std::ptr::eq(active, winner))
        {
            return Err(invalid(format!(
                "{key} winner belongs to a different snapshot"
            )));
        }
        let provider = self
            .snapshot
            .package(winner.provider)
            .ok_or_else(|| invalid("record provider outside snapshot"))?;
        let index = self
            .by_provider
            .get(provider)
            .ok_or_else(|| invalid("record provider is absent"))?;
        let layer = &self.layers[*index];
        let row = layer
            .package
            .records
            .binary_search_by(|row| row.key.cmp(&key))
            .map_err(|_| invalid(format!("record {key} has no body locator in {provider}")))?;
        Ok((layer, row))
    }

    pub fn stage(&self, registry: &Registry, stage: &Path) -> Result<(), StorageError> {
        if let Some(record) = self.opaque.first() {
            return Err(invalid(format!(
                "cannot stage an incomplete editor preview: {record}"
            )));
        }
        format::stage(&self.layers, &self.profile, registry, stage)
    }
}

impl Layer {
    fn row_len(&self, idx: usize) -> u64 {
        match &self.bodies {
            Bodies::Loose(rows) => rows[idx].as_ref().map_or(0, |row| row.fingerprint.len),
            Bodies::Packed(bodies) => bodies.body_len(idx),
        }
    }

    fn bodies_body_len(&self) -> u64 {
        (0..self.package.records.len())
            .map(|idx| self.row_len(idx))
            .sum()
    }

    fn semantic_fingerprint(&self, idx: usize) -> Option<ResourceFingerprint> {
        match &self.bodies {
            Bodies::Loose(rows) => rows.get(idx)?.as_ref().map(|row| row.fingerprint),
            Bodies::Packed(rows) => rows.body_fingerprint(idx),
        }
    }
}

fn writable_layer(doc: &PackageDocument, registry: &Registry) -> Result<Arc<Layer>, StorageError> {
    let bytes = serde_json::to_vec(doc).map_err(|e| StorageError::json(PACKAGE_KEY, e))?;
    Ok(Arc::new(doc.clone().layer(
        registry,
        ResourceFingerprint::from_bytes(&bytes),
    )?))
}

/// Cook a separately distributed overlay. References to its requirements are
/// verified once the overlay is mounted with its dependencies in a host profile.
pub fn stage_overlay(vfs: &Vfs, registry: &Registry, stage: &Path) -> Result<(), StorageError> {
    stage_overlay_inputs(Inputs::load(vfs, registry)?, registry, stage)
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
    let package = decode_doc(&bytes)?.layer(registry, ResourceFingerprint::from_bytes(&bytes))?;
    stage_overlay_inputs(
        Inputs {
            layers: vec![Arc::new(package)],
            ..Default::default()
        },
        registry,
        stage,
    )
}

fn stage_overlay_inputs(
    inputs: Inputs,
    registry: &Registry,
    stage: &Path,
) -> Result<(), StorageError> {
    if inputs.layers.is_empty() {
        return Err(invalid("no records package found in overlay source"));
    }
    let mut ids = BTreeSet::new();
    for layer in &inputs.layers {
        if !ids.insert(&layer.package.id) {
            return Err(invalid(format!("duplicate PackageId {}", layer.package.id)));
        }
    }
    format::stage(&inputs.layers, &inputs.profile, registry, stage)
}
