//! Address one placement in an accepted packed snapshot without loading its room.
use serde::de::{DeserializeSeed, Error as _, MapAccess, Visitor};
use std::borrow::Cow;
use std::fmt;
use std::mem::size_of;

use super::*;

pub(super) struct LookupSource {
    mounts: Option<Vfs>,
    projection: Option<Arc<PlacementProjection>>,
    base_index: Stamp,
    canonical: Option<Arc<Vec<PlacementPage>>>,
    buckets: BTreeMap<u8, Stamp>,
    winners: BTreeMap<String, ModWinner>,
    max_placements: usize,
}

impl LookupSource {
    pub(super) fn new(
        mounts: Option<Vfs>,
        projection: Option<Arc<PlacementProjection>>,
        state: PersistentState,
        canonical: Option<PageIndex>,
        max_placements: usize,
    ) -> Self {
        Self {
            mounts,
            projection,
            base_index: state.base_index,
            canonical: canonical
                .filter(|_| state.base_index != state.index)
                .map(|index| Arc::new(index.pages)),
            buckets: state.buckets,
            winners: state.winners,
            max_placements,
        }
    }

    fn projected(&self, pages: &PlacementPages, id: &str) -> Option<&ProjectedOverride> {
        self.projection
            .as_ref()?
            .room(&pages.world.id, &pages.space().id)
            .expect("validated placement projection world")?
            .get(id)
    }
}

/// Read-only access to the placement records in one accepted private packed snapshot.
/// The lookup and render pages share their world and private catalog.
pub struct PlacementLookup {
    source: Arc<LookupSource>,
    pages: Arc<PlacementPages>,
    canonical: Option<Arc<Vec<PlacementPage>>>,
    authority: [u8; 32],
    metadata_read_bytes: u64,
    max_canonical_page_bytes: u64,
    max_canonical_page_memory: u64,
}

impl ResolvedPlacements {
    /// Prepare lookup before ordinary world streaming. Only an opted-in, fully packed
    /// resolved snapshot supports lookup. A different canonical index is checked once
    /// here and retained alongside the effective pages.
    pub fn open_lookup(
        &self,
        mut max_metadata_bytes: u64,
    ) -> Result<Option<Arc<PlacementLookup>>, WorldError> {
        let Some(source) = &self.lookup_source else {
            return Ok(None);
        };
        let before = max_metadata_bytes;
        let canonical = if self.pages.index_fingerprint() == source.base_index.into() {
            None
        } else if let Some(canonical) = &source.canonical {
            Some(Arc::clone(canonical))
        } else {
            let index =
                read_canonical_index(&self.pages, source.base_index, &mut max_metadata_bytes)?;
            Some(Arc::new(index.pages))
        };
        let mut max_canonical_page_bytes = 0u64;
        let mut max_canonical_page_memory = 0u64;
        let mut count = 0u64;
        for page in canonical
            .as_ref()
            .map_or_else(|| self.pages.pages(), |pages| pages.as_slice())
        {
            count += page.placement_count as u64;
            max_canonical_page_bytes = max_canonical_page_bytes.max(page.byte_len());
            max_canonical_page_memory = max_canonical_page_memory
                .max(decode_memory_bound(page.byte_len(), page.placement_count));
        }
        if count > source.max_placements as u64 {
            return Err(invalid("canonical placement count exceeds grant"));
        }
        Ok(Some(Arc::new(PlacementLookup {
            source: Arc::clone(source),
            pages: Arc::clone(&self.pages),
            canonical,
            authority: self.authority,
            metadata_read_bytes: before - max_metadata_bytes,
            max_canonical_page_bytes,
            max_canonical_page_memory,
        })))
    }
}

impl PlacementLookup {
    fn canonical_pages(&self) -> &[PlacementPage] {
        self.canonical
            .as_ref()
            .map_or_else(|| self.pages.pages(), |pages| pages.as_slice())
    }

    /// The effective placement source used when this reader was prepared.
    pub fn authority(&self) -> [u8; 32] {
        self.authority
    }

    /// Additional payload bytes for preparing this lookup from its resolved snapshot.
    pub fn metadata_read_bytes(&self) -> u64 {
        self.metadata_read_bytes
    }

    pub fn bucket_sizes(&self) -> impl Iterator<Item = u64> + '_ {
        self.source.buckets.values().map(|stamp| stamp.len)
    }

    pub fn max_canonical_page_bytes(&self) -> u64 {
        self.max_canonical_page_bytes
    }

    /// Validate the local ID and form a worker request using only resident metadata.
    pub fn prepare<'a>(
        self: &Arc<Self>,
        id: &'a str,
    ) -> Result<PlacementLookupRequest<'a>, WorldError> {
        if !crate::is_valid_id(id) {
            return Err(invalid("invalid placement lookup ID"));
        }
        let target = match self.source.winners.get(id) {
            Some(winner) if self.source.projected(&self.pages, id).is_some() => {
                LookupTarget::Projected(*winner)
            }
            Some(winner) => LookupTarget::Override(*winner),
            None => {
                let bucket = bucket(id);
                match self.source.buckets.get(&bucket).copied() {
                    Some(stamp) if (id.len() as u64) < stamp.len => {
                        LookupTarget::Canonical { bucket, stamp }
                    }
                    _ => LookupTarget::Missing,
                }
            }
        };
        Ok(PlacementLookupRequest {
            lookup: Arc::clone(self),
            id: Cow::Borrowed(if matches!(target, LookupTarget::Missing) {
                ""
            } else {
                id
            }),
            target,
        })
    }
}

/// One owned lookup request. Run its read on an I/O worker.
pub struct PlacementLookupRequest<'a> {
    lookup: Arc<PlacementLookup>,
    id: Cow<'a, str>,
    target: LookupTarget,
}

#[derive(Clone, Copy)]
enum LookupTarget {
    Override(ModWinner),
    Projected(ModWinner),
    Canonical { bucket: u8, stamp: Stamp },
    Missing,
}

#[derive(Debug, PartialEq)]
pub enum PlacementLookupOutcome {
    Found(Placement),
    Removed,
    Missing,
}

#[derive(Debug)]
pub struct PlacementLookupResult {
    pub outcome: PlacementLookupOutcome,
    /// Bounds of the found instance in its accepted space and geometry generation.
    pub bounds: Option<Bounds>,
    pub read_bytes: u64,
    pub bucket_bytes: u64,
    pub page_bytes: u64,
    pub override_bytes: u64,
    pub resources_read: usize,
}

// The verified body and decoder buffers may overlap. The page decoder also keeps
// the row vector and a set of borrowed bases. Allow for vector growth and its
// minimum capacity, plus the set nodes. Allocator
// overhead, fixed parser state and request metadata are outside this estimate.
fn decode_memory_bound(bytes: u64, rows: usize) -> u64 {
    let vfs = Vfs::range_read_memory_bound(0..bytes, bytes).expect("complete resource range");
    let rows_memory = if rows == 0 {
        0
    } else {
        (rows.saturating_mul(2).max(4) as u64)
            .saturating_mul(size_of::<Placement>() as u64)
            .saturating_add((rows as u64) * 128)
    };
    let decode = bytes.saturating_mul(3).saturating_add(rows_memory);
    vfs.output_bytes
        .saturating_add(vfs.verification_scratch_bytes.max(decode))
}

impl PlacementLookupRequest<'_> {
    /// Keep a copy of the ID for dispatch after the caller has reserved working memory.
    pub fn into_owned(self) -> PlacementLookupRequest<'static> {
        PlacementLookupRequest {
            lookup: self.lookup,
            id: if self.id.is_empty() {
                Cow::Borrowed("")
            } else {
                Cow::Owned(self.id.into_owned())
            },
            target: self.target,
        }
    }

    /// Upper bound for VFS payload reads before the bucket identifies the exact page.
    pub fn read_bound(&self) -> u64 {
        match self.target {
            LookupTarget::Override(winner) => winner.body.len,
            LookupTarget::Canonical { stamp, .. } => stamp
                .len
                .saturating_add(self.lookup.max_canonical_page_bytes),
            LookupTarget::Missing | LookupTarget::Projected(_) => 0,
        }
    }

    /// Admission estimate for host working buffers. A bucket is released before
    /// reading its page, so their working buffers do not accumulate.
    pub fn working_memory_bound(&self) -> u64 {
        let buffers = match self.target {
            LookupTarget::Override(winner) => decode_memory_bound(winner.body.len, 0),
            LookupTarget::Projected(winner) => winner
                .body
                .len
                .saturating_add(size_of::<Placement>() as u64),
            LookupTarget::Canonical { stamp, .. } => {
                decode_memory_bound(stamp.len, 0).max(self.lookup.max_canonical_page_memory)
            }
            LookupTarget::Missing => 0,
        };
        buffers.saturating_add(self.id.len() as u64)
    }

    /// Read at most one override, or one locator bucket followed by one canonical page.
    /// Missing data or a denied read grant returns an error, even for an old mounted snapshot.
    pub fn read(self, mut max_read_bytes: u64) -> Result<PlacementLookupResult, WorldError> {
        let mut result = PlacementLookupResult {
            outcome: PlacementLookupOutcome::Missing,
            bounds: None,
            read_bytes: 0,
            bucket_bytes: 0,
            page_bytes: 0,
            override_bytes: 0,
            resources_read: 0,
        };
        let pages = &self.lookup.pages;
        match self.target {
            LookupTarget::Projected(winner) => {
                let accepted = self
                    .lookup
                    .source
                    .projected(pages, &self.id)
                    .ok_or_else(|| invalid("accepted placement projection row is absent"))?;
                let row = accepted.change.row();
                if accepted.stamp != winner.body || row.map(placement_cell) != winner.home {
                    return Err(invalid(
                        "placement projection disagrees with its accepted home cell",
                    ));
                }
                result.outcome = row.cloned().map_or(
                    PlacementLookupOutcome::Removed,
                    PlacementLookupOutcome::Found,
                );
            }
            LookupTarget::Override(winner) => {
                let key = placement_overrides::key(&pages.world.id, &pages.space().id, &self.id)?;
                let mounts = self.lookup.source.mounts.as_ref().unwrap_or(&pages.assets);
                let read = read_checked_measured(mounts, &key, winner.body, &mut max_read_bytes)?;
                result.override_bytes = read.payload_bytes_read;
                result.resources_read = 1;
                let change = placement_overrides::decode_winner(
                    &pages.world,
                    pages.space(),
                    &pages.geometry,
                    &self.id,
                    &read.bytes,
                    winner.body.into(),
                )
                .map_err(|error| resource_validation(&key, error))?;
                if change.row().map(placement_cell) != winner.home {
                    return Err(resource_validation(
                        &key,
                        invalid("placement override disagrees with its accepted home cell"),
                    ));
                }
                result.outcome = match change {
                    PlacementOverride::Put { placement } => {
                        PlacementLookupOutcome::Found(placement)
                    }
                    PlacementOverride::Remove {} => PlacementLookupOutcome::Removed,
                };
            }
            LookupTarget::Canonical { bucket, stamp } => {
                let key = bucket_key(&pages.prefix, bucket);
                let read = read_checked_measured(&pages.bodies, &key, stamp, &mut max_read_bytes)?;
                result.bucket_bytes = read.payload_bytes_read;
                result.resources_read = 1;
                let page = find_locator_page(
                    &read.bytes,
                    &self.id,
                    bucket,
                    self.lookup.source.max_placements,
                )
                .map_err(|error| resource_validation(&key, error))?;
                drop(read);
                if let Some(page) = page {
                    let canonical = self.lookup.canonical_pages();
                    let slot = canonical
                        .binary_search_by_key(&page, |descriptor| descriptor.id)
                        .map_err(|_| {
                            resource_validation(
                                &key,
                                invalid("locator points outside canonical page index"),
                            )
                        })?;
                    let descriptor = &canonical[slot];
                    let key = canonical_key(&pages.prefix, &pages.page_key(page));
                    let digest = blake3::Hash::from_hex(descriptor.payload_digest())
                        .map_err(|error| resource_validation(&key, invalid(error.to_string())))?;
                    let stamp = Stamp {
                        len: descriptor.byte_len(),
                        digest: *digest.as_bytes(),
                    };
                    let read =
                        read_checked_measured(&pages.bodies, &key, stamp, &mut max_read_bytes)?;
                    result.page_bytes = read.payload_bytes_read;
                    result.resources_read += 1;
                    let mut rows = pages
                        .decode_page(descriptor, &read.bytes)
                        .map_err(|error| resource_validation(&key, error))?;
                    let slot = rows
                        .binary_search_by(|row| row.id.as_str().cmp(&self.id))
                        .map_err(|_| {
                            resource_validation(
                                &key,
                                invalid("canonical placement is absent from its recorded shard"),
                            )
                        })?;
                    result.outcome = PlacementLookupOutcome::Found(rows.swap_remove(slot));
                }
            }
            LookupTarget::Missing => {}
        }
        if let PlacementLookupOutcome::Found(placement) = &result.outcome {
            result.bounds = Some(placement.bounds_in_space(
                pages.space(),
                |id| pages.geometry.base(&pages.world, id),
                |id| pages.geometry.mesh(&pages.world, id),
            )?);
        }
        result.read_bytes = result.override_bytes + result.bucket_bytes + result.page_bytes;
        Ok(result)
    }
}

fn find_locator_page(
    bytes: &[u8],
    id: &str,
    bucket: u8,
    max_placements: usize,
) -> Result<Option<PlacementPageId>, WorldError> {
    let mut json = serde_json::Deserializer::from_slice(bytes);
    let read = (|| {
        let record = FindLocatorRow {
            id,
            bucket,
            max_placements,
        }
        .deserialize(&mut json)?;
        json.end()?;
        Ok::<_, serde_json::Error>(record)
    })()
    .map_err(|source| WorldError::Json {
        record: Locator::NAME,
        source,
    })?;
    if read.0 != Locator::CURRENT_VERSION {
        return Err(WorldError::Version {
            record: Locator::NAME,
            found: read.0,
            expected: Locator::CURRENT_VERSION,
        });
    }
    if read.1 != bucket {
        return Err(invalid("locator bucket disagrees with its address"));
    }
    Ok(read.2)
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum LocatorField {
    Version,
    Bucket,
    Rows,
}

/// Scan one existing JSON bucket without constructing an owned ID-to-page map.
struct FindLocatorRow<'a> {
    id: &'a str,
    bucket: u8,
    max_placements: usize,
}

impl<'de> DeserializeSeed<'de> for FindLocatorRow<'_> {
    type Value = (u32, u8, Option<PlacementPageId>);

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for FindLocatorRow<'_> {
    type Value = (u32, u8, Option<PlacementPageId>);

    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("a placement ID locator")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut version = None;
        let mut bucket = None;
        let mut rows = None;
        while let Some(field) = map.next_key()? {
            match field {
                LocatorField::Version if version.is_none() => version = Some(map.next_value()?),
                LocatorField::Bucket if bucket.is_none() => bucket = Some(map.next_value()?),
                LocatorField::Rows if rows.is_none() => {
                    rows = Some(map.next_value_seed(LocatorRows(&self))?)
                }
                LocatorField::Version => return Err(M::Error::duplicate_field("version")),
                LocatorField::Bucket => return Err(M::Error::duplicate_field("bucket")),
                LocatorField::Rows => return Err(M::Error::duplicate_field("rows")),
            }
        }
        Ok((
            version.ok_or_else(|| M::Error::missing_field("version"))?,
            bucket.ok_or_else(|| M::Error::missing_field("bucket"))?,
            rows.ok_or_else(|| M::Error::missing_field("rows"))?,
        ))
    }
}

struct LocatorRows<'a>(&'a FindLocatorRow<'a>);

impl<'de> DeserializeSeed<'de> for LocatorRows<'_> {
    type Value = Option<PlacementPageId>;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

#[derive(Deserialize)]
struct LocatorId<'a>(#[serde(borrow)] Cow<'a, str>);

impl<'de> Visitor<'de> for LocatorRows<'_> {
    type Value = Option<PlacementPageId>;

    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("placement IDs and canonical page addresses")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut rows: M) -> Result<Self::Value, M::Error> {
        let mut previous: Option<Cow<'de, str>> = None;
        let mut page = None;
        let mut count = 0;
        while let Some((LocatorId(id), address)) = rows.next_entry()? {
            if count == self.0.max_placements {
                return Err(M::Error::custom("stable placement bucket exceeds grant"));
            }
            count += 1;
            if previous.as_deref().is_some_and(|last| last >= id.as_ref())
                || bucket(&id) != self.0.bucket
            {
                return Err(M::Error::custom("unordered or misaddressed locator ID"));
            }
            validate_id(&id).map_err(M::Error::custom)?;
            if id == self.0.id {
                page = Some(address);
            }
            previous = Some(id);
        }
        Ok(page)
    }
}
