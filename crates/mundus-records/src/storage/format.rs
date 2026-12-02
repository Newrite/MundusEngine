use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

use mundus_vfs::{ResourceFingerprint, Vfs};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Declaration, DeclaredReference, FieldKind, IdLedger, LocalId, Operation, Package, PackageId,
    RecordKey, Registry, SchemaId,
};

use super::{
    Bodies, Layer, PACKAGE_KEY, PROFILE_KEY, Profile, ReadBound, StorageError, VERSION, invalid,
    value,
};

pub(super) const CATALOG_KEY: &str = "records/packed/catalog.json";

fn blob_key(index: usize) -> String {
    format!("records/packed/{index:08x}.bin")
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct WireKey(u32, u64);

fn key_from_wire(key: WireKey, names: &[PackageId]) -> Result<RecordKey, StorageError> {
    let owner = names
        .get(key.0 as usize)
        .ok_or_else(|| invalid("invalid record package slot"))?;
    let local = LocalId::new(key.1).ok_or_else(|| invalid("packed record local ID is zero"))?;
    Ok(RecordKey::new(owner.clone(), local))
}

fn key_to_wire(
    key: &RecordKey,
    names: &BTreeMap<&PackageId, u32>,
) -> Result<WireKey, StorageError> {
    let slot = names
        .get(key.origin())
        .ok_or_else(|| invalid(format!("no package slot for {key}")))?;
    Ok(WireKey(*slot, key.local().get()))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    version: u32,
    names: Vec<PackageId>,
    schemas: Vec<(SchemaId, [u8; 32])>,
    packages: Vec<PackageEntry>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PackageEntry {
    id: u32,
    release: u32,
    requires: Vec<(u32, u32)>,
    before: Vec<u32>,
    after: Vec<u32>,
    ledger: IdLedger,
    blob_len: u64,
    blob_digest: [u8; 32],
    records: Vec<ArchiveRecord>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ArchiveRecord {
    key: WireKey,
    schema: u32,
    version: u32,
    editor_id: Option<String>,
    op: Operation,
    refs: Vec<(u16, WireKey)>,
    body: Option<Locator>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Locator {
    offset: u64,
    len: u64,
    digest: [u8; 32],
    decoded_len: u64,
    decoded_digest: [u8; 32],
}

struct AddressTable {
    vfs: Vfs,
    names: Vec<PackageId>,
}

pub(super) struct PackedBodies {
    table: Arc<AddressTable>,
    key: String,
    len: u64,
    locators: Vec<Option<Locator>>,
}

impl PackedBodies {
    pub(super) fn bound(&self, row: usize) -> Option<ReadBound> {
        let locator = self.locators.get(row).copied().flatten()?;
        let range = locator.offset..locator.offset.checked_add(locator.len)?;
        let payload_bytes = Vfs::range_read_bound(range.clone(), self.len)?;
        let buffers = Vfs::range_read_memory_bound(range, self.len)?;
        // JSON tokens are expanded to owned values only for this one body.
        // Count conservatively for tree nodes, string capacity and typed conversion.
        let working_memory = locator
            .len
            .max(locator.decoded_len)
            .checked_mul(96)?
            .checked_add(buffers.output_bytes)?
            .checked_add(buffers.verification_scratch_bytes)?;
        Some(ReadBound {
            body_bytes: locator.len,
            payload_bytes,
            working_memory,
        })
    }

    pub(super) fn body_len(&self, row: usize) -> u64 {
        self.locators[row].map_or(0, |loc| loc.len)
    }

    pub(super) fn body_fingerprint(&self, row: usize) -> Option<ResourceFingerprint> {
        let locator = self.locators.get(row).copied().flatten()?;
        Some(ResourceFingerprint {
            len: locator.decoded_len,
            digest: locator.decoded_digest,
        })
    }

    pub(super) fn read(
        &self,
        row: usize,
        declaration: &Declaration,
        registry: &Registry,
    ) -> Result<(Value, u64), StorageError> {
        let (found, locator) = self.verified_bytes(row)?;
        let mut body = value::strict(&found.bytes).map_err(|e| StorageError::json(&self.key, e))?;
        let mut reference_budget = locator.decoded_len;
        rewrite_references(declaration, &mut body, registry, |value| {
            let wire = serde_json::from_value(std::mem::take(value))
                .map_err(|e| StorageError::json(&self.key, e))?;
            let key = key_from_wire(wire, &self.table.names)?;
            let hex_digits = (u64::BITS - key.local().get().leading_zeros()).div_ceil(4);
            let key_len = key.origin().as_str().len() as u64 + u64::from(hex_digits) + 3;
            reference_budget = reference_budget.checked_sub(key_len).ok_or_else(|| {
                invalid("packed record reference data exceeds its decoded extent")
            })?;
            *value = serde_json::to_value(key).map_err(|e| StorageError::json(&self.key, e))?;
            Ok(())
        })?;
        body.sort_all_objects();
        let decoded = super::body_fingerprint(&body)?;
        if decoded.len != locator.decoded_len || decoded.digest != locator.decoded_digest {
            return Err(invalid(format!(
                "packed record {} semantic digest mismatch",
                declaration.key
            )));
        }
        Ok((body, found.payload_bytes_read))
    }

    pub(super) fn verify(&self, row: usize) -> Result<(), StorageError> {
        self.verified_bytes(row).map(|_| ())
    }

    fn verified_bytes(&self, row: usize) -> Result<(mundus_vfs::RangeRead, Locator), StorageError> {
        let locator = self.locators[row].ok_or_else(|| invalid("unavailable packed body"))?;
        let range = locator.offset..locator.offset + locator.len;
        let found = self
            .table
            .vfs
            .read_range_exact_measured(&self.key, range, self.len)
            .map_err(|error| StorageError::io(&self.key, error))?;
        let fingerprint = ResourceFingerprint::from_bytes(&found.bytes);
        if fingerprint.digest != locator.digest {
            return Err(invalid(format!(
                "{} body digest mismatch at byte {}",
                self.key, locator.offset
            )));
        }
        Ok((found, locator))
    }
}

pub(super) fn load(
    vfs: Vfs,
    bytes: &[u8],
    registry: &Registry,
) -> Result<Vec<Layer>, StorageError> {
    let archive: Archive = super::decode_json(CATALOG_KEY, bytes)?;
    if archive.version != VERSION {
        return Err(invalid(format!(
            "packed records version {} is unsupported, expected {VERSION}",
            archive.version
        )));
    }
    if archive.names.windows(2).any(|pair| pair[0] >= pair[1])
        || archive
            .schemas
            .windows(2)
            .any(|pair| pair[0].0 >= pair[1].0)
    {
        return Err(invalid("noncanonical packed records name or schema table"));
    }
    if archive.packages.is_empty() {
        return Err(invalid("packed records catalog contains no packages"));
    }
    let table = Arc::new(AddressTable {
        vfs,
        names: archive.names,
    });
    let catalog_fingerprint = ResourceFingerprint::from_bytes(bytes);
    let schemas = &archive.schemas;
    for (schema, expected) in schemas {
        let current = registry
            .get(schema.as_str())
            .map(crate::Schema::fingerprint)
            .ok_or_else(|| {
                invalid(format!(
                    "packed records require unavailable schema {schema}"
                ))
            })?;
        if *expected != current {
            return Err(invalid(format!(
                "packed records have incompatible descriptor for {schema}"
            )));
        }
    }

    let mut ids = BTreeSet::new();
    let mut result = Vec::with_capacity(archive.packages.len());
    let source: Arc<str> = PACKAGE_KEY.into();
    for (index, entry) in archive.packages.into_iter().enumerate() {
        let id = name(&table, entry.id)?;
        if !ids.insert(id.clone()) {
            return Err(invalid(format!(
                "packed records contain duplicate PackageId {id}"
            )));
        }
        let mut requires = BTreeMap::new();
        for (required, release) in entry.requires {
            if requires.insert(name(&table, required)?, release).is_some() {
                return Err(invalid(format!(
                    "{id} has a repeated required package slot"
                )));
            }
        }
        let before = entry
            .before
            .into_iter()
            .map(|slot| name(&table, slot))
            .collect::<Result<_, _>>()?;
        let after = entry
            .after
            .into_iter()
            .map(|slot| name(&table, slot))
            .collect::<Result<_, _>>()?;
        let mut records = Vec::with_capacity(entry.records.len());
        let mut locators = Vec::with_capacity(entry.records.len());
        let mut end = 0u64;
        for row in entry.records {
            let key = key_from_wire(row.key, &table.names)?;
            let (schema, _) = schemas
                .get(row.schema as usize)
                .ok_or_else(|| invalid("invalid packed record schema slot"))?;
            match (row.op, row.body) {
                (Operation::Put, Some(loc))
                    if loc.offset == end && loc.len > 0 && loc.decoded_len > 0 =>
                {
                    end = end
                        .checked_add(loc.len)
                        .filter(|end| *end <= entry.blob_len)
                        .ok_or_else(|| {
                            invalid(format!("{id} {key} has a body extent outside the blob"))
                        })?;
                }
                (Operation::Remove, None) if row.refs.is_empty() => {}
                _ => {
                    return Err(invalid(format!(
                        "{id} {key} has invalid packed operation metadata"
                    )));
                }
            }
            let references = row
                .refs
                .into_iter()
                .map(|(field, target)| {
                    Ok(DeclaredReference {
                        field,
                        target: key_from_wire(target, &table.names)?,
                    })
                })
                .collect::<Result<_, StorageError>>()?;
            records.push(Declaration {
                source: Arc::clone(&source),
                key,
                schema: schema.clone(),
                version: row.version,
                editor_id: row.editor_id,
                op: row.op,
                references,
            });
            locators.push(row.body);
        }
        if end != entry.blob_len {
            return Err(invalid(format!(
                "{id} has a record blob with uncovered bytes"
            )));
        }
        let package = Package {
            id,
            release: entry.release,
            requires,
            before,
            after,
            ledger: entry.ledger,
            records,
        };
        super::validate_isolated(&package)?;

        let key = blob_key(index);
        if table.vfs.is_packed_snapshot() {
            let fingerprint = table
                .vfs
                .resource_fingerprint(&key, 0)
                .map_err(|e| StorageError::io(&key, e))?
                .fingerprint;
            if fingerprint.len != end || fingerprint.digest != entry.blob_digest {
                return Err(invalid(format!(
                    "{key} fingerprint differs from its packed records catalog"
                )));
            }
        } else if table
            .vfs
            .resource_len(&key)
            .map_err(|e| StorageError::io(&key, e))?
            != end
        {
            return Err(invalid(format!(
                "{key} length differs from its packed records catalog"
            )));
        }
        let mut stamp = blake3::Hasher::new_derive_key("mundus.records/packed-layer/v1");
        stamp.update(&catalog_fingerprint.digest);
        stamp.update(&(index as u64).to_le_bytes());
        stamp.update(&entry.blob_digest);
        result.push(Layer {
            package,
            bodies: Bodies::Packed(PackedBodies {
                table: Arc::clone(&table),
                key,
                len: end,
                locators,
            }),
            stamp: ResourceFingerprint {
                len: end,
                digest: *stamp.finalize().as_bytes(),
            },
        });
    }
    Ok(result)
}

fn name(table: &AddressTable, slot: u32) -> Result<PackageId, StorageError> {
    table
        .names
        .get(slot as usize)
        .cloned()
        .ok_or_else(|| invalid("invalid packed package slot"))
}

fn slots<T: Ord>(items: &[T]) -> Result<BTreeMap<&T, u32>, StorageError> {
    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let slot = u32::try_from(index)
                .map_err(|_| invalid("packed records table exceeds u32 slot range"))?;
            Ok((item, slot))
        })
        .collect()
}

fn names(layers: &[Arc<Layer>]) -> Vec<PackageId> {
    let mut names = BTreeSet::new();
    for layer in layers {
        let package = &layer.package;
        names.insert(package.id.clone());
        names.extend(package.requires.keys().cloned());
        names.extend(package.before.iter().cloned());
        names.extend(package.after.iter().cloned());
        for record in &package.records {
            names.insert(record.key.origin().clone());
            names.extend(
                record
                    .references
                    .iter()
                    .map(|entry| entry.target.origin().clone()),
            );
        }
    }
    names.into_iter().collect()
}

pub(super) fn stage(
    layers: &[Arc<Layer>],
    profile: &Profile,
    registry: &Registry,
    stage: &Path,
) -> Result<(), StorageError> {
    let names = names(layers);
    let schemas: Vec<_> = layers
        .iter()
        .flat_map(|layer| &layer.package.records)
        .map(|record| record.schema.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let name_slots = slots(&names)?;
    let schema_slots = slots(&schemas)?;
    let mut packages = Vec::with_capacity(layers.len());
    for (index, layer) in layers.iter().enumerate() {
        packages.push(stage_package(
            layer,
            index,
            stage,
            registry,
            &name_slots,
            &schema_slots,
        )?);
    }
    let schemas = schemas
        .into_iter()
        .map(|schema| {
            let fingerprint = registry
                .get(schema.as_str())
                .map(crate::Schema::fingerprint)
                .ok_or_else(|| invalid(format!("cannot stage unknown schema {schema}")))?;
            Ok((schema, fingerprint))
        })
        .collect::<Result<_, StorageError>>()?;
    let archive = Archive {
        version: VERSION,
        names,
        schemas,
        packages,
    };
    write_json(stage, CATALOG_KEY, &archive)?;
    if profile.version != 0 {
        write_json(stage, PROFILE_KEY, profile)?;
    }
    Ok(())
}

fn stage_package(
    layer: &Layer,
    index: usize,
    stage: &Path,
    registry: &Registry,
    names: &BTreeMap<&PackageId, u32>,
    schemas: &BTreeMap<&SchemaId, u32>,
) -> Result<PackageEntry, StorageError> {
    let package = &layer.package;
    let key = blob_key(index);
    let mut file = stage_writer(stage, &key)?;
    let mut offset = 0u64;
    let mut blob_hash = blake3::Hasher::new();
    let mut records = Vec::with_capacity(package.records.len());
    for (row, declaration) in package.records.iter().enumerate() {
        let body = if declaration.op == Operation::Put {
            let (mut value, _) = layer.read_at(row, registry)?;
            let references =
                registry.references(declaration.schema.as_str(), declaration.version, &value)?;
            if references != declaration.references {
                return Err(invalid(format!(
                    "{}:{} record body edges differ from its declaration",
                    package.id, declaration.key
                )));
            }
            rewrite_references(declaration, &mut value, registry, |value| {
                let authored: RecordKey = serde_json::from_value(std::mem::take(value))
                    .map_err(|e| StorageError::json(&key, e))?;
                let compact = key_to_wire(&authored, names)?;
                *value = serde_json::to_value(compact).map_err(|e| StorageError::json(&key, e))?;
                Ok(())
            })?;
            let bytes = serde_json::to_vec(&value).map_err(|e| StorageError::json(&key, e))?;
            file.write_all(&bytes)
                .map_err(|e| StorageError::io(&key, e))?;
            blob_hash.update(&bytes);
            let ResourceFingerprint { len, digest } = ResourceFingerprint::from_bytes(&bytes);
            let proof = layer
                .semantic_fingerprint(row)
                .ok_or_else(|| invalid("missing semantic digest"))?;
            let locator = Locator {
                offset,
                len,
                digest,
                decoded_len: proof.len,
                decoded_digest: proof.digest,
            };
            offset = offset
                .checked_add(len)
                .ok_or_else(|| invalid("packed records blob length overflow"))?;
            Some(locator)
        } else {
            None
        };
        let refs = declaration
            .references
            .iter()
            .map(|entry| Ok((entry.field, key_to_wire(&entry.target, names)?)))
            .collect::<Result<_, StorageError>>()?;
        records.push(ArchiveRecord {
            key: key_to_wire(&declaration.key, names)?,
            schema: schemas[&declaration.schema],
            version: declaration.version,
            editor_id: declaration.editor_id.clone(),
            op: declaration.op,
            refs,
            body,
        });
    }
    file.flush().map_err(|e| StorageError::io(&key, e))?;
    Ok(PackageEntry {
        id: names[&package.id],
        release: package.release,
        requires: package
            .requires
            .iter()
            .map(|(id, release)| (names[id], *release))
            .collect(),
        before: package.before.iter().map(|id| names[id]).collect(),
        after: package.after.iter().map(|id| names[id]).collect(),
        ledger: package.ledger.clone(),
        blob_len: offset,
        blob_digest: *blob_hash.finalize().as_bytes(),
        records,
    })
}

fn rewrite_references(
    declaration: &Declaration,
    value: &mut Value,
    registry: &Registry,
    mut rewrite: impl FnMut(&mut Value) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let schema = registry
        .get(declaration.schema.as_str())
        .ok_or_else(|| invalid(format!("unavailable schema {}", declaration.schema)))?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| invalid("expected object record body"))?;
    for field in schema.fields {
        let Some(value) = object.get_mut(field.name) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        match field.kind {
            FieldKind::Reference(_) => rewrite(value)?,
            FieldKind::ReferenceList(_) => {
                let values = value
                    .as_array_mut()
                    .ok_or_else(|| invalid("expected list of record links"))?;
                for value in values {
                    rewrite(value)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn write_json(stage: &Path, key: &str, body: &impl Serialize) -> Result<(), StorageError> {
    let mut file = stage_writer(stage, key)?;
    serde_json::to_writer(&mut file, body).map_err(|e| StorageError::json(key, e))?;
    file.flush().map_err(|e| StorageError::io(key, e))?;
    Ok(())
}

fn stage_writer(stage: &Path, key: &str) -> Result<BufWriter<fs::File>, StorageError> {
    let path = stage.join(key);
    let parent = path
        .parent()
        .ok_or_else(|| invalid("packed records path has no parent"))?;
    fs::create_dir_all(parent).map_err(|e| StorageError::io(key, e))?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map(BufWriter::new)
        .map_err(|e| StorageError::io(key, e))
}
