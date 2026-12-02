use std::collections::{BTreeMap, BTreeSet};

use crate::{Operation, PackageId, RecordKey, Registry, SchemaId};

use super::{Layer, PACKAGE_KEY, PackageDocument, StorageError, VERSION, invalid};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpaqueDocument {
    pub package: PackageId,
    pub key: RecordKey,
    pub schema: SchemaId,
    pub version: u32,
    pub source: String,
    pub reason: String,
}

impl std::fmt::Display for OpaqueDocument {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            out,
            "{} at {} ({}, v{}): {}",
            self.key, self.source, self.schema, self.version, self.reason
        )
    }
}

/// Keep unsupported rows in their original read-only authoring source. The editable
/// snapshot may preview other records in the same source under a separate writer.
pub(super) fn separate(
    document: &mut PackageDocument,
    mount: usize,
    registry: &Registry,
) -> Result<Vec<OpaqueDocument>, StorageError> {
    let mut keys = BTreeSet::new();
    let mut unavailable = BTreeMap::new();
    for row in &document.records {
        if !keys.insert(&row.key) {
            return Err(invalid(format!(
                "{} has duplicate key {}",
                document.id, row.key
            )));
        }
        let Err(reason) = registry.require(row.schema.as_str(), row.version) else {
            continue;
        };
        if document.version != VERSION
            || row.version == 0
            || !matches!(
                (row.op, &row.value),
                (Operation::Put, Some(_)) | (Operation::Remove, None)
            )
        {
            return Err(invalid(format!("malformed opaque record {}", row.key)));
        }
        if row.key.origin() == &document.id {
            if row.op == Operation::Remove {
                return Err(invalid(format!("origin cannot tombstone {}", row.key)));
            }
            document.ledger.validate_live(row.key.local())?;
        } else if !document.requires.contains_key(row.key.origin()) {
            return Err(invalid(format!(
                "{} lacks a direct dependency for {}",
                document.id, row.key
            )));
        }
        unavailable.insert(row.key.clone(), reason.to_string());
    }
    if unavailable.is_empty() {
        return Ok(Vec::new());
    }
    let mut opaque = Vec::with_capacity(unavailable.len());
    document.records.retain(|row| {
        let Some(reason) = unavailable.remove(&row.key) else {
            return true;
        };
        opaque.push(OpaqueDocument {
            package: document.id.clone(),
            key: row.key.clone(),
            schema: row.schema.clone(),
            version: row.version,
            source: format!("mount {mount}/{PACKAGE_KEY}"),
            reason,
        });
        false
    });
    Ok(opaque)
}

/// Reject a partial interpretation of any key with both known and unavailable
/// candidates. The normal resolver then rejects required links to withheld rows.
pub(super) fn check_separation<'a>(
    opaque: &[OpaqueDocument],
    layers: impl IntoIterator<Item = &'a Layer>,
) -> Result<(), StorageError> {
    if opaque.is_empty() {
        return Ok(());
    }
    let withheld: BTreeMap<_, _> = opaque.iter().map(|row| (&row.key, row)).collect();
    for layer in layers {
        for row in &layer.package.records {
            if let Some(opaque) = withheld.get(&row.key) {
                return Err(invalid(format!(
                    "package {} has a candidate competing with unavailable {opaque}",
                    layer.package.id
                )));
            }
        }
    }
    Ok(())
}
