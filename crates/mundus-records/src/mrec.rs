//! Portable MREC package encoding. Publication and profile resolution belong to storage.

mod admission;
mod descriptors;
#[cfg(test)]
mod tests;
mod values;
mod wire;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;

pub(crate) use admission::PackedRecords;

use mundus_vfs::ResourceFingerprint;

use crate::storage::{PackageDocument, VERSION as DOCUMENT_VERSION};
use crate::{
    Error, IdLedger, LocalId, Operation, PackageId, PackageOrder, RecordKey, Registry, Schema,
    SchemaId, SchemaImport, SchemaKind,
};

use descriptors::Descriptor;
use wire::{MISSING, Reader, StringWriter, Strings, Writer, checked_slice, err, small};

const INDEX_WIDTH: usize = 40;

struct Row {
    key: RecordKey,
    schema: u32,
    editor_id: u32,
    op: Operation,
    offset: u64,
    len: u64,
}

/// Checked package directory and compiled descriptors independent of the authoring source.
/// Record bodies borrow the supplied file until they are decoded.
pub struct Metadata<'a> {
    pub id: PackageId,
    pub release: u32,
    pub requires: BTreeMap<PackageId, u32>,
    pub before: Vec<PackageId>,
    pub after: Vec<PackageId>,
    pub ledger: IdLedger,
    pub schemas: Vec<Schema>,
    pub imports: Vec<SchemaImport>,
    schema_slots: Vec<(SchemaId, u32)>,
    package_slots: Vec<PackageId>,
    strings: Strings,
    rows: Vec<Row>,
    index: &'a [u8],
    bodies: &'a [u8],
    payload_fingerprint: ResourceFingerprint,
}

/// Compile a package against the exact registry assembled from its dependency closure.
pub fn encode(
    package: &PackageDocument,
    schemas: &[Schema],
    imports: &[SchemaImport],
    registry: &Registry,
) -> Result<Vec<u8>, Error> {
    if package.version != DOCUMENT_VERSION || package.release == 0 {
        return Err(err(format!(
            "invalid authoring version or release for {}",
            package.id
        )));
    }
    package.ledger.validate()?;
    let package_slots: BTreeMap<_, _> = std::iter::once(&package.id)
        .chain(package.requires.keys())
        .chain(&package.before)
        .chain(&package.after)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .enumerate()
        .map(|(slot, id)| Ok((id, small(slot)?)))
        .collect::<Result<_, Error>>()?;

    validate_descriptors(&package.id, &package.requires, schemas, imports, registry)?;
    let mut descriptors: Vec<_> = schemas
        .iter()
        .map(|schema| require_schema(registry, &schema.id, schema.version).map(Descriptor::Owned))
        .collect::<Result<_, _>>()?;
    descriptors.extend(imports.iter().map(Descriptor::Imported));
    descriptors.sort_unstable_by(|a, b| a.id().cmp(b.id()));
    let schema_slots: BTreeMap<_, _> = descriptors
        .iter()
        .enumerate()
        .map(|(slot, descriptor)| Ok((descriptor.id(), small(slot)?)))
        .collect::<Result<_, Error>>()?;

    let mut strings = StringWriter::default();
    let packages = write_packages(package, &package_slots, &mut strings)?;
    let compiled = descriptors::write(&descriptors, &package_slots, &mut strings)?;
    let mut values = values::Encoder {
        strings: &mut strings,
        packages: &package_slots,
    };
    let mut records: Vec<_> = package.records.iter().collect();
    records.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    if records.windows(2).any(|pair| pair[0].key == pair[1].key) {
        return Err(err(format!("duplicate record key in {}", package.id)));
    }
    let mut index = Writer::default();
    index.count(records.len())?;
    let mut bodies = Writer::default();
    for row in records {
        check_declaration(
            &package.id,
            &package.requires,
            &package.ledger,
            &row.key,
            row.op,
        )?;
        let schema_slot = schema_slots.get(&row.schema).ok_or_else(|| {
            err(format!(
                "{} {} needs a descriptor or explicit import for {}",
                package.id, row.key, row.schema
            ))
        })?;
        let schema = require_schema(registry, &row.schema, row.version)?;
        check_record_schema(schema, &row.key)?;
        let offset = bodies.len();
        let op = match (row.op, &row.value) {
            (Operation::Put, Some(body)) => {
                for reference in registry
                    .references(schema.id.as_str(), schema.version, body)
                    .map_err(|error| err(format!("{} {}: {error}", package.id, row.key)))?
                {
                    check_origin(&package.id, &package.requires, &reference.target)?;
                }
                values.record(&mut bodies, &schema_slots, registry, schema, body)?;
                0
            }
            (Operation::Remove, None) => 1,
            _ => {
                return Err(err(format!(
                    "{} {}: invalid operation payload",
                    package.id, row.key
                )));
            }
        };
        values::write_key(&mut index, &package_slots, &row.key)?;
        index.u32(*schema_slot);
        index.u32(match &row.editor_id {
            Some(editor_id) => values.strings.intern(editor_id)?,
            None => MISSING,
        });
        index.u32(op);
        index.u32(0);
        index.u64(offset as u64);
        index.u64((bodies.len() - offset) as u64);
    }
    wire::assemble([strings.finish()?, packages, compiled, index, bodies])
}

/// The package identity and declared order constraints, for discovery before admission.
pub struct PackageMetadata {
    pub id: PackageId,
    pub release: u32,
    pub requires: BTreeMap<PackageId, u32>,
    pub before: Vec<PackageId>,
    pub after: Vec<PackageId>,
}

impl PackageMetadata {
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

/// Read the package directory and just the strings it uses. Full admission still
/// validates the digest, descriptors, index, ledger and record bodies.
pub fn read_package_metadata(mut file: impl Read + Seek) -> io::Result<PackageMetadata> {
    let len = usize::try_from(file.seek(SeekFrom::End(0))?)
        .map_err(|_| io::Error::other("MREC: file length exceeds the address space"))?;
    file.rewind()?;
    let mut header = [0; wire::PAYLOAD_START];
    file.read_exact(&mut header)?;
    let wire::Directory {
        ranges: [strings, packages, ..],
        ..
    } = wire::directory(&header, len).map_err(io::Error::other)?;
    file.seek(SeekFrom::Start(packages.start as u64))?;
    let mut bytes = Vec::new();
    (&mut file)
        .take(packages.len() as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() != packages.len() {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    let (metadata, _) = read_package_order(&mut Reader::new(&bytes), |slots| {
        read_package_id_strings(&mut file, strings, slots).map_err(|error| err(error))
    })
    .map_err(io::Error::other)?;
    Ok(metadata)
}

fn read_package_id_strings(
    file: &mut (impl Read + Seek),
    strings: Range<usize>,
    slots: &[u32],
) -> io::Result<Vec<PackageId>> {
    let mut wanted: Vec<_> = slots.iter().copied().enumerate().collect();
    wanted.sort_unstable_by_key(|&(_, slot)| slot);
    let mut ids = vec![None; wanted.len()];
    fn read_u32(file: &mut impl Read) -> io::Result<u32> {
        let mut bytes = [0; 4];
        file.read_exact(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }
    let mut cursor = strings
        .start
        .checked_add(4)
        .filter(|&start| start <= strings.end)
        .ok_or_else(|| io::Error::other("truncated string table"))?;
    file.seek(SeekFrom::Start(strings.start as u64))?;
    let count = read_u32(file)?;
    let mut slot = 0;

    for (index, target) in wanted {
        if target >= count || target < slot {
            return Err(io::Error::other("invalid or repeated package string slot"));
        }
        loop {
            let start = cursor
                .checked_add(4)
                .filter(|&start| start <= strings.end)
                .ok_or_else(|| io::Error::other("truncated string table"))?;
            let len = read_u32(file)? as usize;
            cursor = start
                .checked_add(len)
                .filter(|&end| end <= strings.end)
                .ok_or_else(|| io::Error::other("package string lies outside the string table"))?;
            if slot == target {
                let mut bytes = Vec::new();
                (&mut *file).take(len as u64).read_to_end(&mut bytes)?;
                if bytes.len() != len {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                let id = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
                ids[index] = Some(id.parse().map_err(io::Error::other)?);
                slot += 1;
                break;
            }
            file.seek(SeekFrom::Start(cursor as u64))?;
            slot += 1;
        }
    }
    Ok(ids
        .into_iter()
        .map(|id| id.expect("filled package string slot"))
        .collect())
}

/// Verify file integrity and structural metadata before publishing any decoded data.
pub fn inspect(bytes: &[u8]) -> Result<Metadata<'_>, Error> {
    let checked = wire::sections(bytes)?;
    let [strings, packages, compiled, index, bodies] = checked.contents;
    let strings = Strings::from_bytes(strings)?;
    let packages = read_packages(packages, &strings)?;
    let table = descriptors::read(compiled, &packages.slots, &strings)?;
    let rows = read_index(index, bodies, &packages.slots, table.slots.len(), &strings)?;
    let PackageMetadata {
        id,
        release,
        requires,
        before,
        after,
    } = packages.metadata;
    Ok(Metadata {
        id,
        release,
        requires,
        before,
        after,
        ledger: packages.ledger,
        package_slots: packages.slots,
        schemas: table.owned,
        imports: table.imports,
        schema_slots: table.slots,
        strings,
        rows,
        index,
        bodies,
        payload_fingerprint: ResourceFingerprint {
            len: (bytes.len() - wire::HEADER_BYTES) as u64,
            digest: checked.digest,
        },
    })
}

impl Metadata<'_> {
    pub(crate) fn payload_fingerprint(&self) -> ResourceFingerprint {
        self.payload_fingerprint
    }

    pub fn record_count(&self) -> usize {
        self.rows.len()
    }

    /// Persistent history used to check a successor without decoding obsolete bodies.
    pub fn record_headers(&self) -> impl Iterator<Item = (&RecordKey, &SchemaId, Operation)> {
        self.rows
            .iter()
            .map(|row| (&row.key, &self.schema_slots[row.schema as usize].0, row.op))
    }
}

fn require_schema<'a>(
    registry: &'a Registry,
    id: &SchemaId,
    version: u32,
) -> Result<&'a Schema, Error> {
    registry
        .require(id.as_str(), version)
        .map(|(_, schema)| schema)
}

fn check_record_schema(schema: &Schema, key: &RecordKey) -> Result<(), Error> {
    if matches!(schema.kind, SchemaKind::Record { .. }) {
        Ok(())
    } else {
        Err(err(format!(
            "{key} names component {} as its record type",
            schema.id
        )))
    }
}

fn validate_descriptors(
    package: &PackageId,
    requires: &BTreeMap<PackageId, u32>,
    schemas: &[Schema],
    imports: &[SchemaImport],
    registry: &Registry,
) -> Result<(), Error> {
    let mut declared = BTreeSet::new();
    for schema in schemas {
        if &schema.owner != package {
            return Err(err(format!(
                "{package} cannot define {} owned by {}",
                schema.id, schema.owner
            )));
        }
        if !declared.insert(&schema.id) {
            return Err(err(format!(
                "{package} declares {} more than once",
                schema.id
            )));
        }
        let registered = require_schema(registry, &schema.id, schema.version)?;
        if registered.owner != schema.owner || registered.fingerprint() != schema.fingerprint() {
            return Err(err(format!(
                "{package} has a conflicting descriptor for {}",
                schema.id
            )));
        }
    }
    for import in imports {
        if !requires.contains_key(&import.owner) {
            return Err(err(format!(
                "{package} imports {} from undeclared dependency {}",
                import.id, import.owner
            )));
        }
        if !declared.insert(&import.id) {
            return Err(err(format!(
                "{package} declares or imports {} more than once",
                import.id
            )));
        }
        registry
            .validate_import(import)
            .map_err(|error| err(format!("{package}: {error}")))?;
    }
    for schema in schemas {
        for id in schema.referenced_types() {
            if !declared.contains(id) {
                return Err(err(format!(
                    "{package} descriptor {} needs an explicit import for {id}",
                    schema.id
                )));
            }
        }
    }
    Ok(())
}

fn check_origin(
    package: &PackageId,
    requires: &BTreeMap<PackageId, u32>,
    key: &RecordKey,
) -> Result<(), Error> {
    if key.origin() == package || requires.contains_key(key.origin()) {
        Ok(())
    } else {
        Err(err(format!(
            "{package} uses key {key} from an undeclared package dependency"
        )))
    }
}

fn check_declaration(
    package: &PackageId,
    requires: &BTreeMap<PackageId, u32>,
    ledger: &IdLedger,
    key: &RecordKey,
    op: Operation,
) -> Result<(), Error> {
    check_origin(package, requires, key)?;
    if key.origin() == package {
        if op != Operation::Put {
            return Err(err(format!(
                "{package} must publish an origin definition for {key}"
            )));
        }
        ledger
            .validate_live(key.local())
            .map_err(|error| err(format!("{package} definition {key}: {error}")))?;
    }
    Ok(())
}

fn write_packages(
    package: &PackageDocument,
    slots: &BTreeMap<&PackageId, u32>,
    strings: &mut StringWriter,
) -> Result<Writer, Error> {
    let mut out = Writer::default();
    out.count(slots.len())?;
    for id in slots.keys() {
        out.u32(strings.intern(id.as_str())?);
    }
    out.u32(slots[&package.id]);
    out.u32(package.release);
    out.count(package.requires.len())?;
    for (id, release) in &package.requires {
        if *release == 0 || id == &package.id {
            return Err(err(format!("invalid dependency {id} for {}", package.id)));
        }
        out.u32(slots[id]);
        out.u32(*release);
    }
    for order in [&package.before, &package.after] {
        out.count(order.len())?;
        for id in order {
            out.u32(slots[id]);
        }
    }
    out.u32(package.ledger.next().get());
    out.bool(package.ledger.exhausted());
    out.count(package.ledger.retired().len())?;
    for id in package.ledger.retired() {
        out.u32(id.get());
    }
    Ok(out)
}

struct Packages {
    metadata: PackageMetadata,
    ledger: IdLedger,
    slots: Vec<PackageId>,
}

fn read_package_order(
    input: &mut Reader<'_>,
    read_slots: impl FnOnce(&[u32]) -> Result<Vec<PackageId>, Error>,
) -> Result<(PackageMetadata, Vec<PackageId>), Error> {
    let count = input.count(4)?;
    let string_slots = (0..count)
        .map(|_| input.u32())
        .collect::<Result<Vec<_>, _>>()?;
    let slots = read_slots(&string_slots)?;
    if slots.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(err("duplicate or noncanonical package slot order"));
    }
    let package_id = |slot: u32| {
        slots
            .get(slot as usize)
            .cloned()
            .ok_or_else(|| err(format!("invalid package slot {slot}")))
    };
    let id = package_id(input.u32()?)?;
    let release = input.u32()?;
    if release == 0 {
        return Err(err(format!("zero package release for {id}")));
    }
    let count = input.count(8)?;
    let mut requires = BTreeMap::new();
    for _ in 0..count {
        let required = package_id(input.u32()?)?;
        let required_release = input.u32()?;
        if required == id
            || required_release == 0
            || requires
                .last_key_value()
                .is_some_and(|(previous, _)| &required <= previous)
        {
            return Err(err(format!("invalid dependency {required} for {id}")));
        }
        requires.insert(required, required_release);
    }
    let mut order = || -> Result<Vec<PackageId>, Error> {
        let count = input.count(4)?;
        (0..count).map(|_| package_id(input.u32()?)).collect()
    };
    let before = order()?;
    let after = order()?;
    Ok((
        PackageMetadata {
            id,
            release,
            requires,
            before,
            after,
        },
        slots,
    ))
}

fn read_packages(bytes: &[u8], strings: &Strings) -> Result<Packages, Error> {
    let mut input = Reader::new(bytes);
    let (metadata, slots) = read_package_order(&mut input, |slots| {
        slots
            .iter()
            .map(|&slot| strings.get(slot)?.parse())
            .collect()
    })?;
    let next = LocalId::new(input.u32()?).ok_or_else(|| err("zero ledger high-water mark"))?;
    let exhausted = input.bool()?;
    let count = input.count(4)?;
    let mut retired = BTreeSet::new();
    for _ in 0..count {
        let id = LocalId::new(input.u32()?).ok_or_else(|| err("zero retired local ID"))?;
        if retired.last().is_some_and(|previous| &id <= previous) {
            return Err(err("duplicate or noncanonical retired ID order"));
        }
        retired.insert(id);
    }
    input.finish()?;
    let ledger = IdLedger::from_parts(next, exhausted, retired)?;
    Ok(Packages {
        metadata,
        ledger,
        slots,
    })
}

fn read_index(
    bytes: &[u8],
    bodies: &[u8],
    packages: &[PackageId],
    schema_count: usize,
    strings: &Strings,
) -> Result<Vec<Row>, Error> {
    let mut input = Reader::new(bytes);
    let count = input.count(INDEX_WIDTH)?;
    let mut rows: Vec<Row> = Vec::with_capacity(count);
    let mut previous_end = 0;
    for _ in 0..count {
        let key = values::read_key(&mut input, packages)?;
        if rows.last().is_some_and(|previous| key <= previous.key) {
            return Err(err("duplicate or noncanonical record index order"));
        }
        let schema = input.u32()?;
        if schema as usize >= schema_count {
            return Err(err(format!("{key} has invalid schema slot {schema}")));
        }
        let editor_id = input.u32()?;
        if editor_id != MISSING {
            strings.get(editor_id)?;
        }
        let op = match input.u32()? {
            0 => Operation::Put,
            1 => Operation::Remove,
            other => return Err(err(format!("{key} has unknown operation {other}"))),
        };
        if input.u32()? != 0 {
            return Err(err(format!("{key} uses nonzero reserved index bits")));
        }
        let offset = input.u64()?;
        let len = input.u64()?;
        checked_slice(bodies, offset, len)?;
        if offset != previous_end
            || match op {
                Operation::Put => len < 8,
                Operation::Remove => len != 0,
            }
        {
            return Err(err(format!("{key} uses an invalid body extent")));
        }
        previous_end = offset + len;
        rows.push(Row {
            key,
            schema,
            editor_id,
            op,
            offset,
            len,
        });
    }
    input.finish()?;
    if previous_end != bodies.len() as u64 {
        return Err(err("unindexed value section bytes"));
    }
    Ok(rows)
}
