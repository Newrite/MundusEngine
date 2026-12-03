use std::ops::Range;
use std::sync::Arc;

use crate::resident::{ArenaBuilder, Root};
use crate::storage::{OperationDocument, PackageDocument, VERSION as DOCUMENT_VERSION};
use crate::{
    Declaration, Error, Operation, Package, PackageId, Registry, Schema, SchemaId, Snapshot,
    SymbolId,
};

use super::values::{Decoder, ReferencePaths};
use super::wire::{MISSING, Reader, Strings, checked_slice, err};
use super::{
    INDEX_WIDTH, Metadata, Row, check_declaration, check_record_schema, require_schema,
    validate_descriptors,
};

/// Validated input retained only through winner selection, or retained by the
/// authoring owner as a source layer. The accepted runtime arena owns its values.
pub(crate) struct PackedRecords {
    bytes: Arc<Vec<u8>>,
    index: Range<usize>,
    bodies_offset: usize,
    schema_slots: Vec<(SchemaId, u32)>,
    package_slots: Vec<PackageId>,
    strings: Strings,
}

impl Metadata<'_> {
    /// Validate and explicitly materialize the package's complete authoring document.
    pub fn decode(&self, registry: &Registry) -> Result<PackageDocument, Error> {
        let records = self.decode_rows(registry, |row, schema, input, decoder| {
            let value = input
                .map(|bytes| decoder.document(bytes, schema))
                .transpose()?;
            Ok(OperationDocument {
                key: row.key.clone(),
                schema: schema.id.clone(),
                version: schema.version,
                editor_id: self.editor_id(row)?,
                op: row.op,
                value,
            })
        })?;
        Ok(PackageDocument {
            version: DOCUMENT_VERSION,
            id: self.id.clone(),
            release: self.release,
            requires: self.requires.clone(),
            before: self.before.clone(),
            after: self.after.clone(),
            ledger: self.ledger.clone(),
            records,
        })
    }

    /// Check every candidate's wire representation and collect its semantic link edges.
    /// Invalid data is rejected even when its declaration will lose an override.
    pub(crate) fn package(&self, registry: &Registry, source: Arc<str>) -> Result<Package, Error> {
        let mut paths = ReferencePaths::default();
        let records = self.decode_rows(registry, |row, schema, input, decoder| {
            let references = match input {
                Some(bytes) => decoder.references(bytes, schema, &mut paths)?,
                None => Vec::new(),
            };
            Ok(Declaration {
                key: row.key.clone(),
                schema: schema.id.clone(),
                version: schema.version,
                editor_id: self.editor_id(row)?,
                op: row.op,
                source: source.clone(),
                references,
            })
        })?;
        Ok(Package {
            id: self.id.clone(),
            release: self.release,
            requires: self.requires.clone(),
            before: self.before.clone(),
            after: self.after.clone(),
            ledger: self.ledger.clone(),
            records,
        })
    }

    pub(crate) fn into_source(self, bytes: Arc<Vec<u8>>) -> PackedRecords {
        let bodies_offset = bytes.len() - self.bodies.len();
        assert!(std::ptr::eq(self.bodies, &bytes[bodies_offset..]));
        // The metadata initially borrows trusted slices of these same bytes.
        // Keep their ranges so an authoring source need not duplicate its index.
        let index_start = self.index.as_ptr().addr() - bytes.as_ptr().addr();
        let index = index_start..index_start + self.index.len();
        PackedRecords {
            bytes,
            index,
            bodies_offset,
            schema_slots: self.schema_slots,
            package_slots: self.package_slots,
            strings: self.strings,
        }
    }

    fn editor_id(&self, row: &Row) -> Result<Option<String>, Error> {
        (row.editor_id != MISSING)
            .then(|| self.strings.get(row.editor_id).map(ToString::to_string))
            .transpose()
    }

    fn decode_rows<T>(
        &self,
        registry: &Registry,
        mut decode: impl FnMut(&Row, &Schema, Option<&[u8]>, &Decoder<'_>) -> Result<T, Error>,
    ) -> Result<Vec<T>, Error> {
        validate_descriptors(
            &self.id,
            &self.requires,
            &self.schemas,
            &self.imports,
            registry,
        )?;
        let available = self
            .schema_slots
            .iter()
            .map(|(id, version)| require_schema(registry, id, *version))
            .collect::<Result<Vec<_>, _>>()?;
        let allowed: Vec<_> = self
            .package_slots
            .iter()
            .map(|id| id == &self.id || self.requires.contains_key(id))
            .collect();
        let decoder = Decoder {
            strings: &self.strings,
            available: &available,
            packages: &self.package_slots,
            allowed_packages: Some(&allowed),
        };
        let mut records = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            check_declaration(&self.id, &self.requires, &self.ledger, &row.key, row.op)?;
            let schema = available[row.schema as usize];
            check_record_schema(schema, &row.key)?;
            let input = match row.op {
                Operation::Put => Some(checked_slice(self.bodies, row.offset, row.len)?),
                Operation::Remove => None,
            };
            records.push(
                decode(row, schema, input, &decoder)
                    .map_err(|error| err(format!("{} {}: {error}", self.id, row.key)))?,
            );
        }
        Ok(records)
    }
}

impl PackedRecords {
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(crate) fn reader<'a>(&'a self, snapshot: &'a Snapshot) -> Result<PackedReader<'a>, Error> {
        let (descriptors, available) = self
            .schema_slots
            .iter()
            .map(|(id, version)| {
                let missing = || {
                    err(format!(
                        "accepted snapshot does not contain {id} v{version}"
                    ))
                };
                let slot = snapshot.schema_slot(id).ok_or_else(missing)?;
                let schema = snapshot.schema_at(slot);
                if schema.version != *version {
                    return Err(missing());
                }
                Ok((slot, schema))
            })
            .collect::<Result<(Vec<_>, Vec<_>), Error>>()?;
        let packages = self
            .package_slots
            .iter()
            .map(|id| {
                // Order-only package slots may be unmounted. A reference can
                // use only its owner or a required package that was mounted.
                snapshot.package_symbol(id)
            })
            .collect();
        Ok(PackedReader {
            source: self,
            available,
            descriptors,
            packages,
        })
    }
}

pub(crate) struct PackedReader<'a> {
    source: &'a PackedRecords,
    available: Vec<&'a Schema>,
    descriptors: Vec<u32>,
    packages: Vec<Option<SymbolId>>,
}

impl PackedReader<'_> {
    /// Decode an effective Put directly into the accepted snapshot's shared arena.
    pub(crate) fn record(&self, index: usize, builder: &mut ArenaBuilder) -> Result<Root, Error> {
        // Index entries were fully checked by inspect(). Read the original
        // schema slot and extent of this selected Put from that fixed-width row.
        let index = 4 + index * INDEX_WIDTH;
        let mut row =
            Reader::new(&self.source.bytes[self.source.index.clone()][index..index + INDEX_WIDTH]);
        row.take(8)?;
        let schema = row.u32()? as usize;
        row.take(12)?;
        let offset = row.u64()?;
        let len = row.u64()?;
        let decoder = Decoder {
            strings: &self.source.strings,
            available: &self.available,
            packages: &self.source.package_slots,
            allowed_packages: None,
        };
        let bodies = &self.source.bytes[self.source.bodies_offset..];
        let body = checked_slice(bodies, offset, len)?;
        let (fields, components) = decoder.resident(
            body,
            self.available[schema],
            builder,
            &self.packages,
            &self.descriptors,
        )?;
        Ok(Root {
            schema: self.descriptors[schema],
            fields,
            components,
        })
    }
}
