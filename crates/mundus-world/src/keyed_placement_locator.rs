//! Persistent stable-key addresses of rows in the accepted effective pages.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, BufWriter, Write},
    path::Path,
    sync::Arc,
};

use mundus_records::{PackageId, PlacementKey};
use mundus_vfs::{
    DeltaPublication, Mount, ResourceFingerprint, Vfs, publish_delta, publish_private_mirror,
    repair_private_delta,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    Bounds, Placement, PlacementPage, PlacementPageId, PlacementPages, WorldError, invalid,
    resource_io, validate_id,
};

const INDEX: &str = "keyed-placement-locator/index.json";
const VERSION: u32 = 1;

mod build;
use build::{Build, Inputs};

#[cfg(test)]
mod tests;

#[derive(Debug, Serialize)]
pub enum KeyedPlacementBinding {
    Found {
        room: String,
        id: String,
        home: [i128; 2],
        provider: PackageId,
    },
    Removed {
        provider: PackageId,
    },
}

#[derive(Debug, PartialEq)]
pub enum KeyedPlacementLookupOutcome {
    Found {
        world: String,
        room: String,
        provider: PackageId,
        placement: Placement,
        bounds: Bounds,
        page: PlacementPageId,
        row: usize,
    },
    Removed {
        provider: PackageId,
    },
    Missing,
}

#[derive(Debug)]
pub struct KeyedPlacementLookup {
    pub outcome: KeyedPlacementLookupOutcome,
    pub bucket_bytes: u64,
    pub page_bytes: u64,
}

impl KeyedPlacementLookup {
    pub fn missing() -> Self {
        Self {
            outcome: KeyedPlacementLookupOutcome::Missing,
            bucket_bytes: 0,
            page_bytes: 0,
        }
    }

    pub fn read_bytes(&self) -> u64 {
        self.bucket_bytes + self.page_bytes
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct KeyedPlacementLookupBudget {
    pub read_bound: u64,
    pub host_grant: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct KeyedPlacementLocatorBudget {
    pub host_bytes: u64,
    pub read_bytes: u64,
    pub published_bytes: u64,
}

struct PreparationGrant {
    budget: KeyedPlacementLocatorBudget,
    reserved: u64,
    stage_remaining: u64,
}

impl PreparationGrant {
    fn host(&self, key: &str, bytes: u64) -> Result<(), WorldError> {
        admit(
            key,
            bytes,
            self.budget.host_bytes.saturating_sub(self.reserved),
        )
    }

    fn read(&mut self, key: &str, len: u64, memory: u64) -> Result<(), WorldError> {
        self.host(key, memory)?;
        admit(key, len, self.budget.read_bytes)?;
        self.budget.read_bytes -= len;
        Ok(())
    }

    fn reserve(&mut self, key: &str, host: u64) -> Result<(), WorldError> {
        self.host(key, host)?;
        self.reserved += host;
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct KeyedPlacementLocatorStats {
    pub reused: bool,
    pub repaired: bool,
    pub index_read_bytes: u64,
    pub buckets_read: usize,
    pub bucket_read_bytes: u64,
    pub pages_read: usize,
    pub page_read_bytes: u64,
    pub changed_buckets: usize,
    pub changed_entries: usize,
    pub added_entries: usize,
    pub removed_entries: usize,
    pub shifted_rows: usize,
    pub published_bytes: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Stamp {
    len: u64,
    digest: [u8; 32],
}

impl From<ResourceFingerprint> for Stamp {
    fn from(value: ResourceFingerprint) -> Self {
        Self {
            len: value.len,
            digest: value.digest,
        }
    }
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct BucketReceipt {
    inputs: [u8; 32],
    body: Stamp,
    max_page_bytes: u64,
    max_page_rows: usize,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct PageReceipt {
    page: PlacementPageId,
    bytes: u64,
    digest: String,
    // Reverse dependencies permit a moved/deleted page to invalidate buckets
    // even if the displaced rows are absent from its successor.
    buckets: BTreeSet<String>,
}

impl PageReceipt {
    fn new(page: &PlacementPage) -> Self {
        Self {
            page: page.id,
            bytes: page.byte_len(),
            digest: page.payload_digest().into(),
            buckets: BTreeSet::new(),
        }
    }

    fn matches(&self, page: &PlacementPage) -> bool {
        self.page == page.id
            && self.bytes == page.byte_len()
            && self.digest == page.payload_digest()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Index {
    version: u32,
    world: String,
    authority: [u8; 32],
    buckets: BTreeMap<String, BucketReceipt>,
    pages: BTreeMap<String, Vec<PageReceipt>>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Address {
    page: PlacementPageId,
    row: usize,
    placement_digest: String,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
enum Entry {
    Found {
        room: String,
        id: String,
        provider: PackageId,
        address: Address,
    },
    Removed {
        provider: PackageId,
    },
}

type Bucket = Vec<(PlacementKey, Entry)>;

struct Previous {
    vfs: Vfs,
    index: Index,
    stamp: ResourceFingerprint,
}

/// A checked immutable product paired with the same page readers used by the
/// placement stream. Publication of a successor leaves this generation valid.
pub struct KeyedPlacementLocator {
    vfs: Vfs,
    index: Index,
    pages: BTreeMap<String, Arc<PlacementPages>>,
}

impl KeyedPlacementLocator {
    pub const INDEX_KEY: &'static str = INDEX;

    pub fn prepare(
        directory: &Path,
        world: &str,
        pages: &BTreeMap<String, Arc<PlacementPages>>,
        bindings: &BTreeMap<PlacementKey, KeyedPlacementBinding>,
        budget: KeyedPlacementLocatorBudget,
    ) -> Result<(Self, KeyedPlacementLocatorStats), WorldError> {
        validate_id(world)?;
        let mut grant = PreparationGrant {
            budget,
            reserved: 0,
            stage_remaining: budget.published_bytes,
        };
        let binding_memory = bindings
            .iter()
            .map(|(key, binding)| {
                let variable = match binding {
                    KeyedPlacementBinding::Found {
                        room, id, provider, ..
                    } => room
                        .len()
                        .saturating_add(id.len())
                        .saturating_add(provider.as_str().len()),
                    KeyedPlacementBinding::Removed { provider } => provider.as_str().len(),
                };
                512u64.saturating_add(
                    (variable.saturating_add(key.origin().as_str().len()) as u64).saturating_mul(6),
                )
            })
            .fold(0u64, u64::saturating_add);
        grant.reserve(INDEX, binding_memory)?;
        let inputs = Inputs::new(world, pages, bindings)?;
        let page_count = inputs
            .rooms
            .iter()
            .flat_map(|(&room, cells)| {
                cells
                    .keys()
                    .map(move |cell| pages_in_cell(&pages[room], *cell))
            })
            .map(|pages| pages.len() as u64)
            .fold(0u64, u64::saturating_add);
        grant.reserve(INDEX, page_count.saturating_mul(256))?;
        let working = grant.reserved;
        let mut stats = KeyedPlacementLocatorStats::default();
        let mut repair_source = None;
        let mut previous = match open_previous(directory, &mut stats, &mut grant) {
            Ok(previous) => previous,
            Err(error) if error.is_damaged_cache_input() => {
                stats.repaired = true;
                grant.reserved = working;
                repair_source = recover_predecessor(directory, &mut grant)?;
                None
            }
            Err(error) => return Err(error),
        };
        if let Some(prior) = &previous
            && prior.index.authority == inputs.authority
        {
            match previous_for_authority(prior, &inputs) {
                Ok(previous) => {
                    stats.reused = true;
                    return Ok((previous, stats));
                }
                Err(error) if error.is_damaged_cache_input() => {
                    stats.repaired = true;
                    grant.reserved = working;
                    repair_source = previous.take().map(|prior| (prior.vfs, Some(prior.stamp)));
                }
                Err(error) => return Err(error),
            }
        }
        let directory_name = directory.display().to_string();
        let parent = directory
            .parent()
            .ok_or_else(|| invalid("locator directory requires a parent"))?;
        fs::create_dir_all(parent).map_err(|error| resource_io(&directory_name, error))?;
        let mut staging =
            tempfile::tempdir_in(parent).map_err(|error| resource_io(&directory_name, error))?;
        let attempt = {
            let mut build = Build::new(&inputs, previous.as_ref(), &mut stats, &mut grant)?;
            let result = build.stage(staging.path());
            (result, build.predecessor_damaged)
        };
        let (index, changed, removed) = match attempt {
            (Ok(staged), _) => staged,
            (Err(_), true) => {
                stats.repaired = true;
                stats.changed_entries = 0;
                stats.added_entries = 0;
                stats.removed_entries = 0;
                stats.shifted_rows = 0;
                repair_source = previous.take().map(|prior| (prior.vfs, Some(prior.stamp)));
                grant.reserved = working;
                grant.stage_remaining = budget.published_bytes;
                staging = tempfile::tempdir_in(parent)
                    .map_err(|error| resource_io(&directory_name, error))?;
                Build::new(&inputs, None, &mut stats, &mut grant)?.stage(staging.path())?
            }
            (Err(error), false) => return Err(error),
        };
        let stamp = write(staging.path(), INDEX, &index, grant.stage_remaining)?;
        grant.stage_remaining -= stamp.len;
        let staged = Vfs::new(vec![
            Mount::loose(staging.path()).map_err(|error| resource_io(INDEX, error))?,
        ]);
        let changed: Vec<_> = std::iter::once(INDEX)
            .chain(changed.iter().map(String::as_str))
            .collect();
        let removed: Vec<_> = removed.iter().map(String::as_str).collect();
        stats.published_bytes = if stats.repaired {
            recover_pack(
                &staged,
                directory,
                &changed,
                repair_source,
                budget.published_bytes,
                budget.published_bytes - grant.stage_remaining,
            )?
        } else {
            let publication = publish_delta(
                &staged,
                directory,
                DeltaPublication {
                    marker: INDEX,
                    expected_marker: previous.as_ref().map(|previous| previous.stamp),
                    changed: &changed,
                    removed: &removed,
                    aliases: &[],
                    max_written_bytes: budget.published_bytes,
                },
            )
            .map_err(|error| resource_io(INDEX, error))?;
            publication.entries.written_bytes + publication.catalog_bytes
        };
        drop(previous);
        grant.reserved = working;
        let accepted = open_previous(directory, &mut stats, &mut grant)?
            .ok_or_else(|| invalid("published placement locator is missing"))?;
        if accepted.index.authority != inputs.authority {
            return Err(resource_io(
                INDEX,
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "placement locator successor won publication",
                ),
            ));
        }
        Ok((previous_for_authority(&accepted, &inputs)?, stats))
    }

    pub fn authority(&self) -> [u8; 32] {
        self.index.authority
    }

    pub fn lookup_budget(&self, key: &PlacementKey) -> KeyedPlacementLookupBudget {
        let Some(receipt) = self.index.buckets.get(&bucket(key)) else {
            return KeyedPlacementLookupBudget::default();
        };
        KeyedPlacementLookupBudget {
            read_bound: receipt.body.len.saturating_add(receipt.max_page_bytes),
            host_grant: bucket_memory(receipt.body.len).max(
                page_memory(receipt.max_page_bytes, receipt.max_page_rows)
                    .saturating_add(receipt.body.len),
            ),
        }
    }

    pub fn lookup(
        &self,
        key: &PlacementKey,
        max_read_bytes: u64,
    ) -> Result<KeyedPlacementLookup, WorldError> {
        let slot = bucket(key);
        let Some(receipt) = self.index.buckets.get(&slot) else {
            return Ok(KeyedPlacementLookup::missing());
        };
        let mut rows = read_bucket(&self.vfs, &slot, receipt, max_read_bytes)?;
        let Ok(found) = rows.binary_search_by(|(candidate, _)| candidate.cmp(key)) else {
            return Ok(KeyedPlacementLookup {
                bucket_bytes: receipt.body.len,
                ..KeyedPlacementLookup::missing()
            });
        };
        let (_, entry) = rows.swap_remove(found);
        drop(rows);
        let (outcome, page_bytes) = match entry {
            Entry::Removed { provider } => (KeyedPlacementLookupOutcome::Removed { provider }, 0),
            Entry::Found {
                room,
                id,
                provider,
                address,
            } => {
                let pages = self
                    .pages
                    .get(&room)
                    .ok_or_else(|| invalid("locator references an unaccepted room"))?;
                let page = find_page(pages, address.page)?;
                let len = page.byte_len();
                if len > receipt.max_page_bytes || page.placement_count > receipt.max_page_rows {
                    return Err(invalid("locator page exceeds its admitted bound"));
                }
                admit(
                    &pages.page_key(page.id),
                    len,
                    max_read_bytes - receipt.body.len,
                )?;
                let mut placements = pages.read_page(page.id)?;
                if placements
                    .get(address.row)
                    .is_none_or(|placement| placement.id != id)
                {
                    return Err(invalid(format!(
                        "locator row for {key} disagrees with effective page"
                    )));
                }
                let placement = placements.swap_remove(address.row);
                if address.placement_digest != placement_digest(&placement)? {
                    return Err(invalid(format!("locator placement for {key} changed")));
                }
                let bounds = pages.placement_bounds(&placement)?;
                (
                    KeyedPlacementLookupOutcome::Found {
                        world: self.index.world.clone(),
                        room,
                        provider,
                        placement,
                        bounds,
                        page: address.page,
                        row: address.row,
                    },
                    len,
                )
            }
        };
        Ok(KeyedPlacementLookup {
            outcome,
            bucket_bytes: receipt.body.len,
            page_bytes,
        })
    }
}

fn previous_for_authority(
    previous: &Previous,
    inputs: &Inputs<'_>,
) -> Result<KeyedPlacementLocator, WorldError> {
    if previous.index.version != VERSION
        || previous.index.authority != inputs.authority
        || previous.index.world != inputs.world
    {
        return Err(invalid(
            "placement locator world or source generation differs",
        ));
    }
    // The pinned VFS checks content on lookup, while this startup check reads
    // only accepted immutable catalogue metadata.
    for (slot, receipt) in &previous.index.buckets {
        let key = bucket_key(slot);
        let stamp = previous
            .vfs
            .resource_fingerprint(&key, 0)
            .map_err(|error| resource_io(&key, error))?
            .fingerprint;
        if Stamp::from(stamp) != receipt.body {
            return Err(invalid(format!("locator bucket receipt differs: {key}")));
        }
        let len = previous
            .vfs
            .resource_len(&key)
            .map_err(|error| resource_io(&key, error))?;
        if len != receipt.body.len {
            return Err(invalid(format!("locator bucket extent differs: {key}")));
        }
    }
    Ok(KeyedPlacementLocator {
        vfs: previous.vfs.clone(),
        index: Index {
            version: VERSION,
            world: previous.index.world.clone(),
            authority: previous.index.authority,
            buckets: previous.index.buckets.clone(),
            // Reverse dependencies are used by the writer only.
            pages: BTreeMap::new(),
        },
        pages: inputs
            .rooms
            .keys()
            .map(|&name| (name.to_owned(), Arc::clone(&inputs.pages[name])))
            .collect(),
    })
}

fn open_previous(
    directory: &Path,
    stats: &mut KeyedPlacementLocatorStats,
    grant: &mut PreparationGrant,
) -> Result<Option<Previous>, WorldError> {
    let catalogue = directory.join("active.idx");
    let len = match fs::metadata(catalogue) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(resource_io(INDEX, error)),
    };
    grant.read(INDEX, len, bucket_memory(len))?;
    let mount = match Mount::packed(directory) {
        Ok(mount) => mount,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(resource_io(INDEX, error)),
    };
    let vfs = Vfs::new(vec![mount]);
    let len = vfs
        .resource_len(INDEX)
        .map_err(|error| resource_io(INDEX, error))?;
    grant.read(INDEX, len, bucket_memory(len))?;
    grant.reserve(INDEX, len.saturating_mul(8))?;
    let bytes = vfs
        .read_range_exact_measured(INDEX, 0..len, len)
        .map_err(|error| resource_io(INDEX, error))?
        .bytes;
    let stamp = ResourceFingerprint::from_bytes(&bytes);
    stats.index_read_bytes += stamp.len;
    let index: Index = decode(INDEX, &bytes)?;
    if index.version != VERSION {
        return Err(invalid(format!(
            "unsupported keyed placement locator version {}",
            index.version
        )));
    }
    if index.buckets.iter().any(|(slot, receipt)| {
        !valid_bucket(slot)
            || receipt.body.len == 0
            || receipt.max_page_rows > PlacementPageId::MAX_ROWS
    }) || index.pages.values().any(|pages| {
        !pages.windows(2).all(|pair| pair[0].page < pair[1].page)
            || pages
                .iter()
                .any(|page| page.buckets.iter().any(|slot| !valid_bucket(slot)))
    }) {
        return Err(invalid("invalid keyed placement locator index metadata"));
    }
    Ok(Some(Previous { vfs, index, stamp }))
}

fn recover_predecessor(
    directory: &Path,
    grant: &mut PreparationGrant,
) -> Result<Option<(Vfs, Option<ResourceFingerprint>)>, WorldError> {
    let catalogue = directory.join("active.idx");
    let len = match fs::metadata(catalogue) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(resource_io(INDEX, error)),
    };
    grant.read(INDEX, len, bucket_memory(len))?;
    let mount = match Mount::packed(directory) {
        Ok(mount) => mount,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::InvalidData | io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(resource_io(INDEX, error)),
    };
    let vfs = Vfs::new(vec![mount]);
    let stamp = match vfs.resource_fingerprint(INDEX, 0) {
        Ok(read) => Some(read.fingerprint),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(resource_io(INDEX, error)),
    };
    Ok(Some((vfs, stamp)))
}

fn recover_pack(
    staged: &Vfs,
    directory: &Path,
    changed: &[&str],
    prior: Option<(Vfs, Option<ResourceFingerprint>)>,
    max_written_bytes: u64,
    staged_bytes: u64,
) -> Result<u64, WorldError> {
    if let Some((prior, expected_marker)) = prior {
        let keys = prior.keys().map_err(|error| resource_io(INDEX, error))?;
        let changed_keys = changed.iter().copied().collect::<BTreeSet<_>>();
        let removed = keys
            .iter()
            .map(String::as_str)
            .filter(|key| !changed_keys.contains(key))
            .collect::<Vec<_>>();
        let receipt = repair_private_delta(
            staged,
            directory,
            DeltaPublication {
                marker: INDEX,
                expected_marker,
                changed,
                removed: &removed,
                aliases: &[],
                max_written_bytes,
            },
        )
        .map_err(|error| resource_io(INDEX, error))?;
        return Ok(receipt.entries.written_bytes + receipt.catalog_bytes);
    }
    // A corrupt catalogue cannot supply a trusted CAS marker. Bound a complete
    // private mirror using a conservative allowance for its catalogue.
    let estimate = staged_bytes
        .saturating_mul(2)
        .saturating_add(64)
        .saturating_add(
            changed
                .iter()
                .map(|key| (key.len() as u64).saturating_add(256))
                .fold(0u64, u64::saturating_add),
        );
    if estimate > max_written_bytes {
        return Err(invalid(
            "private locator recovery exceeds the publication grant",
        ));
    }
    let stats =
        publish_private_mirror(staged, directory).map_err(|error| resource_io(INDEX, error))?;
    let catalogue =
        fs::metadata(directory.join("active.idx")).map_err(|error| resource_io(INDEX, error))?;
    Ok(stats.written_bytes + catalogue.len())
}

fn bucket(key: &PlacementKey) -> String {
    format!("{}/{:06x}", key.origin(), key.local().get() >> 7)
}

fn valid_bucket(bucket: &str) -> bool {
    let Some((origin, local)) = bucket.split_once('/') else {
        return false;
    };
    origin.parse::<PackageId>().is_ok()
        && u32::from_str_radix(local, 16)
            .is_ok_and(|value| value <= u32::MAX >> 7 && format!("{value:06x}") == local)
}
fn bucket_key(slot: &str) -> String {
    format!("keyed-placement-locator/{slot}.json")
}

fn admit(key: &str, required_bytes: u64, available_bytes: u64) -> Result<(), WorldError> {
    if required_bytes > available_bytes {
        return Err(WorldError::ReadGrant {
            key: key.into(),
            required_bytes,
            available_bytes,
        });
    }
    Ok(())
}

fn working_memory(len: u64, decode: u64) -> u64 {
    let vfs = Vfs::range_read_memory_bound(0..len, len).expect("complete resource range");
    vfs.output_bytes
        .saturating_add(vfs.verification_scratch_bytes.max(decode))
}

fn bucket_memory(len: u64) -> u64 {
    working_memory(len, len.saturating_mul(8))
}

fn page_memory(len: u64, rows: usize) -> u64 {
    working_memory(
        len,
        len.saturating_mul(4)
            .saturating_add((rows as u64).saturating_mul(512)),
    )
}

fn decode<T: DeserializeOwned>(key: &str, bytes: &[u8]) -> Result<T, WorldError> {
    serde_json::from_slice(bytes).map_err(|error| invalid(format!("{key}: {error}")))
}

fn read_bucket(
    vfs: &Vfs,
    slot: &str,
    receipt: &BucketReceipt,
    grant: u64,
) -> Result<Bucket, WorldError> {
    let key = bucket_key(slot);
    let len = receipt.body.len;
    admit(&key, len, grant)?;
    let bytes = vfs
        .read_range_exact_measured(&key, 0..len, len)
        .map_err(|error| resource_io(&key, error))?
        .bytes;
    if Stamp::from(ResourceFingerprint::from_bytes(&bytes)) != receipt.body {
        return Err(invalid(format!("{key}: locator bucket digest mismatch")));
    }
    let rows: Bucket = decode(&key, &bytes)?;
    if !rows.windows(2).all(|pair| pair[0].0 < pair[1].0)
        || rows.len() > 128
        || rows.iter().any(|(key, _)| bucket(key) != slot)
    {
        return Err(invalid(format!(
            "{key}: unordered or misplaced locator key"
        )));
    }
    Ok(rows)
}

fn find_page(pages: &PlacementPages, id: PlacementPageId) -> Result<&PlacementPage, WorldError> {
    pages
        .pages()
        .binary_search_by_key(&id, |page| page.id)
        .map(|index| &pages.pages()[index])
        .map_err(|_| invalid("locator references an unaccepted page"))
}

fn pages_in_cell(pages: &PlacementPages, cell: [i128; 2]) -> &[PlacementPage] {
    let pages = pages.pages();
    let first = pages.partition_point(|page| page.id.cell < cell);
    let count = pages[first..].partition_point(|page| page.id.cell == cell);
    &pages[first..first + count]
}

fn write<T: Serialize>(root: &Path, key: &str, value: &T, limit: u64) -> Result<Stamp, WorldError> {
    struct StagedWriter {
        file: fs::File,
        hash: blake3::Hasher,
        limit: u64,
    }

    impl Write for StagedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() as u64 > self.limit - self.hash.count() {
                return Err(io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    "staged placement locator exceeds its write grant",
                ));
            }
            let written = self.file.write(bytes)?;
            self.hash.update(&bytes[..written]);
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.file.flush()
        }
    }

    let path = root.join(key);
    let file = fs::create_dir_all(path.parent().expect("locator key directory"))
        .and_then(|()| fs::File::create(path))
        .map_err(|error| resource_io(key, error))?;
    let mut output = BufWriter::new(StagedWriter {
        file,
        hash: blake3::Hasher::new(),
        limit,
    });
    serde_json::to_writer(&mut output, value).map_err(|error| match error.io_error_kind() {
        Some(kind) => resource_io(key, io::Error::new(kind, error)),
        None => invalid(format!("{key}: {error}")),
    })?;
    let output = output
        .into_inner()
        .map_err(|error| resource_io(key, error.into_error()))?;
    Ok(Stamp {
        len: output.hash.count(),
        digest: *output.hash.finalize().as_bytes(),
    })
}

fn placement_digest(placement: &Placement) -> Result<String, WorldError> {
    let mut hash = blake3::Hasher::new_derive_key("mundus.keyed-placement-locator/placement/v1");
    serde_json::to_writer(&mut hash, placement).map_err(|error| invalid(error.to_string()))?;
    Ok(hash.finalize().to_hex().to_string())
}
