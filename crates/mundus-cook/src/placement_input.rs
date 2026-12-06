//! Resolve package-owned placement rows against one accepted Records profile.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    ops::Range,
};

use mundus_records::{
    IdLedger, Lookup, PackageId, PlacementKey, RecordKey, Snapshot, SpaceKey, storage::RecordStore,
};
use mundus_vfs::{Mount, ResourceFingerprint, Vfs};
use mundus_world::{PlacementMarker, Pose, is_valid_id, records_native::ObjectDefinition};
use serde::{
    Deserialize, Serialize,
    de::{self, DeserializeSeed, SeqAccess, Visitor},
};
use serde_json::value::RawValue;

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementSectionMount {
    /// Index into this package's assets list.
    pub mount: usize,
    pub key: String,
}

#[derive(Clone, Debug)]
pub struct PlacementSectionReceipt {
    /// Absolute index in the accepted profile's ordered asset mounts.
    pub mount: usize,
    pub key: String,
    pub fingerprint: ResourceFingerprint,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct EffectivePlacements {
    pub rows: BTreeMap<PlacementKey, ResolvedPlacement>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedPlacement {
    /// Source row adopted by the origin package. Later operations cannot change it.
    pub original: Option<SourcePlacement>,
    pub provider: PackageId,
    /// Winning destination, or the last destination when a Remove wins.
    pub space: SpaceKey,
    /// None denotes a winning Remove. An absent key has no origin declaration.
    pub put: Option<PlacementPut>,
}

/// Published operations from one accepted Editor session, in profile order.
#[derive(Debug, Default)]
pub struct PlacementHistory {
    entries: BTreeMap<PlacementKey, PlacementHistoryEntry>,
    by_package: BTreeMap<PackageId, Vec<PlacementKey>>,
    keys: Vec<PlacementKey>,
    order: Vec<PackageId>,
}

#[derive(Debug, Serialize)]
pub struct PlacementHistoryEntry {
    pub source: Option<SourcePlacement>,
    pub versions: Vec<PlacementVersion>,
}

#[derive(Debug, Serialize)]
pub struct PlacementVersion {
    pub provider: PackageId,
    pub operation: PlacementOperation,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PlacementOperation {
    Put { space: SpaceKey, put: PlacementPut },
    Remove,
}

impl PlacementHistory {
    pub(crate) fn new(snapshot: &Snapshot) -> Self {
        Self {
            order: snapshot
                .load_order()
                .iter()
                .map(|&symbol| snapshot.package(symbol).expect("resolved package").clone())
                .collect(),
            ..Self::default()
        }
    }

    pub fn order(&self) -> &[PackageId] {
        &self.order
    }

    pub fn entry(&self, key: &PlacementKey) -> Option<&PlacementHistoryEntry> {
        self.entries.get(key)
    }

    pub fn keys(&self) -> &[PlacementKey] {
        &self.keys
    }

    pub fn affected(&self, package: &PackageId) -> &[PlacementKey] {
        self.by_package.get(package).map_or(&[], Vec::as_slice)
    }

    pub fn puts(&self) -> impl Iterator<Item = (&SpaceKey, &PlacementPut)> {
        self.entries
            .values()
            .flat_map(|entry| &entry.versions)
            .filter_map(|version| match &version.operation {
                PlacementOperation::Put { space, put } => Some((space, put)),
                PlacementOperation::Remove => None,
            })
    }

    fn push(&mut self, key: &PlacementKey, row: &ResolvedPlacement) -> u64 {
        let mut entry_bytes = 0;
        let entry = self.entries.entry(key.clone()).or_insert_with(|| {
            entry_bytes = key_bytes(key);
            PlacementHistoryEntry {
                source: row.original.clone(),
                versions: Vec::new(),
            }
        });
        let operation = match &row.put {
            Some(put) => PlacementOperation::Put {
                space: row.space.clone(),
                put: put.clone(),
            },
            None => PlacementOperation::Remove,
        };
        entry.versions.push(PlacementVersion {
            provider: row.provider.clone(),
            operation,
        });
        self.by_package
            .entry(row.provider.clone())
            .or_default()
            .push(key.clone());

        // Charge both reverse indices and conservatively bound growing vectors
        // and owned values by the existing effective-row estimate.
        row_bytes(key, row)
            .saturating_add(key_bytes(key))
            .saturating_add(entry_bytes)
            .saturating_add((2 * row.provider.as_str().len()) as u64)
    }

    fn finish(&mut self) {
        self.keys.extend(self.entries.keys().cloned());
        for keys in self.by_package.values_mut() {
            keys.sort_unstable();
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourcePlacement {
    pub space: SpaceKey,
    pub id: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PlacementPut {
    pub definition: RecordKey,
    pub pose: Pose,
    pub marker: Option<PlacementMarker>,
    pub base_alias: Option<String>,
    /// Optional authored display provenance, independent of the provider.
    pub origin: Option<String>,
}

pub(crate) struct PackagePlacementInput {
    pub sections: Vec<PlacementSectionMount>,
    pub ledger: Option<IdLedger>,
    pub requires: BTreeMap<PackageId, u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Section<'a> {
    version: u32,
    #[serde(borrow)]
    operations: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Put,
    Remove,
}

#[derive(Deserialize)]
struct OperationHeader {
    op: Operation,
}

// Deserialize each operation directly into its wire shape. An internally
// tagged enum would buffer unknown fields before rejecting a malformed row.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutRow {
    #[serde(rename = "op")]
    _op: Operation,
    key: PlacementKey,
    space: SpaceKey,
    definition: RecordKey,
    pose: Pose,
    marker: Option<PlacementMarker>,
    #[serde(rename = "baseAlias")]
    base_alias: Option<String>,
    source: Option<SourcePlacement>,
    origin: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveRow {
    #[serde(rename = "op")]
    _op: Operation,
    key: PlacementKey,
}

enum SectionRow {
    Put(PutRow),
    Remove(RemoveRow),
}

impl SectionRow {
    fn decode(raw: &RawValue) -> io::Result<Self> {
        let text = raw.get();
        match serde_json::from_str::<OperationHeader>(text)
            .map_err(invalid)?
            .op
        {
            Operation::Put => serde_json::from_str(text).map(Self::Put).map_err(invalid),
            Operation::Remove => serde_json::from_str(text)
                .map(Self::Remove)
                .map_err(invalid),
        }
    }

    fn key(&self) -> &PlacementKey {
        match self {
            Self::Put(row) => &row.key,
            Self::Remove(row) => &row.key,
        }
    }
}

pub(crate) fn resolve(
    records: &RecordStore,
    packages: &BTreeMap<PackageId, PackagePlacementInput>,
    asset_mounts: &[Mount],
    asset_owners: &BTreeMap<PackageId, Range<usize>>,
    budget: u64,
    history: Option<&mut PlacementHistory>,
) -> io::Result<(EffectivePlacements, Vec<PlacementSectionReceipt>)> {
    resolve_sections(
        records,
        packages,
        asset_mounts,
        asset_owners,
        budget,
        history,
        None,
    )
}

pub(crate) struct PlacementEditInput<'a> {
    pub provider: &'a PackageId,
    pub section: &'a PlacementSectionMount,
    pub mount: &'a Mount,
    pub key: &'a PlacementKey,
}

type ValidateEdit<'a> = dyn Fn(&RecordStore, &ResolvedPlacement) -> io::Result<()> + 'a;

pub(crate) fn resolve_for_authoring(
    records: &RecordStore,
    packages: &BTreeMap<PackageId, PackagePlacementInput>,
    asset_mounts: &[Mount],
    asset_owners: &BTreeMap<PackageId, Range<usize>>,
    budget: u64,
    edit: PlacementEditInput<'_>,
    validate: impl Fn(&RecordStore, &ResolvedPlacement) -> io::Result<()>,
) -> io::Result<(EffectivePlacements, Vec<PlacementSectionReceipt>)> {
    resolve_sections(
        records,
        packages,
        asset_mounts,
        asset_owners,
        budget,
        None,
        Some((edit, &validate)),
    )
}

fn resolve_sections(
    records: &RecordStore,
    packages: &BTreeMap<PackageId, PackagePlacementInput>,
    asset_mounts: &[Mount],
    asset_owners: &BTreeMap<PackageId, Range<usize>>,
    budget: u64,
    mut history: Option<&mut PlacementHistory>,
    authoring: Option<(PlacementEditInput<'_>, &ValidateEdit<'_>)>,
) -> io::Result<(EffectivePlacements, Vec<PlacementSectionReceipt>)> {
    let mut resolved = EffectivePlacements::default();
    let mut resident_bytes = 0_u64;
    let mut receipts = Vec::new();
    let snapshot = records.snapshot();
    for symbol in snapshot.load_order() {
        let provider = snapshot.package(*symbol).expect("resolved package");
        let Some(package) = packages.get(provider) else {
            continue;
        };
        let mount_range = asset_owners[provider].clone();
        let mounts = asset_mounts
            .get(mount_range.clone())
            .expect("asset mount range from the accepted package");
        let mut seen = BTreeSet::new();
        let mut seen_bytes = 0_u64;
        for descriptor in &package.sections {
            let context = |error: io::Error| {
                io::Error::new(
                    error.kind(),
                    format!("{provider}: section {}: {error}", descriptor.key),
                )
            };
            let mount = mounts.get(descriptor.mount).ok_or_else(|| {
                context(invalid(
                    "placement section selects an undeclared package mount",
                ))
            })?;
            let edited = authoring
                .as_ref()
                .filter(|(edit, _)| edit.provider == provider && edit.section == descriptor);
            let reader = Vfs::new(vec![edited.map_or(mount, |(edit, _)| edit.mount).clone()]);
            let available = budget.saturating_sub(resident_bytes.saturating_add(seen_bytes));
            let fingerprint =
                visit_section(&reader, &descriptor.key, available, |raw, working_bytes| {
                    if resident_bytes
                        .saturating_add(seen_bytes)
                        .saturating_add(working_bytes)
                        > budget
                    {
                        return Err(invalid(
                            "placement operation exceeds available decode memory",
                        ));
                    }
                    let operation = SectionRow::decode(raw)?;
                    let key = operation.key();
                    if !seen.insert(key.clone()) {
                        return Err(invalid(format!("duplicate placement operation for {key}")));
                    }
                    seen_bytes = seen_bytes.saturating_add(key_bytes(key));
                    let edited_key = edited
                        .filter(|(edit, _)| edit.key == key)
                        .map(|(edit, validate)| (edit.key, *validate));
                    resolved.apply(
                        records,
                        package,
                        provider,
                        operation,
                        &mut resident_bytes,
                        history.as_deref_mut(),
                    )?;
                    if let Some((key, validate)) = edited_key {
                        let row = &resolved.rows[key];
                        validate_references(records, key, row)?;
                        validate(records, row)?;
                    }
                    if resident_bytes
                        .saturating_add(seen_bytes)
                        .saturating_add(working_bytes)
                        > budget
                    {
                        return Err(invalid(
                            "accepted placement data exceed available preparation memory",
                        ));
                    }
                    Ok(())
                })
                .map_err(context)?;
            receipts.push(PlacementSectionReceipt {
                mount: mount_range.start + descriptor.mount,
                key: descriptor.key.clone(),
                fingerprint,
            });
            resident_bytes = resident_bytes.saturating_add(
                (2 * std::mem::size_of::<PlacementSectionReceipt>() + descriptor.key.len()) as u64,
            );
            if resident_bytes.saturating_add(seen_bytes) > budget {
                return Err(context(invalid(
                    "placement section receipts exceed available preparation memory",
                )));
            }
        }
    }
    resolved.validate_winners(records)?;
    if let Some(history) = history {
        history.finish();
    }
    Ok((resolved, receipts))
}

fn visit_section(
    vfs: &Vfs,
    key: &str,
    available: u64,
    mut operation: impl FnMut(&RawValue, u64) -> io::Result<()>,
) -> io::Result<ResourceFingerprint> {
    let len = vfs.resource_len(key)?;
    let bytes = read_section(vfs, key, len, available)?;
    let section: Section<'_> = serde_json::from_slice(&bytes).map_err(invalid)?;
    if section.version != 2 {
        return Err(invalid(format!(
            "unsupported placement section version {}",
            section.version
        )));
    }
    let mut deserializer = serde_json::Deserializer::from_str(section.operations.get());
    VisitRows(|raw: &RawValue| {
        // The section remains borrowed. A single typed row owns strings,
        // which cannot expand beyond its JSON text, and decoder scratch.
        let working = len
            .saturating_add((raw.get().len() as u64).saturating_mul(3))
            .saturating_add(std::mem::size_of::<PutRow>() as u64);
        if working > available {
            return Err(invalid(
                "placement operation exceeds available decode memory",
            ));
        }
        operation(raw, working)
    })
    .deserialize(&mut deserializer)
    .map_err(invalid)?;
    deserializer.end().map_err(invalid)?;
    if vfs.is_packed_snapshot() {
        // The range read has checked the bytes against this mounted entry.
        Ok(vfs.resource_fingerprint(key, 0)?.fingerprint)
    } else {
        Ok(ResourceFingerprint::from_bytes(&bytes))
    }
}

pub(crate) fn read_section(vfs: &Vfs, key: &str, len: u64, available: u64) -> io::Result<Vec<u8>> {
    let range = 0..len;
    let bound = Vfs::range_read_memory_bound(range.clone(), len).expect("complete resource range");
    if bound
        .output_bytes
        .saturating_add(bound.verification_scratch_bytes)
        > available
    {
        return Err(invalid("placement section exceeds available read memory"));
    }
    Ok(vfs.read_range_exact_measured(key, range, len)?.bytes)
}

pub(crate) fn section_contains(
    vfs: &Vfs,
    section: &str,
    key: &PlacementKey,
    available: u64,
) -> io::Result<bool> {
    let mut found = false;
    visit_section(vfs, section, available, |raw, _| {
        if SectionRow::decode(raw)?.key() == key {
            if found {
                return Err(invalid(format!("duplicate placement operation for {key}")));
            }
            found = true;
        }
        Ok(())
    })?;
    Ok(found)
}

#[derive(Serialize)]
struct WritableSection<'a> {
    version: u32,
    operations: Vec<&'a RawValue>,
}

#[derive(Serialize)]
struct WritablePut<'a> {
    op: &'static str,
    key: &'a PlacementKey,
    space: &'a SpaceKey,
    definition: &'a RecordKey,
    pose: Pose,
    #[serde(skip_serializing_if = "Option::is_none")]
    marker: Option<PlacementMarker>,
    #[serde(rename = "baseAlias", skip_serializing_if = "Option::is_none")]
    base_alias: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'a SourcePlacement>,
}

pub(crate) fn replace_section_row(
    bytes: &[u8],
    key: &PlacementKey,
    change: Option<&PlacementOperation>,
) -> io::Result<Vec<u8>> {
    let section: Section<'_> = serde_json::from_slice(bytes).map_err(invalid)?;
    let mut operations: Vec<&RawValue> =
        serde_json::from_str(section.operations.get()).map_err(invalid)?;
    let mut existing = None;
    for (index, raw) in operations.iter().enumerate() {
        let row = SectionRow::decode(raw)?;
        if row.key() == key && existing.replace((index, row)).is_some() {
            return Err(invalid(format!("duplicate placement operation for {key}")));
        }
    }
    let source = match &existing {
        Some((_, SectionRow::Put(row))) => row.source.as_ref(),
        _ => None,
    };
    let new = change
        .map(|change| match change {
            PlacementOperation::Put { space, put } => {
                serde_json::value::to_raw_value(&WritablePut {
                    op: "put",
                    key,
                    space,
                    definition: &put.definition,
                    pose: put.pose,
                    marker: put.marker,
                    base_alias: put.base_alias.as_deref(),
                    origin: put.origin.as_deref(),
                    source,
                })
            }
            PlacementOperation::Remove => serde_json::value::to_raw_value(&serde_json::json!({
                "op": "remove", "key": key,
            })),
        })
        .transpose()
        .map_err(invalid)?;
    match (existing, new.as_deref()) {
        (Some((index, _)), Some(row)) => operations[index] = row,
        (Some((index, _)), None) => {
            operations.remove(index);
        }
        (None, Some(row)) => operations.push(row),
        (None, None) => return Err(invalid(format!("no placement override for {key}"))),
    }
    serde_json::to_vec(&WritableSection {
        version: section.version,
        operations,
    })
    .map_err(invalid)
}

struct VisitRows<F>(F);

impl<'de, F> DeserializeSeed<'de> for VisitRows<F>
where
    F: FnMut(&RawValue) -> io::Result<()>,
{
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, F> Visitor<'de> for VisitRows<F>
where
    F: FnMut(&RawValue) -> io::Result<()>,
{
    type Value = ();

    fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("a list of placement operations")
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut rows: A) -> Result<(), A::Error> {
        while let Some(row) = rows.next_element::<&RawValue>()? {
            (self.0)(row).map_err(de::Error::custom)?;
        }
        Ok(())
    }
}

impl EffectivePlacements {
    fn apply(
        &mut self,
        records: &RecordStore,
        package: &PackagePlacementInput,
        provider: &PackageId,
        operation: SectionRow,
        resident_bytes: &mut u64,
        history: Option<&mut PlacementHistory>,
    ) -> io::Result<()> {
        let key = operation.key();
        if !matches!(
            records.snapshot().outcome(key.as_record_key()),
            Lookup::Missing
        ) {
            return Err(invalid(format!(
                "placement key {key} collides with an MREC record"
            )));
        }
        let owned = key.origin() == provider;
        require_origin(package, provider, key.origin(), key)?;
        let prior = self.rows.get(key);
        if owned {
            if matches!(operation, SectionRow::Remove(_)) {
                return Err(invalid(format!(
                    "{key} has no Placement origin declaration for an owned Remove"
                )));
            }
            package
                .ledger
                .as_ref()
                .ok_or_else(|| {
                    invalid(format!(
                        "owned placement {key} requires the package MREC allocation ledger"
                    ))
                })?
                .validate_live(key.local())
                .map_err(invalid)?;
        } else if prior.is_none() {
            return Err(invalid(format!(
                "{key} has no Placement origin declaration"
            )));
        }
        let (key, original, space, put) = match operation {
            SectionRow::Put(row) => {
                if !owned && row.source.is_some() {
                    return Err(invalid(format!(
                        "foreign placement operation {} cannot change its origin source",
                        row.key
                    )));
                }
                if let Some(source) = &row.source {
                    require_origin(package, provider, source.space.origin(), &row.key)?;
                    if !is_valid_id(&source.id) {
                        return Err(invalid(format!(
                            "{} has an invalid imported source address",
                            row.key
                        )));
                    }
                }
                if row
                    .base_alias
                    .as_deref()
                    .is_some_and(|alias| !is_valid_id(alias))
                    || !row.pose.is_valid()
                {
                    return Err(invalid(format!(
                        "{} has an invalid base alias or pose",
                        row.key
                    )));
                }
                require_origin(package, provider, row.space.origin(), &row.key)?;
                require_origin(package, provider, row.definition.origin(), &row.key)?;
                let original = row
                    .source
                    .or_else(|| prior.and_then(|row| row.original.clone()));
                let put = PlacementPut {
                    definition: row.definition,
                    pose: row.pose,
                    marker: row.marker,
                    base_alias: row.base_alias,
                    origin: row.origin,
                };
                (row.key, original, row.space, Some(put))
            }
            SectionRow::Remove(row) => {
                let prior = prior.expect("only declared placements can be removed");
                (row.key, prior.original.clone(), prior.space.clone(), None)
            }
        };
        let candidate = ResolvedPlacement {
            original,
            provider: provider.clone(),
            space,
            put,
        };
        if let Some(history) = history {
            *resident_bytes = resident_bytes.saturating_add(history.push(&key, &candidate));
        }
        *resident_bytes = resident_bytes.saturating_add(row_bytes(&key, &candidate));
        if let Some(prior) = self.rows.insert(key.clone(), candidate) {
            *resident_bytes = resident_bytes.saturating_sub(row_bytes(&key, &prior));
        }
        Ok(())
    }

    fn validate_winners(&self, records: &RecordStore) -> io::Result<()> {
        let mut sources = BTreeMap::new();
        for (key, row) in &self.rows {
            validate_references(records, key, row)?;
            if let Some(source) = &row.original
                && let Some(previous) = sources.insert(source, key)
            {
                return Err(invalid(format!(
                    "{key} and {previous} both adopt {} / {}",
                    source.space, source.id
                )));
            }
        }
        Ok(())
    }
}

fn validate_references(
    records: &RecordStore,
    key: &PlacementKey,
    row: &ResolvedPlacement,
) -> io::Result<()> {
    for space in std::iter::once(&row.space).chain(row.original.iter().map(|source| &source.space))
    {
        if !matches!(records.snapshot().outcome(space.as_record_key()), Lookup::Found(w) if w.schema.as_str() == mundus_world::records_native::spatial::SPACE_SCHEMA)
        {
            return Err(invalid(format!(
                "placement {key} from {} references missing, removed or wrong-type Space {space}",
                row.provider
            )));
        }
    }
    if let Some(put) = &row.put {
        match records.view_typed::<ObjectDefinition<'_>>(&put.definition) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(invalid(format!(
                    "{key} from {} references missing or removed ObjectDefinition {}",
                    row.provider, put.definition
                )));
            }
            Err(error) => {
                return Err(invalid(format!(
                    "{key} from {} references invalid ObjectDefinition {}: {error}",
                    row.provider, put.definition
                )));
            }
        }
    }
    Ok(())
}

fn require_origin(
    package: &PackagePlacementInput,
    provider: &PackageId,
    origin: &PackageId,
    key: &PlacementKey,
) -> io::Result<()> {
    if origin == provider || package.requires.contains_key(origin) {
        return Ok(());
    }
    Err(invalid(format!(
        "{key} from {provider} requires a direct dependency on {origin}"
    )))
}

fn key_bytes(key: &PlacementKey) -> u64 {
    (2 * std::mem::size_of::<PlacementKey>() + 2 * key.origin().as_str().len()) as u64
}

fn row_bytes(key: &PlacementKey, row: &ResolvedPlacement) -> u64 {
    let source = row.original.as_ref().map_or(0, |source| {
        source.space.origin().as_str().len() + source.id.len()
    });
    let put = row.put.as_ref().map_or(0, |put| {
        put.definition.origin().as_str().len()
            + put.base_alias.as_ref().map_or(0, String::len)
            + put.origin.as_ref().map_or(0, String::len)
    });
    key_bytes(key)
        + (2 * (std::mem::size_of::<ResolvedPlacement>()
            + source
            + put
            + row.space.origin().as_str().len())) as u64
}

fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

#[cfg(test)]
mod tests;
